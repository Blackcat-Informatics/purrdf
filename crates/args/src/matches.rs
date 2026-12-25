// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The values a parsed command supplied, and the typed readers a command builds from them.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

/// A value that cannot be read back as its declared type.
///
/// The engine checks every supplied value against its declaration before a command is
/// built, so a build reports an error only when a declaration disagrees with the struct
/// it builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgError(pub String);

impl fmt::Display for ArgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ArgError {}

/// An enumeration of values a command line names, each by a canonical name and optional
/// aliases.
pub trait ValueChoice: Sized + Copy {
    /// The canonical names, in the order usage errors and help list them.
    const NAMES: &'static [&'static str];

    /// One line of description per canonical name, parallel to [`Self::NAMES`], or empty
    /// when the choices carry no description.
    const DOCS: &'static [&'static str] = &[];

    /// The variant a canonical name or an alias names, or `None` when neither does.
    fn from_choice(raw: &str) -> Option<Self>;
}

/// Reads a supplied choice, or reports the legal names it refused.
///
/// # Errors
///
/// Returns the list of legal names when `raw` is neither a canonical name nor an alias.
pub(crate) fn choice_value<T: ValueChoice>(raw: &str) -> Result<T, String> {
    T::from_choice(raw).ok_or_else(|| format!("[possible values: {}]", T::NAMES.join(", ")))
}

/// The parse-time check of a choice argument.
///
/// # Errors
///
/// Returns the same error [`choice_value`] returns for an unknown name.
pub(crate) fn check_choice<T: ValueChoice>(raw: &str) -> Result<(), String> {
    choice_value::<T>(raw).map(drop)
}

/// Parses a number with the standard `FromStr` grammar, reporting its error text.
///
/// # Errors
///
/// Returns the parser's own message when `raw` is not a number of type `T`.
pub fn parse_number<T>(raw: &str) -> Result<T, String>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    raw.parse::<T>().map_err(|error| error.to_string())
}

/// One supplied occurrence of an argument. `value` is `None` for a bare optional-value
/// argument, a switch, or an occurrence with no value.
#[derive(Debug)]
pub struct Occurrence {
    /// The identifier of the argument this occurrence belongs to.
    pub id: &'static str,
    /// The value written, if any.
    pub value: Option<OsString>,
}

/// What the command line said about one argument.
enum Slot<'a> {
    Absent,
    /// Given without a value.
    Bare,
    Value(&'a OsString),
}

/// The occurrences one command received, in the order written.
#[derive(Debug, Default)]
pub struct Matches {
    occurrences: Vec<Occurrence>,
}

impl Matches {
    /// Wraps the occurrences a command received.
    pub fn new(occurrences: Vec<Occurrence>) -> Self {
        Self { occurrences }
    }

    /// Every occurrence, in the order recorded.
    pub fn occurrences(&self) -> &[Occurrence] {
        &self.occurrences
    }

    /// Whether the argument `id` was supplied at all.
    pub fn flag(&self, id: &str) -> bool {
        self.occurrences
            .iter()
            .any(|occurrence| occurrence.id == id)
    }

    /// The first occurrence of `id`.
    fn slot(&self, id: &str) -> Slot<'_> {
        match self
            .occurrences
            .iter()
            .find(|occurrence| occurrence.id == id)
        {
            None => Slot::Absent,
            Some(occurrence) => occurrence.value.as_ref().map_or(Slot::Bare, Slot::Value),
        }
    }

    /// Every supplied value of `id`, in the order written.
    fn values<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a OsString> + 'a {
        self.occurrences
            .iter()
            .filter(move |occurrence| occurrence.id == id)
            .filter_map(|occurrence| occurrence.value.as_ref())
    }

    fn text<'a>(value: &'a OsString, id: &str) -> Result<&'a str, ArgError> {
        value
            .to_str()
            .ok_or_else(|| ArgError(format!("the value of '{id}' is not valid UTF-8")))
    }

    fn missing(id: &str) -> ArgError {
        ArgError(format!("the argument '{id}' was not supplied"))
    }

    /// A required text value.
    ///
    /// # Errors
    ///
    /// Returns an error when `id` was not supplied or its value is not UTF-8.
    pub fn string(&self, id: &str) -> Result<String, ArgError> {
        self.opt_string(id)?.ok_or_else(|| Self::missing(id))
    }

    /// An optional text value.
    ///
    /// # Errors
    ///
    /// Returns an error when the value is not UTF-8.
    pub fn opt_string(&self, id: &str) -> Result<Option<String>, ArgError> {
        match self.slot(id) {
            Slot::Value(value) => Ok(Some(Self::text(value, id)?.to_owned())),
            Slot::Bare | Slot::Absent => Ok(None),
        }
    }

    /// Every text value of `id`, in the order written.
    ///
    /// # Errors
    ///
    /// Returns an error when a value is not UTF-8.
    pub fn strings(&self, id: &str) -> Result<Vec<String>, ArgError> {
        self.values(id)
            .map(|value| Self::text(value, id).map(str::to_owned))
            .collect()
    }

    /// An optional path value.
    pub fn opt_path(&self, id: &str) -> Option<PathBuf> {
        match self.slot(id) {
            Slot::Value(value) => Some(PathBuf::from(value)),
            Slot::Bare | Slot::Absent => None,
        }
    }

    /// An optional-value path: `None` when absent, `Some(None)` when given bare.
    #[allow(
        clippy::option_option,
        reason = "the three states of an optional-value flag are the field type of the command structs"
    )]
    pub fn opt_opt_path(&self, id: &str) -> Option<Option<PathBuf>> {
        match self.slot(id) {
            Slot::Absent => None,
            Slot::Bare => Some(None),
            Slot::Value(value) => Some(Some(PathBuf::from(value))),
        }
    }

    /// An optional value read by `parse`.
    ///
    /// # Errors
    ///
    /// Returns the parser's message when the value is not legal.
    pub fn parsed<T>(
        &self,
        id: &str,
        parse: fn(&str) -> Result<T, String>,
    ) -> Result<Option<T>, ArgError> {
        match self.slot(id) {
            Slot::Value(value) => Self::read(value, id, parse).map(Some),
            Slot::Bare | Slot::Absent => Ok(None),
        }
    }

    /// A required value read by `parse`.
    ///
    /// # Errors
    ///
    /// Returns an error when `id` was not supplied or the parser refuses its value.
    pub fn parsed_req<T>(
        &self,
        id: &str,
        parse: fn(&str) -> Result<T, String>,
    ) -> Result<T, ArgError> {
        self.parsed(id, parse)?.ok_or_else(|| Self::missing(id))
    }

    /// Every value of `id` read by `parse`, in the order written.
    ///
    /// # Errors
    ///
    /// Returns the parser's message for the first value it refuses.
    pub fn parsed_vec<T>(
        &self,
        id: &str,
        parse: fn(&str) -> Result<T, String>,
    ) -> Result<Vec<T>, ArgError> {
        self.values(id)
            .map(|value| Self::read(value, id, parse))
            .collect()
    }

    /// An optional choice of `T`.
    ///
    /// # Errors
    ///
    /// Returns an error when the value is not a legal name of `T`.
    pub fn choice<T: ValueChoice>(&self, id: &str) -> Result<Option<T>, ArgError> {
        self.parsed(id, choice_value::<T>)
    }

    /// A required choice of `T`.
    ///
    /// # Errors
    ///
    /// Returns an error when `id` was not supplied or the value is not a legal name of `T`.
    pub fn choice_req<T: ValueChoice>(&self, id: &str) -> Result<T, ArgError> {
        self.parsed_req(id, choice_value::<T>)
    }

    fn read<T>(
        value: &OsString,
        id: &str,
        parse: fn(&str) -> Result<T, String>,
    ) -> Result<T, ArgError> {
        let text: &str = Self::text(value, id)?;
        parse(text)
            .map_err(|message| ArgError(format!("invalid value '{text}' for '{id}': {message}")))
    }
}

/// The text of a raw argument, for diagnostics that need it as a string.
pub(crate) fn lossy(value: &OsStr) -> String {
    value.to_string_lossy().into_owned()
}

impl thin_rust_error::StructuredError for ArgError {
    thin_rust_error::error_visit! {
        @tuple self (message) => "argument-value" { "message" => Message(message) }
    }
}
