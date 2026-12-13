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
        // A failed search proves no later opener can close, which keeps a line
        // of unclosed brackets linear.
        let (mut no_bracket_end, mut no_angle_end, mut no_pair) = (false, false, false);
        while let Some(start) = rest.find(['[', '<']) {
            if self.nodes[parent].kind == Kind::Planning {
                let word = rest[..start].trim_matches(SPACE);
                if let Some(k) = planning(word) {
                    self.detail(k, word, parent)?;
                }
            }
            rest = &rest[start..];
            let (kind, end) = if let Some(link) = rest.strip_prefix("[[") {
                let Some(len) = link_len(link, &mut no_pair) else {
                    rest = &rest[1..];
                    continue;
                };
                let kind = if starts(link, "attachment:") {
                    Kind::Attachment
                } else {
                    Kind::Link
                };
                (kind, len + 2)
            } else if rest.starts_with("[cite:") || rest.starts_with("[cite/") {
                let stop = if no_bracket_end { None } else { rest.find(']') };
                let Some(stop) = stop else {
                    no_bracket_end = true;
                    rest = &rest[1..];
                    continue;
                };
                (Kind::Citation, stop + 1)
            } else if date_prefix(rest.as_bytes()) {
                let square = rest.starts_with('[');
                let missing = if square {
                    &mut no_bracket_end
                } else {
                    &mut no_angle_end
                };
                let stop = if *missing {
                    None
                } else {
                    rest.find(if square { ']' } else { '>' })
                };
                let Some(stop) = stop else {
                    *missing = true;
                    rest = &rest[1..];
                    continue;
                };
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
                let boxed = matches!(rest.get(..3), Some("[ ]" | "[X]" | "[-]"));
                if boxed && (rest[3..].is_empty() || rest[3..].starts_with(SPACE)) {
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

/// Length of a bracket link body after its opening `[[`, including the
/// closing brackets. The path holds no bracket; the description runs to the
/// first closing pair.
fn link_len(after: &str, no_pair: &mut bool) -> Option<usize> {
    let path = after.find(['[', ']'])?;
    if path == 0 || after.as_bytes()[path] == b'[' {
        return None;
    }
    let tail = &after[path + 1..];
    if tail.starts_with(']') {
        return Some(path + 2);
    }
    let description = tail.strip_prefix('[')?;
    // A failed search proves no later description can close.
    let close = if *no_pair {
        None
    } else {
        description.find("]]")
    };
    let Some(close) = close else {
        *no_pair = true;
        return None;
    };
    (close > 0).then_some(path + close + 4)
}

/// A property line: a colon-delimited name without whitespace, then an
/// optional value after whitespace. The name is everything up to the last
/// colon of the first word.
fn property(line: &str) -> Option<(&str, &str)> {
    // The empty value stays a subslice of the line, as every part must.
    let (word, rest) = line
        .split_once(SPACE)
        .unwrap_or_else(|| (line, &line[line.len()..]));
    let key = word.strip_prefix(':')?.strip_suffix(':')?;
    (!key.is_empty()).then(|| (key, rest.trim_matches(SPACE)))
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
    } else if line == "#" || line.starts_with("# ") {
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
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    {
        Some(Kind::Drawer)
    } else {
        None
    }
}

/// Whether every line of `text` from `from` up to the offset `end` is a
/// property line.
fn all_properties(text: &str, from: usize, end: usize) -> bool {
    let mut at = from;
    while at < end {
        let (whole, raw) = take_line(&text[at..]);
        if property(raw.trim_matches(SPACE)).is_none() {
            return false;
        }
        at += whole.len();
    }
    true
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

/// Heading star count of a raw line, or none when it is not a heading.
fn heading_level(raw: &str) -> Option<usize> {
    let level = raw.len() - raw.trim_start_matches('*').len();
    (level > 0 && raw[level..].starts_with(' ')).then_some(level)
}

fn cmp_ci(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

/// Closing lines of the current section, found once so that a block or drawer
/// is recognized only when its end precedes the next heading.
struct Section<'t> {
    /// Block end lines as (name, line offset), sorted by name then offset.
    blocks: Vec<(&'t str, usize)>,
    /// Drawer end line offsets in source order.
    drawers: Vec<usize>,
}

impl<'t> Section<'t> {
    fn scan(
        text: &'t str,
        from: usize,
        memory: &mut Memory<'_, Resident>,
    ) -> Result<Self, OrgError> {
        let mut section = Self {
            blocks: Vec::new(),
            drawers: Vec::new(),
        };
        let mut at = from;
        while at < text.len() {
            let (whole, raw) = take_line(&text[at..]);
            let raw = if at == 0 {
                raw.strip_prefix('\u{feff}').unwrap_or(raw)
            } else {
                raw
            };
            if heading_level(raw).is_some() {
                break;
            }
            let line = raw.trim_matches(SPACE);
            if starts(line, "#+end_") {
                let name = &line[6..];
                if !name.is_empty() && !name.contains(SPACE) {
                    memory.push(&mut section.blocks, (name, at))?;
                }
            } else if line.eq_ignore_ascii_case(":END:") {
                memory.push(&mut section.drawers, at)?;
            }
            at += whole.len();
        }
        section
            .blocks
            .sort_unstable_by(|a, b| cmp_ci(a.0, b.0).then(a.1.cmp(&b.1)));
        Ok(section)
    }

    /// Offset of the first end line of `name` after `after` and before `limit`.
    fn block_end(&self, name: &str, after: usize, limit: usize) -> Option<usize> {
        let at = self
            .blocks
            .partition_point(|&(n, o)| (cmp_ci(n, name), o) <= (std::cmp::Ordering::Equal, after));
        self.blocks
            .get(at)
            .filter(|&&(n, o)| cmp_ci(n, name).is_eq() && o < limit)
            .map(|&(_, o)| o)
    }

    /// Offset of the first drawer end after `after`.
    fn drawer_end(&self, after: usize) -> Option<usize> {
        self.drawers
            .get(self.drawers.partition_point(|&o| o <= after))
            .copied()
    }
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
    // Owner line and the offset of the line that closes the open block.
    let mut block: Option<(usize, usize)> = None;
    // Kind, owner line and closing line offset of the open drawer.
    let mut drawer: Option<(Kind, usize, usize)> = None;
    let mut section: Option<Section<'_>> = None;
    // Whether a property drawer or a planning line may come next.
    // The zeroth section may open with comments and then a property drawer.
    let (mut props_ok, mut planning_ok) = (true, false);
    let mut leading = true;
    let mut rest = text;
    while !rest.is_empty() {
        let pos = text.len() - rest.len();
        let (whole, raw) = take_line(rest);
        let raw = if pos == 0 {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        rest = &rest[whole.len()..];
        let line = raw.trim_matches(SPACE);
        if let Some((owner, end)) = block {
            let kind = if pos == end {
                block = None;
                Kind::EndBlock
            } else {
                Kind::Body
            };
            arena.add(kind, whole, Some(owner), true)?;
            continue;
        }
        if let Some(level) = heading_level(raw) {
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
            section = None;
            (props_ok, planning_ok) = (true, true);
            leading = false;
            continue;
        }
        let parent = drawer.map(|d| d.1).or_else(|| headings.last().map(|h| h.1));
        let (properties_here, planning_here) = (
            std::mem::take(&mut props_ok),
            std::mem::take(&mut planning_ok),
        );
        let is_begin = starts(line, "#+begin_") && line.len() > 8;
        if is_begin {
            let name = first_word(&line[8..]);
            if !name.is_empty() {
                if section.is_none() {
                    section = Some(Section::scan(text, pos, &mut arena.memory)?);
                }
                let limit = drawer.map_or(usize::MAX, |d| d.2);
                let end = section.as_ref().and_then(|s| s.block_end(name, pos, limit));
                if let Some(end) = end {
                    let kind = if name.eq_ignore_ascii_case("src") {
                        Kind::Source
                    } else {
                        Kind::Block
                    };
                    block = Some((arena.add(kind, whole, parent, true)?, end));
                    leading = false;
                    continue;
                }
            }
        }
        let kind = if let Some((open, _, end)) = drawer {
            if pos == end {
                drawer = None;
                Kind::EndDrawer
            } else if open == Kind::Properties && property(line).is_some() {
                Kind::Property
            } else {
                ordinary(line, raw.starts_with(SPACE), false)
            }
        } else {
            let opener = drawer_kind(line).map(|k| {
                if k == Kind::Properties && !properties_here {
                    Kind::Drawer
                } else {
                    k
                }
            });
            if opener.is_some() && section.is_none() {
                section = Some(Section::scan(text, pos, &mut arena.memory)?);
            }
            let end = opener.and(section.as_ref()).and_then(|s| s.drawer_end(pos));
            if let (Some(open), Some(end)) = (opener, end) {
                // Org accepts a property drawer only when every line inside is
                // a property line.
                let open =
                    if open == Kind::Properties && !all_properties(text, pos + whole.len(), end) {
                        Kind::Drawer
                    } else {
                        open
                    };
                drawer = Some((open, arena.add(open, whole, parent, true)?, end));
                leading = false;
                continue;
            }
            ordinary(line, raw.starts_with(SPACE), planning_here)
        };
        // An opener without a closing line before the next heading is text.
        let kind = if is_begin && kind == Kind::Directive {
            Kind::Text
        } else {
            kind
        };
        if kind == Kind::Planning || (leading && kind == Kind::Comment) {
            props_ok = properties_here;
        }
        leading &= kind == Kind::Comment;
        let index = arena.add(kind, whole, parent, true)?;
        arena.details(kind, line, index)?;
    }
    Ok(arena.nodes)
}
