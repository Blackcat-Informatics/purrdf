// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The declarations a command line is described by.
//!
//! A command is a [`Node`] (a struct of arguments, optionally with one subcommand field)
//! or a [`Subcommands`] enumeration (one variant per subcommand). Each supplies a [`Spec`]
//! describing what it accepts, and a `build` that turns the parsed [`Parsed`] tree into
//! the typed value the rest of the pipeline consumes. The engine in [`super::parse`]
//! reads only the specs, so parsing, help, versions and usage errors all come from the
//! same declaration.

use crate::matches::{ArgError, Matches, ValueChoice, check_choice};

/// How an argument consumes the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A bare switch, `--name`, that takes no value.
    Switch,
    /// One value, spelled `--name VALUE` or `--name=VALUE`. Repeating it is a usage error.
    Value,
    /// An optional value that must be spelled `--name=VALUE`. A bare `--name` is present
    /// without a value, or with the argument's missing value when one is declared.
    Optional,
    /// A repeatable value, spelled `--name VALUE`, collected in the order written.
    Multiple,
    /// A value filled into the next unfilled positional slot, in declaration order.
    Positional,
}

/// A parse-time check of one raw value. `Ok` admits the value; `Err` carries the reason
/// the usage error will quote.
pub type Check = fn(&str) -> Result<(), String>;

/// One declared argument.
#[derive(Clone, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent declared property of one argument"
)]
pub struct Arg {
    /// The identifier the value is stored and looked up under; it is also the name
    /// `requires`, `conflicts` and groups refer to.
    pub id: &'static str,
    /// The long option name without its leading `--`, or `None` for a positional.
    pub long: Option<&'static str>,
    /// How the argument takes its value.
    pub kind: Kind,
    /// The placeholder shown in usage and help text.
    pub value_name: &'static str,
    /// The help text shown for this argument.
    pub help: &'static str,
    /// A global argument is accepted on the root command and on every subcommand.
    pub global: bool,
    /// The argument must be present.
    pub required: bool,
    /// The argument must be present unless the named argument is.
    pub required_unless: Option<&'static str>,
    /// The value supplied when the argument is absent.
    pub default: Option<&'static str>,
    /// The value supplied when an [`Kind::Optional`] argument is given without `=VALUE`.
    pub missing: Option<&'static str>,
    /// Whether a value may begin with a hyphen.
    pub hyphen: bool,
    /// Whether the value must be UTF-8 text. A path argument is not.
    pub text: bool,
    /// Arguments that must also be present when this one is.
    pub requires: &'static [&'static str],
    /// Arguments that may not be present together with this one.
    pub conflicts: &'static [&'static str],
    /// The legal values `--help` lists, each with its description (empty when it has
    /// none). Empty when the value is unconstrained.
    pub possible: fn() -> Vec<(&'static str, &'static str)>,
    /// The value check run for every occurrence, or `None` for an unchecked value.
    pub check: Option<Check>,
}

impl Arg {
    /// A declaration with no relations, defaults or checks.
    pub fn new(id: &'static str, kind: Kind, value_name: &'static str, help: &'static str) -> Self {
        Self {
            id,
            long: None,
            kind,
            value_name,
            help,
            global: false,
            required: false,
            required_unless: None,
            default: None,
            missing: None,
            hyphen: false,
            text: true,
            requires: &[],
            conflicts: &[],
            possible: || Vec::new(),
            check: None,
        }
    }

    /// Sets the long option name, without its leading `--`.
    #[must_use]
    pub fn long(mut self, name: &'static str) -> Self {
        self.long = Some(name);
        self
    }

    /// Makes the argument accepted on every subcommand as well as the root command.
    #[must_use]
    pub fn global(mut self) -> Self {
        self.global = true;
        self
    }

    /// Makes the argument unconditionally required.
    #[must_use]
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Makes the argument required unless `other` is present.
    #[must_use]
    pub fn required_unless(mut self, other: &'static str) -> Self {
        self.required_unless = Some(other);
        self
    }

    /// Supplies `value` when the argument is absent.
    #[must_use]
    pub fn default_value(mut self, value: &'static str) -> Self {
        self.default = Some(value);
        self
    }

    /// Supplies `value` when an optional-value argument is given without `=VALUE`.
    #[must_use]
    pub fn missing_value(mut self, value: &'static str) -> Self {
        self.missing = Some(value);
        self
    }

    /// Lets a value begin with a hyphen.
    #[must_use]
    pub fn allow_hyphen(mut self) -> Self {
        self.hyphen = true;
        self
    }

    /// Marks the value as a filesystem path that need not be UTF-8.
    #[must_use]
    pub fn binary(mut self) -> Self {
        self.text = false;
        self
    }

    /// Requires each named argument to be present whenever this one is.
    #[must_use]
    pub fn requires(mut self, ids: &'static [&'static str]) -> Self {
        self.requires = ids;
        self
    }

    /// Refuses each named argument whenever this one is present.
    #[must_use]
    pub fn conflicts(mut self, ids: &'static [&'static str]) -> Self {
        self.conflicts = ids;
        self
    }

    /// Constrains the value to the names of `T`, aliases included.
    #[must_use]
    pub fn choice<T: ValueChoice>(mut self) -> Self {
        self.possible = names_of::<T>;
        self.check = Some(check_choice::<T>);
        self
    }

    /// Lists `names` as the legal values of a value parsed by a hand-written parser.
    #[must_use]
    pub fn possible(mut self, names: fn() -> Vec<(&'static str, &'static str)>) -> Self {
        self.possible = names;
        self
    }

    /// Runs `check` on every occurrence of the value.
    #[must_use]
    pub fn checked(mut self, check: Check) -> Self {
        self.check = Some(check);
        self
    }

    /// The name a usage error quotes for this argument: `--name <VALUE>` or `<VALUE>`.
    pub fn display(&self) -> String {
        match (self.long, self.kind) {
            (Some(long), Kind::Switch) => format!("--{long}"),
            (Some(long), Kind::Optional) => format!("--{long}[=<{}>]", self.value_name),
            (Some(long), _) => format!("--{long} <{}>", self.value_name),
            (None, _) => format!("<{}>", self.value_name),
        }
    }
}

/// A set of arguments of which exactly one may be present, and at least one when
/// `required` is set.
#[derive(Clone, Copy, Debug)]
pub struct Group {
    /// The identifiers of the member arguments.
    pub ids: &'static [&'static str],
    /// Whether one member must be present.
    pub required: bool,
}

/// The arguments and subcommands one command accepts.
#[derive(Debug, Default)]
pub struct Spec {
    /// The arguments this command declares.
    pub args: Vec<Arg>,
    /// The exclusive groups among those arguments.
    pub groups: Vec<Group>,
    /// The subcommands this command requires, or `None` when it takes none.
    pub subcommands: Option<Vec<Variant>>,
}

/// One subcommand: its name, its one-line summary, its full description and its spec.
#[derive(Debug)]
pub struct Variant {
    /// The subcommand name as typed.
    pub name: &'static str,
    /// The one-line summary listed in the parent's help.
    pub summary: &'static str,
    /// The full description shown by the subcommand's help.
    pub details: &'static str,
    /// The declaration of the subcommand.
    pub spec: Spec,
}

/// The canonical names of `T`, in declaration order.
fn names_of<T: ValueChoice>() -> Vec<(&'static str, &'static str)> {
    T::NAMES
        .iter()
        .enumerate()
        .map(|(index, name)| (*name, T::DOCS.get(index).copied().unwrap_or("")))
        .collect()
}

/// A command node: a set of arguments, optionally followed by one subcommand.
pub trait Node: Sized {
    /// The arguments this node declares.
    fn args() -> Vec<Arg>;

    /// The argument groups this node declares. A node declares none unless it overrides this.
    fn groups() -> Vec<Group> {
        Vec::new()
    }

    /// The subcommands this node requires, or `None` when it takes none.
    fn subcommands() -> Option<Vec<Variant>> {
        None
    }

    /// The arguments and subcommands this node accepts.
    fn spec() -> Spec {
        Spec {
            args: Self::args(),
            groups: Self::groups(),
            subcommands: Self::subcommands(),
        }
    }

    /// Builds the node from its parsed arguments and, when it has a subcommand, the
    /// parsed subcommand.
    ///
    /// # Errors
    ///
    /// Returns an error when a value cannot be read back from its parsed form. The engine
    /// has already checked every value against its declaration, so this reports only a
    /// declaration that disagrees with the struct it builds.
    fn build(parsed: &Parsed) -> Result<Self, ArgError>;
}

/// An enumeration with one variant per subcommand.
pub trait Subcommands: Sized {
    /// One entry per variant, in the order the help text lists them.
    fn variants() -> Vec<Variant>;

    /// Builds the variant named by `parsed`.
    ///
    /// # Errors
    ///
    /// Returns an error when `parsed` names no variant or a value cannot be read back, as
    /// [`Node::build`] does.
    fn build(parsed: &Parsed) -> Result<Self, ArgError>;
}

/// One parsed command: its name, the values supplied to it, and its selected subcommand.
#[derive(Debug)]
pub struct Parsed {
    /// The command name.
    pub name: &'static str,
    /// The values supplied to this command.
    pub matches: Matches,
    /// The selected subcommand, if any.
    pub sub: Option<Box<Self>>,
}

impl Parsed {
    /// The selected subcommand.
    ///
    /// # Errors
    ///
    /// Returns an error when no subcommand was selected. The engine requires one whenever
    /// the spec declares subcommands, so this reports a declaration that disagrees with
    /// the struct it builds.
    pub fn subcommand(&self) -> Result<&Self, ArgError> {
        self.sub
            .as_deref()
            .ok_or_else(|| ArgError(format!("'{}' requires a subcommand", self.name)))
    }
}
