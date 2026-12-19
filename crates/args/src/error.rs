// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The typed refusal of a command line.
//!
//! A refusal carries the option, the offending value and the legal values as data. It is
//! rendered to text, and mapped to status 2, only where the binary writes it.

use std::fmt;

/// Why a command line was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageKind {
    /// An option or stray argument the command does not declare.
    UnknownArgument {
        /// The argument as written, without any `=VALUE`.
        argument: String,
    },
    /// A word in subcommand position that names no subcommand.
    UnknownSubcommand {
        /// The word as written.
        name: String,
    },
    /// An option that takes a value was last, or was followed by another option.
    MissingValue {
        /// The option as declared, with its value placeholder.
        option: String,
        /// The legal values of the option, empty when it is not a closed set.
        legal: Vec<String>,
    },
    /// A value attached with `=` to an option that takes none.
    UnexpectedValue {
        /// The option as declared.
        option: String,
        /// The attached value.
        value: String,
    },
    /// A value that is not valid UTF-8 where the option reads text.
    InvalidUtf8 {
        /// The option as declared, with its value placeholder.
        option: String,
    },
    /// A value the option's declaration refuses.
    InvalidValue {
        /// The option as declared, with its value placeholder.
        option: String,
        /// The offending value.
        value: String,
        /// The refusal reason, which names the legal values when the option has a closed set.
        reason: String,
        /// The legal values of the option, empty when it is not a closed set.
        legal: Vec<String>,
    },
    /// A single-valued option given more than once.
    Repeated {
        /// The option as declared.
        option: String,
    },
    /// An option given without one it requires.
    Requires {
        /// The option present.
        option: String,
        /// The option it needs.
        needs: String,
    },
    /// Two options that exclude each other, both present.
    Conflicts {
        /// The first option.
        option: String,
        /// The option it excludes.
        other: String,
    },
    /// Required options that were not supplied.
    MissingRequired {
        /// Each missing option, as declared.
        options: Vec<String>,
    },
    /// A command that needs a subcommand and was given none.
    MissingSubcommand {
        /// The command's name.
        command: String,
        /// The legal subcommand names.
        subcommands: Vec<String>,
    },
    /// A declaration that disagrees with the struct it builds; it names no usage line.
    Declaration {
        /// What disagreed.
        message: String,
    },
}

/// A refused command line: the reason and the usage line of the command that refused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError {
    /// The reason.
    pub kind: UsageKind,
    /// The usage line of the command that refused the line, empty when none applies.
    pub usage: String,
}

/// Writes the legal values of a closed set on their own line.
fn write_legal(f: &mut fmt::Formatter<'_>, legal: &[String]) -> fmt::Result {
    if legal.is_empty() {
        Ok(())
    } else {
        write!(f, "\n  [possible values: {}]", legal.join(", "))
    }
}

impl UsageKind {
    /// Whether the refusal names the command's usage line: a refusal of one option's value
    /// does not, because the line says nothing about it.
    const fn shows_usage(&self) -> bool {
        !matches!(
            self,
            Self::MissingValue { .. }
                | Self::InvalidValue { .. }
                | Self::InvalidUtf8 { .. }
                | Self::Declaration { .. }
        )
    }
}

impl fmt::Display for UsageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownArgument { argument } => {
                write!(f, "unexpected argument '{argument}' found")
            }
            Self::UnknownSubcommand { name } => write!(f, "unrecognized subcommand '{name}'"),
            Self::MissingValue { option, legal } => {
                write!(
                    f,
                    "a value is required for '{option}' but none was supplied"
                )?;
                write_legal(f, legal)
            }
            Self::UnexpectedValue { option, value } => write!(
                f,
                "unexpected value '{value}' for '{option}' found; no more were expected"
            ),
            Self::InvalidUtf8 { option } => write!(f, "invalid UTF-8 value for '{option}'"),
            Self::InvalidValue {
                option,
                value,
                reason,
                legal,
            } => {
                write!(f, "invalid value '{value}' for '{option}'")?;
                if legal.is_empty() {
                    write!(f, ": {reason}")
                } else {
                    write_legal(f, legal)
                }
            }
            Self::Repeated { option } => {
                write!(f, "the argument '{option}' cannot be used multiple times")
            }
            Self::Requires { option, needs } => {
                write!(f, "the argument '{option}' requires '{needs}'")
            }
            Self::Conflicts { option, other } => {
                write!(f, "the argument '{option}' cannot be used with '{other}'")
            }
            Self::MissingRequired { options } => write!(
                f,
                "the following required arguments were not provided:\n  {}",
                options.join("\n  ")
            ),
            Self::MissingSubcommand {
                command,
                subcommands,
            } => write!(
                f,
                "'{command}' requires a subcommand but one was not provided\n  [subcommands: {}]",
                subcommands.join(", ")
            ),
            Self::Declaration { message } => f.write_str(message),
        }
    }
}

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "error: {}", self.kind)?;
        if self.usage.is_empty() {
            Ok(())
        } else if self.kind.shows_usage() {
            write!(
                f,
                "\n{}\n\nFor more information, try '--help'.\n",
                self.usage
            )
        } else {
            write!(f, "\nFor more information, try '--help'.\n")
        }
    }
}

impl std::error::Error for UsageError {}

impl purrdf_hash::error::StructuredError for UsageKind {
    purrdf_hash::error_visit! {
        UnknownArgument { argument } => "usage-unknown-argument" { "argument" => Text(argument) },
        UnknownSubcommand { name } => "usage-unknown-subcommand" { "name" => Text(name) },
        MissingValue { option, legal } => "usage-missing-value" {
            "option" => Text(option),
            "legal" => List(legal.iter().map(|value| purrdf_hash::error::ErrorValue::Text(value))),
        },
        UnexpectedValue { option, value } => "usage-unexpected-value" {
            "option" => Text(option),
            "value" => Text(value),
        },
        InvalidUtf8 { option } => "usage-invalid-utf8" { "option" => Text(option) },
        InvalidValue { option, value, reason, legal } => "usage-invalid-value" {
            "option" => Text(option),
            "value" => Text(value),
            "reason" => Message(reason),
            "legal" => List(legal.iter().map(|value| purrdf_hash::error::ErrorValue::Text(value))),
        },
        Repeated { option } => "usage-repeated" { "option" => Text(option) },
        Requires { option, needs } => "usage-requires" {
            "option" => Text(option),
            "needs" => Text(needs),
        },
        Conflicts { option, other } => "usage-conflicts" {
            "option" => Text(option),
            "other" => Text(other),
        },
        MissingRequired { options } => "usage-missing-required" {
            "options" => List(options.iter().map(|value| purrdf_hash::error::ErrorValue::Text(value))),
        },
        MissingSubcommand { command, subcommands } => "usage-missing-subcommand" {
            "command" => Text(command),
            "subcommands" => List(subcommands.iter().map(|value| purrdf_hash::error::ErrorValue::Text(value))),
        },
        Declaration { message } => "usage-declaration" { "message" => Message(message) },
    }
}

impl purrdf_hash::error::StructuredError for UsageError {
    purrdf_hash::error_visit! {
        @record self { kind, usage } => "usage" {
            "kind" => Record(&self.kind),
            "usage" => Message(&self.usage),
        }
    }
}
