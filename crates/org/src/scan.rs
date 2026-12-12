// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{Kind, Node, OrgError, Profile};
use purrdf_lex::allocation::{Memory, Resident};

struct Arena<'a> {
    origin: &'a str,
    nodes: Vec<Node>,
    limit: usize,
    memory: Memory<'a, Resident>,
}

impl Arena<'_> {
    fn add(
        &mut self,
        kind: Kind,
        part: &str,
        parent: Option<usize>,
        line: bool,
    ) -> Result<usize, OrgError> {
        let index = self.nodes.len();
        if index >= self.limit {
            return Err(OrgError::Limit("nodes", self.limit));
        }
        // All parts are subslices of origin, including any empty title.
        let start = part.as_ptr().addr() - self.origin.as_ptr().addr();
        self.memory.push(
            &mut self.nodes,
            Node {
                kind,
                span: start..start + part.len(),
                parent,
                line,
            },
        )?;
        Ok(index)
    }

    fn detail(&mut self, kind: Kind, part: &str, parent: usize) -> Result<usize, OrgError> {
        self.add(kind, part, Some(parent), false)
    }

    fn heading(
        &mut self,
        line: &str,
        level: usize,
        tasks: &[&str],
        parent: usize,
    ) -> Result<(), OrgError> {
        self.detail(Kind::Level, &line[..level], parent)?;
        let mut title = line[level..].trim_matches(SPACE);
        let word = first_word(title);
        if tasks.contains(&word) {
            self.detail(Kind::Todo, word, parent)?;
            title = title[word.len()..].trim_start_matches(SPACE);
        }
        let word = first_word(title);
        if let Some(p) = word.strip_prefix("[#").and_then(|s| s.strip_suffix(']'))
            && ((p.len() == 1 && p.as_bytes()[0].is_ascii_uppercase())
                || (p.len() <= 2
                    && p.bytes().all(|b| b.is_ascii_digit())
                    && p.parse::<u8>().is_ok_and(|v| v <= 64)))
        {
            self.detail(Kind::Priority, word, parent)?;
            title = title[word.len()..].trim_start_matches(SPACE);
        }
        let tag = title.rsplit(SPACE).next().unwrap_or(title);
        let tags = tag
            .strip_prefix(':')
            .and_then(|s| s.strip_suffix(':'))
            .filter(|s| {
                s.split(':').all(|t| {
                    !t.is_empty() && t.chars().all(|c| c.is_alphanumeric() || "_@#%".contains(c))
                })
            });
        if tags.is_some() {
            title = title[..title.len() - tag.len()].trim_end_matches(SPACE);
        }
        let owner = self.detail(Kind::Title, title, parent)?;
        self.inline(title, owner)?;
        if let Some(tags) = tags {
            for value in tags.split(':') {
                self.detail(Kind::Tag, value, parent)?;
            }
        }
        Ok(())
    }

    fn inline(&mut self, mut rest: &str, parent: usize) -> Result<(), OrgError> {
        while let Some(start) = rest.find(['[', '<']) {
            if self.nodes[parent].kind == Kind::Planning {
                let word = rest[..start].trim_matches(SPACE);
                if let Some(k) = planning(word) {
                    self.detail(k, word, parent)?;
                }
            }
            rest = &rest[start..];
            let (kind, end) = if let Some(link) = rest.strip_prefix("[[") {
                let Some(stop) = link.find("]]") else { break };
                let kind = if starts(link, "attachment:") {
                    Kind::Attachment
                } else {
                    Kind::Link
                };
                (kind, stop + 4)
            } else if rest.starts_with("[cite:") || rest.starts_with("[cite/") {
                let Some(stop) = rest.find(']') else { break };
                (Kind::Citation, stop + 1)
            } else if date_prefix(rest.as_bytes()) {
                let close = if rest.starts_with('[') { ']' } else { '>' };
                let Some(stop) = rest.find(close) else { break };
                (Kind::Timestamp, stop + 1)
            } else {
                rest = &rest[1..];
                continue;
            };
            let index = self.detail(kind, &rest[..end], parent)?;
            if kind == Kind::Timestamp {
                for word in rest[1..end - 1].split(SPACE) {
                    if let Some(tail) = word
                        .strip_prefix("++")
                        .or_else(|| word.strip_prefix(".+"))
                        .or_else(|| word.strip_prefix('+'))
                        && let Some(num) = tail.strip_suffix(['h', 'd', 'w', 'm', 'y'])
                        && !num.is_empty()
                        && num.bytes().all(|b| b.is_ascii_digit())
                    {
                        self.detail(Kind::Repeater, word, index)?;
                    }
                }
            }
            rest = &rest[end..];
        }
        Ok(())
    }

    fn details(&mut self, kind: Kind, line: &str, index: usize) -> Result<(), OrgError> {
        match kind {
            Kind::Property => {
                if let Some((key, value)) = property(line) {
                    self.detail(Kind::Key, key, index)?;
                    let field = if key.eq_ignore_ascii_case("ID") {
                        Kind::Id
                    } else {
                        Kind::Value
                    };
                    self.detail(field, value, index)?;
                }
            }
            Kind::Planning => self.inline(line, index)?,
            Kind::ListItem => {
                let rest = line[first_word(line).len()..].trim_start_matches(SPACE);
                let cookie = first_word(rest);
                if rest.starts_with("[ ]") || matches!(cookie, "[X]" | "[-]") {
                    self.detail(Kind::Checkbox, &rest[..3], index)?;
                }
                self.inline(rest, index)?;
            }
            Kind::Text | Kind::Table => self.inline(line, index)?,
            _ => (),
        }
        Ok(())
    }
}

const SPACE: [char; 2] = [' ', '\t'];

fn first_word(text: &str) -> &str {
    text.split_once(SPACE).map_or(text, |(word, _)| word)
}

fn starts(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
}

fn date_prefix(bytes: &[u8]) -> bool {
    bytes.get(1..11).is_some_and(|date| {
        date.iter().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7) {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    })
}

fn planning(word: &str) -> Option<Kind> {
    match word {
        "SCHEDULED:" => Some(Kind::Scheduled),
        "DEADLINE:" => Some(Kind::Deadline),
        "CLOSED:" => Some(Kind::Closed),
        _ => None,
    }
}

fn property(line: &str) -> Option<(&str, &str)> {
    let (key, rest) = line.strip_prefix(':')?.split_once(':')?;
    (!key.is_empty() && !key.contains(SPACE) && (rest.is_empty() || rest.starts_with(SPACE)))
        .then(|| (key, rest.trim_matches(SPACE)))
}

fn ordinary(line: &str, indented: bool, after_heading: bool) -> Kind {
    let token = first_word(line);
    if line.is_empty() {
        Kind::Blank
    } else if after_heading && planning(token).is_some() {
        Kind::Planning
    } else if line.starts_with('|') {
        Kind::Table
    } else if line.starts_with("%%(") {
        Kind::Diary
    } else if line.starts_with("#+") {
        Kind::Directive
    } else if token == "#" {
        Kind::Comment
    } else if matches!(token, "-" | "+")
        || (indented && token == "*")
        || token
            .strip_suffix(['.', ')'])
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        Kind::ListItem
    } else {
        Kind::Text
    }
}

fn drawer_kind(line: &str) -> Option<Kind> {
    let name = line.strip_prefix(':')?.strip_suffix(':')?;
    if name.eq_ignore_ascii_case("PROPERTIES") {
        Some(Kind::Properties)
    } else if name.eq_ignore_ascii_case("LOGBOOK") {
        Some(Kind::Logbook)
    } else if !name.is_empty()
        && !name.eq_ignore_ascii_case("END")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(Kind::Drawer)
    } else {
        None
    }
}

fn take_line(rest: &str) -> (&str, &str) {
    let at = rest.find(['\n', '\r']).unwrap_or(rest.len());
    let ending = if rest[at..].starts_with("\r\n") {
        2
    } else {
        usize::from(at < rest.len())
    };
    (&rest[..at + ending], &rest[..at])
}

pub(super) fn parse(text: &str, profile: &Profile<'_>) -> Result<Vec<Node>, OrgError> {
    let mut resident = Resident;
    let mut arena = Arena {
        origin: text,
        nodes: Vec::new(),
        limit: profile.limits.nodes as usize,
        memory: Memory::new(&mut resident),
    };
    let mut headings: Vec<(usize, usize)> = Vec::new();
    let mut block: Option<(&str, usize)> = None;
    let mut drawer: Option<(Kind, usize)> = None;
    let mut after_heading = false;
    let mut rest = text;
    while !rest.is_empty() {
        let (whole, raw) = take_line(rest);
        let raw = if rest.len() == text.len() {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        rest = &rest[whole.len()..];
        let line = raw.trim_matches(SPACE);
        if let Some((name, owner)) = block {
            let closing = starts(line, "#+end_") && line[6..].eq_ignore_ascii_case(name);
            let kind = if closing {
                block = None;
                Kind::EndBlock
            } else {
                Kind::Body
            };
            arena.add(kind, whole, Some(owner), true)?;
            continue;
        }
        let level = raw.len() - raw.trim_start_matches('*').len();
        if level > 0 && raw[level..].starts_with(' ') {
            if level > profile.limits.depth as usize {
                return Err(OrgError::Limit("depth", profile.limits.depth as usize));
            }
            while headings.last().is_some_and(|(depth, _)| *depth >= level) {
                headings.pop();
            }
            let index = arena.add(Kind::Heading, whole, headings.last().map(|h| h.1), true)?;
            arena.memory.push(&mut headings, (level, index))?;
            arena.heading(raw, level, profile.tasks, index)?;
            drawer = None;
            after_heading = true;
            continue;
        }
        let parent = drawer.map(|d| d.1).or_else(|| headings.last().map(|h| h.1));
        let follows = std::mem::take(&mut after_heading);
        if starts(line, "#+begin_") && line.len() > 8 {
            let name = first_word(&line[8..]);
            if !name.is_empty() {
                let kind = if name.eq_ignore_ascii_case("src") {
                    Kind::Source
                } else {
                    Kind::Block
                };
                block = Some((name, arena.add(kind, whole, parent, true)?));
                continue;
            }
        }
        let kind = if let Some((open, _)) = drawer {
            if line.eq_ignore_ascii_case(":END:") {
                drawer = None;
                Kind::EndDrawer
            } else if open == Kind::Properties && property(line).is_some() {
                Kind::Property
            } else {
                ordinary(line, raw.starts_with(SPACE), false)
            }
        } else if let Some(kind) = drawer_kind(line) {
            drawer = Some((kind, arena.add(kind, whole, parent, true)?));
            continue;
        } else {
            ordinary(line, raw.starts_with(SPACE), follows)
        };
        let index = arena.add(kind, whole, parent, true)?;
        arena.details(kind, line, index)?;
    }
    Ok(arena.nodes)
}
