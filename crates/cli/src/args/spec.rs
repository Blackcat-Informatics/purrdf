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

use super::matches::{ArgError, Matches, ValueChoice, check_choice};

/// How an argument consumes the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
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
pub(crate) type Check = fn(&str) -> Result<(), String>;

/// One declared argument.
#[derive(Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent declared property of one argument"
)]
pub(crate) struct Arg {
    /// The identifier the value is stored and looked up under; it is also the name
    /// `requires`, `conflicts` and groups refer to.
    pub(crate) id: &'static str,
    /// The long option name without its leading `--`, or `None` for a positional.
    pub(crate) long: Option<&'static str>,
    pub(crate) kind: Kind,
    /// The placeholder shown in usage and help text.
    pub(crate) value_name: &'static str,
    pub(crate) help: &'static str,
    /// A global argument is accepted on the root command and on every subcommand.
    pub(crate) global: bool,
    /// The argument must be present.
    pub(crate) required: bool,
    /// The argument must be present unless the named argument is.
    pub(crate) required_unless: Option<&'static str>,
    /// The value supplied when the argument is absent.
    pub(crate) default: Option<&'static str>,
    /// The value supplied when an [`Kind::Optional`] argument is given without `=VALUE`.
    pub(crate) missing: Option<&'static str>,
    /// Whether a value may begin with a hyphen.
    pub(crate) hyphen: bool,
    /// Whether the value must be UTF-8 text. A path argument is not.
    pub(crate) text: bool,
    /// Arguments that must also be present when this one is.
    pub(crate) requires: &'static [&'static str],
    /// Arguments that may not be present together with this one.
    pub(crate) conflicts: &'static [&'static str],
    /// The legal values `--help` lists, each with its description (empty when it has
    /// none). Empty when the value is unconstrained.
    pub(crate) possible: fn() -> Vec<(&'static str, &'static str)>,
    /// The value check run for every occurrence, or `None` for an unchecked value.
    pub(crate) check: Option<Check>,
}

impl Arg {
    /// A declaration with no relations, defaults or checks.
    pub(crate) fn new(
        id: &'static str,
        kind: Kind,
        value_name: &'static str,
        help: &'static str,
    ) -> Self {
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
    pub(crate) fn long(mut self, name: &'static str) -> Self {
        self.long = Some(name);
        self
    }

    /// Makes the argument accepted on every subcommand as well as the root command.
    pub(crate) fn global(mut self) -> Self {
        self.global = true;
        self
    }

    /// Makes the argument unconditionally required.
    pub(crate) fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Makes the argument required unless `other` is present.
    pub(crate) fn required_unless(mut self, other: &'static str) -> Self {
        self.required_unless = Some(other);
        self
    }

    /// Supplies `value` when the argument is absent.
    pub(crate) fn default_value(mut self, value: &'static str) -> Self {
        self.default = Some(value);
        self
    }

    /// Supplies `value` when an optional-value argument is given without `=VALUE`.
    pub(crate) fn missing_value(mut self, value: &'static str) -> Self {
        self.missing = Some(value);
        self
    }

    /// Lets a value begin with a hyphen.
    pub(crate) fn allow_hyphen(mut self) -> Self {
        self.hyphen = true;
        self
    }

    /// Marks the value as a filesystem path that need not be UTF-8.
    pub(crate) fn binary(mut self) -> Self {
        self.text = false;
        self
    }

    /// Requires each named argument to be present whenever this one is.
    pub(crate) fn requires(mut self, ids: &'static [&'static str]) -> Self {
        self.requires = ids;
        self
    }

    /// Refuses each named argument whenever this one is present.
    pub(crate) fn conflicts(mut self, ids: &'static [&'static str]) -> Self {
        self.conflicts = ids;
        self
    }

    /// Constrains the value to the names of `T`, aliases included.
    pub(crate) fn choice<T: ValueChoice>(mut self) -> Self {
        self.possible = names_of::<T>;
        self.check = Some(check_choice::<T>);
        self
    }

    /// Lists `names` as the legal values of a value parsed by a hand-written parser.
    pub(crate) fn possible(mut self, names: fn() -> Vec<(&'static str, &'static str)>) -> Self {
        self.possible = names;
        self
    }

    /// Runs `check` on every occurrence of the value.
    pub(crate) fn checked(mut self, check: Check) -> Self {
        self.check = Some(check);
        self
    }

    /// The name a usage error quotes for this argument: `--name <VALUE>` or `<VALUE>`.
    pub(crate) fn display(&self) -> String {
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
#[derive(Clone, Copy)]
pub(crate) struct Group {
    pub(crate) ids: &'static [&'static str],
    pub(crate) required: bool,
}

/// The arguments and subcommands one command accepts.
#[derive(Default)]
pub(crate) struct Spec {
    pub(crate) args: Vec<Arg>,
    pub(crate) groups: Vec<Group>,
    /// The subcommands this command requires, or `None` when it takes none.
    pub(crate) subcommands: Option<Vec<Variant>>,
}

/// One subcommand: its name, its one-line summary, its full description and its spec.
pub(crate) struct Variant {
    pub(crate) name: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) details: &'static str,
    pub(crate) spec: Spec,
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
pub(crate) trait Node: Sized {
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
pub(crate) trait Subcommands: Sized {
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
pub(crate) struct Parsed {
    pub(crate) name: &'static str,
    pub(crate) matches: Matches,
    pub(crate) sub: Option<Box<Self>>,
}

impl Parsed {
    /// The selected subcommand.
    ///
    /// # Errors
    ///
    /// Returns an error when no subcommand was selected. The engine requires one whenever
    /// the spec declares subcommands, so this reports a declaration that disagrees with
    /// the struct it builds.
    pub(crate) fn subcommand(&self) -> Result<&Self, ArgError> {
        self.sub
            .as_deref()
            .ok_or_else(|| ArgError(format!("'{}' requires a subcommand", self.name)))
    }
}
