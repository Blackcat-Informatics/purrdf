// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The engine: walks the command line through the declared specs.
//!
//! The walk descends one subcommand at a time. Each command accepts its own arguments
//! and the global arguments of the root command, and a token that is neither an option
//! nor a subcommand name fills the next positional slot of the command being read. After
//! the walk, every value is checked against the relations its declaration states
//! (`requires`, `conflicts`, required and grouped arguments), and the declared defaults
//! fill what was not supplied. Help and version requests end the walk at once.

use std::ffi::OsString;

use crate::error::{UsageError, UsageKind};
use crate::help;
use crate::matches::{Matches, Occurrence, lossy};
use crate::spec::{Arg, Kind, Node, Parsed, Spec};

/// Where a parse ended without a command to run.
#[derive(Debug)]
pub enum Outcome {
    /// `--help`: the text, written to standard output.
    Help(String),
    /// `--version`: the one version line, written to standard output.
    Version(String),
    /// A command that needs a subcommand and was given no argument at all: its help text,
    /// written to standard error with status 2.
    HelpRequired(String),
    /// A usage error, written to standard error as its `Display` rendering.
    Usage(UsageError),
}

impl Outcome {
    /// The process exit status this outcome maps to: 0 for help and version, 2 for usage.
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::Help(_) | Self::Version(_) => 0,
            Self::HelpRequired(_) | Self::Usage(_) => 2,
        }
    }
}

/// The identity of the root command: its name, its version and its one-line description.
#[derive(Debug)]
pub struct Meta {
    /// The command name shown in usage lines.
    pub name: &'static str,
    /// The version line `--version` prints.
    pub version: &'static str,
    /// The one-line description shown in help.
    pub about: &'static str,
}

/// One command on the path the walk has descended.
struct Frame<'a> {
    name: &'static str,
    /// The text `--help` shows for this command.
    text: &'static str,
    spec: &'a Spec,
    /// How many positional slots of this command have been filled.
    filled: usize,
}

struct Walk<'a> {
    meta: &'a Meta,
    frames: Vec<Frame<'a>>,
    /// Each occurrence with the depth of the command that owns it. A global argument is
    /// owned by the root, whichever command it was written after.
    occurrences: Vec<(usize, Occurrence)>,
    /// Tokens read since the current command was entered.
    since_entry: usize,
}

/// Parses `argv` (without the program name) into the typed command `T`.
///
/// # Errors
///
/// Returns [`Outcome::Help`] for `--help` and for a subcommand-bearing command given no
/// arguments, [`Outcome::Version`] for `--version`, and [`Outcome::Usage`] for every
/// refusal of the command line.
pub fn parse<T: Node>(argv: &[OsString], meta: &Meta) -> Result<T, Outcome> {
    let tree = parse_spec(argv, meta, &T::spec())?;
    T::build(&tree).map_err(|error| {
        Outcome::Usage(UsageError {
            kind: UsageKind::Declaration { message: error.0 },
            usage: String::new(),
        })
    })
}

/// Walks `argv` through `root` and returns the parsed command tree.
///
/// # Errors
///
/// Returns the same outcomes as [`parse`].
pub fn parse_spec(argv: &[OsString], meta: &Meta, root: &Spec) -> Result<Parsed, Outcome> {
    let mut walk = Walk {
        meta,
        frames: vec![Frame {
            name: meta.name,
            text: meta.about,
            spec: root,
            filled: 0,
        }],
        occurrences: Vec::new(),
        since_entry: 0,
    };
    walk.run(argv)?;
    walk.finish()?;
    walk.into_tree()
}

impl<'a> Walk<'a> {
    fn leaf(&self) -> &Frame<'a> {
        // The frame stack always holds the root, pushed in `parse`, and is never emptied.
        self.frames.last().unwrap_or(&self.frames[0])
    }

    fn path(&self) -> String {
        self.frames
            .iter()
            .map(|frame| frame.name)
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn usage(&self, kind: UsageKind) -> Outcome {
        let usage = help::usage_line(&self.path(), self.leaf().spec);
        Outcome::Usage(UsageError { kind, usage })
    }

    fn help_text(&self, long: bool) -> String {
        help::help_text(
            &self.path(),
            self.leaf().text,
            self.leaf().spec,
            &self.globals(),
            long,
        )
    }

    /// The `--help` text of the command `names` selects below the current one, as the
    /// `help` subcommand prints it.
    fn help_for(&self, names: &[&OsString]) -> Result<String, Outcome> {
        let mut path = self.path();
        let mut text = self.leaf().text;
        let mut spec: &Spec = self.leaf().spec;
        for name in names {
            let found = spec.subcommands.as_ref().and_then(|variants| {
                variants
                    .iter()
                    .find(|variant| name.to_str() == Some(variant.name))
            });
            let Some(variant) = found else {
                return Err(self.usage(UsageKind::UnknownSubcommand { name: lossy(name) }));
            };
            path.extend([" ", variant.name]);
            text = if variant.details.is_empty() {
                variant.summary
            } else {
                variant.details
            };
            spec = &variant.spec;
        }
        let globals = self.frames[0]
            .spec
            .args
            .iter()
            .filter(|arg| arg.global && (self.frames.len() > 1 || !names.is_empty()))
            .collect::<Vec<_>>();
        Ok(help::help_text(&path, text, spec, &globals, true))
    }

    fn version_text(&self) -> String {
        let name = self
            .frames
            .iter()
            .map(|frame| frame.name)
            .collect::<Vec<_>>()
            .join("-");
        format!("{name} {}\n", self.meta.version)
    }

    /// The global arguments visible to the current command, which are those of the root.
    fn globals(&self) -> Vec<&'a Arg> {
        if self.frames.len() < 2 {
            return Vec::new();
        }
        self.frames[0]
            .spec
            .args
            .iter()
            .filter(|arg| arg.global)
            .collect()
    }

    fn run(&mut self, tokens: &[OsString]) -> Result<(), Outcome> {
        let mut index = 0;
        let mut terminated = false;
        while let Some(token) = tokens.get(index) {
            index += 1;
            self.since_entry += 1;
            if terminated {
                self.positional(token)?;
                continue;
            }
            let Some(text) = token.to_str() else {
                self.positional(token)?;
                continue;
            };
            match text {
                "--" => terminated = true,
                "-h" => return Err(Outcome::Help(self.help_text(false))),
                "--help" => return Err(Outcome::Help(self.help_text(true))),
                "help" if self.names_help() => {
                    let rest: Vec<&OsString> = tokens[index..].iter().collect();
                    return Err(Outcome::Help(self.help_for(&rest)?));
                }
                "-V" | "--version" => return Err(Outcome::Version(self.version_text())),
                _ if text.starts_with("--") => self.long(text, tokens, &mut index)?,
                _ if text.starts_with('-') && text.len() > 1 => {
                    return Err(self.usage(UsageKind::UnknownArgument {
                        argument: text.to_owned(),
                    }));
                }
                _ => self.positional(token)?,
            }
        }
        Ok(())
    }

    /// Whether the current command takes subcommands and none of them is named `help`.
    fn names_help(&self) -> bool {
        self.leaf()
            .spec
            .subcommands
            .as_ref()
            .is_some_and(|variants| variants.iter().all(|variant| variant.name != "help"))
    }

    /// Reads one long option: its owner, its value and any inline `=VALUE`.
    fn long(&mut self, text: &str, tokens: &[OsString], index: &mut usize) -> Result<(), Outcome> {
        let (name, inline) = match text.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (text, None),
        };
        let bare = name.strip_prefix("--").unwrap_or(name);
        let Some((owner, arg)) = self.find_long(bare) else {
            return Err(self.usage(UsageKind::UnknownArgument {
                argument: name.to_owned(),
            }));
        };
        match arg.kind {
            Kind::Switch => {
                if let Some(value) = inline {
                    return Err(self.usage(UsageKind::UnexpectedValue {
                        option: arg.display(),
                        value: value.to_owned(),
                    }));
                }
                self.store(arg, owner, None)
            }
            Kind::Optional => {
                let value = inline
                    .map(OsString::from)
                    .or_else(|| arg.missing.map(OsString::from));
                self.store(arg, owner, value)
            }
            Kind::Value | Kind::Multiple | Kind::Positional => {
                let value = match inline {
                    Some(value) => OsString::from(value),
                    None => {
                        let next = tokens
                            .get(*index)
                            .filter(|next| arg.hyphen || !is_flag_like(next));
                        let Some(next) = next else {
                            return Err(self.usage(UsageKind::MissingValue {
                                option: arg.display(),
                                legal: legal_names(arg),
                            }));
                        };
                        *index += 1;
                        self.since_entry += 1;
                        next.clone()
                    }
                };
                self.store(arg, owner, Some(value))
            }
        }
    }

    /// The command that owns `name` and its declaration: the current command first, then
    /// the root's global arguments.
    fn find_long(&self, name: &str) -> Option<(usize, &'a Arg)> {
        let depth = self.frames.len() - 1;
        let spec = self.leaf().spec;
        if let Some(arg) = spec.args.iter().find(|arg| arg.long == Some(name)) {
            return Some((depth, arg));
        }
        self.frames[0]
            .spec
            .args
            .iter()
            .find(|arg| arg.global && arg.long == Some(name))
            .map(|arg| (0, arg))
    }

    /// Reads a token that is not an option: a subcommand name or the next positional value.
    fn positional(&mut self, token: &OsString) -> Result<(), Outcome> {
        let depth = self.frames.len() - 1;
        let spec: &'a Spec = self.frames[depth].spec;
        if let Some(variants) = &spec.subcommands {
            let name = token.to_str().unwrap_or("");
            let Some(variant) = variants.iter().find(|variant| variant.name == name) else {
                return Err(self.usage(UsageKind::UnknownSubcommand { name: lossy(token) }));
            };
            self.frames.push(Frame {
                name: variant.name,
                text: if variant.details.is_empty() {
                    variant.summary
                } else {
                    variant.details
                },
                spec: &variant.spec,
                filled: 0,
            });
            self.since_entry = 0;
            return Ok(());
        }
        let slots: Vec<&'a Arg> = spec
            .args
            .iter()
            .filter(|arg| arg.kind == Kind::Positional)
            .collect();
        let filled = self.frames[depth].filled;
        let Some(arg) = slots.get(filled) else {
            return Err(self.usage(UsageKind::UnknownArgument {
                argument: lossy(token),
            }));
        };
        self.frames[depth].filled += 1;
        self.store(arg, depth, Some(token.clone()))
    }

    /// Records one occurrence after checking its value and the repetition rule.
    fn store(&mut self, arg: &Arg, owner: usize, value: Option<OsString>) -> Result<(), Outcome> {
        if let Some(value) = &value {
            match value.to_str() {
                None if arg.text => {
                    return Err(self.usage(UsageKind::InvalidUtf8 {
                        option: arg.display(),
                    }));
                }
                None => {}
                Some(text) => {
                    if let Some(Err(reason)) = arg.check.map(|check| check(text)) {
                        return Err(self.usage(UsageKind::InvalidValue {
                            option: arg.display(),
                            value: text.to_owned(),
                            reason,
                            legal: legal_names(arg),
                        }));
                    }
                }
            }
        }
        let repeatable = arg.kind == Kind::Multiple || arg.kind == Kind::Positional;
        let repeated = self
            .occurrences
            .iter()
            .any(|(owned, occurrence)| *owned == owner && occurrence.id == arg.id);
        if repeated && !repeatable {
            return Err(self.usage(UsageKind::Repeated {
                option: arg.display(),
            }));
        }
        self.occurrences
            .push((owner, Occurrence { id: arg.id, value }));
        Ok(())
    }

    /// Ends the walk: requires a subcommand where one is declared, checks the relations
    /// among the supplied arguments, and fills the declared defaults.
    fn finish(&mut self) -> Result<(), Outcome> {
        let leaf = self.leaf();
        if let Some(variants) = &leaf.spec.subcommands {
            if self.since_entry == 0 {
                let summary = self.leaf().text;
                return Err(Outcome::HelpRequired(help::help_text(
                    &self.path(),
                    summary,
                    self.leaf().spec,
                    &self.globals(),
                    false,
                )));
            }
            let subcommands = variants
                .iter()
                .map(|variant| variant.name.to_owned())
                .collect();
            return Err(self.usage(UsageKind::MissingSubcommand {
                command: leaf.name.to_owned(),
                subcommands,
            }));
        }
        let present: Vec<&str> = self
            .occurrences
            .iter()
            .map(|(_, occurrence)| occurrence.id)
            .collect();
        if let Err(kind) = validate(&self.frames, &present) {
            return Err(self.usage(kind));
        }
        let frames = &self.frames;
        let occurrences = &mut self.occurrences;
        for (depth, frame) in frames.iter().enumerate() {
            for arg in &frame.spec.args {
                let Some(default) = arg.default else {
                    continue;
                };
                let supplied = occurrences
                    .iter()
                    .any(|(owned, occurrence)| *owned == depth && occurrence.id == arg.id);
                if !supplied {
                    occurrences.push((
                        depth,
                        Occurrence {
                            id: arg.id,
                            value: Some(OsString::from(default)),
                        },
                    ));
                }
            }
        }
        Ok(())
    }

    /// Distributes the occurrences to the commands that own them and builds the tree.
    fn into_tree(self) -> Result<Parsed, Outcome> {
        let mut buckets: Vec<Vec<Occurrence>> = self.frames.iter().map(|_| Vec::new()).collect();
        for (depth, occurrence) in self.occurrences {
            if let Some(bucket) = buckets.get_mut(depth) {
                bucket.push(occurrence);
            }
        }
        let mut tree: Option<Parsed> = None;
        for (frame, bucket) in self.frames.iter().zip(buckets).rev() {
            tree = Some(Parsed {
                name: frame.name,
                matches: Matches::new(bucket),
                sub: tree.take().map(Box::new),
            });
        }
        tree.ok_or_else(|| {
            Outcome::Usage(UsageError {
                kind: UsageKind::Declaration {
                    message: "no command was parsed".to_owned(),
                },
                usage: String::new(),
            })
        })
    }
}

/// The legal values of `arg`, empty when it is not a closed set.
fn legal_names(arg: &Arg) -> Vec<String> {
    (arg.possible)()
        .into_iter()
        .map(|(name, _)| name.to_owned())
        .collect()
}

fn is_flag_like(token: &OsString) -> bool {
    token
        .to_str()
        .is_some_and(|text| text.starts_with('-') && text.len() > 1)
}

/// Checks the relations among the supplied arguments, returning the first refusal.
fn validate(frames: &[Frame<'_>], present: &[&str]) -> Result<(), UsageKind> {
    let display_of = |id: &str| {
        frames
            .iter()
            .flat_map(|frame| frame.spec.args.iter())
            .find(|arg| arg.id == id)
            .map_or_else(|| id.to_owned(), Arg::display)
    };
    for frame in frames {
        for arg in &frame.spec.args {
            if !present.contains(&arg.id) {
                continue;
            }
            for conflicting in arg.conflicts {
                if present.contains(conflicting) {
                    return Err(UsageKind::Conflicts {
                        option: arg.display(),
                        other: display_of(conflicting),
                    });
                }
            }
        }
        for group in &frame.spec.groups {
            let mut supplied = group.ids.iter().filter(|id| present.contains(id));
            if let (Some(first), Some(second)) = (supplied.next(), supplied.next()) {
                return Err(UsageKind::Conflicts {
                    option: display_of(first),
                    other: display_of(second),
                });
            }
        }
    }
    for frame in frames {
        for arg in &frame.spec.args {
            if !present.contains(&arg.id) {
                continue;
            }
            for required in arg.requires {
                if !present.contains(required) {
                    return Err(UsageKind::Requires {
                        option: arg.display(),
                        needs: display_of(required),
                    });
                }
            }
        }
    }
    let mut missing = Vec::new();
    for frame in frames {
        for arg in &frame.spec.args {
            let needed = arg.required
                || arg
                    .required_unless
                    .is_some_and(|other| !present.contains(&other));
            if needed && !present.contains(&arg.id) {
                missing.push(arg.display());
            }
        }
    }
    for frame in frames {
        for group in &frame.spec.groups {
            if group.required && !group.ids.iter().any(|id| present.contains(id)) {
                let choices: Vec<String> = group.ids.iter().map(|id| display_of(id)).collect();
                missing.push(format!("<{}>", choices.join("|")));
            }
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(UsageKind::MissingRequired { options: missing })
    }
}
