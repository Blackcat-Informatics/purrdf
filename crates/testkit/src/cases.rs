// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Conformance case records: one line per graded case, the slice it belongs
//! to, and the pinned inventory a release claim is reconstructed from.
//!
//! A conformance harness announces every slice it grades with
//! [`SliceRecord::emit`] and every case with [`CaseRecord::emit`]. Each writes
//! one line to standard output: a marker ([`SLICE_MARKER`] or
//! [`CASE_MARKER`]), then tab-separated fields in the [`crate::vectors`] field
//! encoding. The run must print captured output (`--nocapture`) for the lines
//! to reach the log. [`parse_line`] finds a marker anywhere in a line, because
//! libtest writes `test <name> ... ` before the output of a serial case.
//!
//! # The record
//!
//! A slice is a scope of unique case identifiers: one harness lane over one
//! counting unit. Its record names the matrix row whose counts it reconciles
//! with ([`RowUnit`] says in which unit), the counting unit itself, the unit
//! its `group` field counts (the alternate unit, such as a manifest or a
//! harness test function), the language surface and the engine version.
//!
//! A case record carries the case identifier, its suite origin, the manifest
//! root and the upstream revision pinned for it, the manifest file and that
//! file's SHA-256, the case type or query form, the dated specification or
//! profile it is graded under, its group, the observed engine outcome, the
//! [`Grade`], the reason a grade needs, and a dated probe for a measurement
//! that was taken once rather than in this run. The observed outcome is a
//! token independent of the grade: an expected syntax refusal is observed
//! `refused:syntax` and graded [`Grade::Pass`].
//!
//! # The inventory
//!
//! [`Inventory::collect`] gathers the records of a run, refusing a case that
//! appears twice in its slice and a slice announced twice with different
//! fields. [`Inventory::render`] writes it as a [`crate::vectors`] file, sorted
//! by slice and case, so it can be committed and digest-verified, and
//! [`Inventory::drift`] compares a committed inventory with a live one case by
//! case: a lost case, an added case and a changed origin are each reported by
//! name even when every total is unchanged.
//!
//! # Replay by a peer engine
//!
//! [`Inventory::export`] cuts one slice out of an inventory with its manifest
//! pins. A [`PeerAdapter`] runs each exported case on another engine, and
//! [`replay`] turns its answers into an inventory of the same shape, verifying
//! every manifest digest before the case runs; a case that pins no digest does
//! not run. [`compare`] lists the cases
//! whose grade differs between two inventories of the same slice and the cases
//! the peer could not apply, each with its reason.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::vectors::{self, Recorder, VectorError, VectorFile};

/// The marker that starts a slice record.
pub const SLICE_MARKER: &str = "CONFORMANCE-SLICE\t";
/// The marker that starts a case record.
pub const CASE_MARKER: &str = "CONFORMANCE-CASE\t";
/// The language surface every native harness reports.
pub const SURFACE_RUST: &str = "rust";

/// The header field naming what an inventory file holds.
const FORMAT_KEY: &str = "format";
/// The value of [`FORMAT_KEY`].
const FORMAT: &str = "purrdf-conformance-cases/1";

/// How a case was graded against its expectation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Grade {
    /// The case agreed with its expectation.
    Pass,
    /// The case disagreed, and no ledger expects it to.
    Fail,
    /// The case disagreed, as a ledger entry expects (strict expected failure).
    Xfail,
    /// The case agreed although a ledger entry expects it to fail.
    Xpass,
    /// The case was applicable and deliberately not graded, with a reason.
    Skipped,
    /// The case was applicable and this run did not execute it, with a reason.
    Unattempted,
    /// The case does not apply to this lane, with a reason.
    Inapplicable,
}

impl Grade {
    /// Every grade, in the order a table prints them.
    pub const ALL: [Self; 7] = [
        Self::Pass,
        Self::Fail,
        Self::Xfail,
        Self::Xpass,
        Self::Skipped,
        Self::Unattempted,
        Self::Inapplicable,
    ];

    /// The token a record carries.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Xfail => "xfail",
            Self::Xpass => "xpass",
            Self::Skipped => "skipped",
            Self::Unattempted => "unattempted",
            Self::Inapplicable => "inapplicable",
        }
    }

    /// The grade a token names.
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|grade| grade.label() == token)
    }

    /// Whether the case applies to its lane.
    #[must_use]
    pub const fn applicable(self) -> bool {
        !matches!(self, Self::Inapplicable)
    }

    /// Whether the case was executed and compared with its expectation.
    #[must_use]
    pub const fn attempted(self) -> bool {
        matches!(self, Self::Pass | Self::Fail | Self::Xfail | Self::Xpass)
    }

    /// Whether a record with this grade must state its reason.
    #[must_use]
    pub const fn needs_reason(self) -> bool {
        matches!(
            self,
            Self::Xfail | Self::Skipped | Self::Unattempted | Self::Inapplicable
        )
    }
}

/// The unit a slice's matrix row counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RowUnit {
    /// The row counts cases: passes, expected failures with skips, failures.
    Case,
    /// The row counts groups (the alternate unit), such as test functions that
    /// each grade many fixtures.
    Group,
    /// The slice is reported beside its row and is not part of its counts.
    Apart,
}

impl RowUnit {
    /// Every row unit.
    pub const ALL: [Self; 3] = [Self::Case, Self::Group, Self::Apart];

    /// The token a slice record carries.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Case => "case",
            Self::Group => "group",
            Self::Apart => "apart",
        }
    }

    /// The row unit a token names.
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|unit| unit.label() == token)
    }
}

/// Why a record or inventory was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordError {
    /// A field is not in the vector field encoding.
    Field(VectorError),
    /// A record has the wrong number of fields.
    FieldCount {
        /// The record kind.
        kind: &'static str,
        /// The fields a record of that kind has.
        expected: usize,
        /// The fields found.
        found: usize,
    },
    /// A field holds a value its position does not allow.
    Value {
        /// The field name.
        field: &'static str,
        /// The value found.
        value: String,
        /// What the field requires.
        reason: &'static str,
    },
    /// An inventory file is not one.
    Inventory(String),
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field(error) => write!(f, "case record field: {error}"),
            Self::FieldCount {
                kind,
                expected,
                found,
            } => write!(f, "a {kind} record has {expected} fields, found {found}"),
            Self::Value {
                field,
                value,
                reason,
            } => write!(f, "case record field `{field}` = {value:?}: {reason}"),
            Self::Inventory(message) => write!(f, "case inventory: {message}"),
        }
    }
}

impl std::error::Error for RecordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Field(error) => Some(error),
            _ => None,
        }
    }
}

impl From<VectorError> for RecordError {
    fn from(error: VectorError) -> Self {
        Self::Field(error)
    }
}

/// One slice: a scope of unique case identifiers and the units it counts in.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SliceRecord {
    /// Stable slice identifier, unique across the matrix.
    pub id: String,
    /// The matrix row that runs this slice and whose counts it reconciles with.
    pub row: String,
    /// What one case is (a manifest entry, a vendored input, an execution).
    pub unit: String,
    /// What the `group` field of a case names: the alternate counting unit.
    pub group_unit: String,
    /// The unit the row counts in.
    pub row_unit: RowUnit,
    /// The language surface the slice ran on.
    pub surface: String,
    /// The engine version that ran it.
    pub engine: String,
}

/// The number of fields after the marker of a slice record.
const SLICE_FIELDS: usize = 7;

impl SliceRecord {
    /// A native slice on the Rust surface.
    #[must_use]
    pub fn rust(
        id: &str,
        row: &str,
        unit: &str,
        group_unit: &str,
        row_unit: RowUnit,
        engine: &str,
    ) -> Self {
        Self {
            id: id.to_owned(),
            row: row.to_owned(),
            unit: unit.to_owned(),
            group_unit: group_unit.to_owned(),
            row_unit,
            surface: SURFACE_RUST.to_owned(),
            engine: engine.to_owned(),
        }
    }

    fn fields(&self) -> [&str; SLICE_FIELDS] {
        [
            &self.id,
            &self.row,
            &self.unit,
            &self.group_unit,
            self.row_unit.label(),
            &self.surface,
            &self.engine,
        ]
    }

    fn from_fields(fields: &[String]) -> Result<Self, RecordError> {
        let [id, row, unit, group_unit, row_unit, surface, engine] = fields else {
            return Err(RecordError::FieldCount {
                kind: "slice",
                expected: SLICE_FIELDS,
                found: fields.len(),
            });
        };
        let row_unit = RowUnit::parse(row_unit).ok_or_else(|| RecordError::Value {
            field: "row_unit",
            value: row_unit.clone(),
            reason: "one of case, group, apart",
        })?;
        let record = Self {
            id: id.clone(),
            row: row.clone(),
            unit: unit.clone(),
            group_unit: group_unit.clone(),
            row_unit,
            surface: surface.clone(),
            engine: engine.clone(),
        };
        record.validate()?;
        Ok(record)
    }

    /// Check the fields every slice must carry.
    ///
    /// # Errors
    ///
    /// Names the first empty required field.
    pub fn validate(&self) -> Result<(), RecordError> {
        for (field, value) in [
            ("id", &self.id),
            ("row", &self.row),
            ("unit", &self.unit),
            ("group_unit", &self.group_unit),
            ("surface", &self.surface),
            ("engine", &self.engine),
        ] {
            if value.is_empty() {
                return Err(RecordError::Value {
                    field,
                    value: String::new(),
                    reason: "a slice record states every field",
                });
            }
        }
        Ok(())
    }

    /// The record as one log line, marker included, ending in `\n`.
    #[must_use]
    pub fn line(&self) -> String {
        encode_line(SLICE_MARKER, &self.fields())
    }

    /// Write [`Self::line`] to standard output in one write.
    ///
    /// # Panics
    ///
    /// When the record is invalid: a harness announcing a slice it cannot
    /// describe is a broken harness.
    pub fn emit(&self) {
        if let Err(error) = self.validate() {
            panic!("conformance slice {:?}: {error}", self.id);
        }
        write_line(&self.line());
    }
}

/// One graded case.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CaseRecord {
    /// The slice the case belongs to.
    pub slice: String,
    /// Stable case identifier, unique within its slice.
    pub id: String,
    /// The suite the case comes from.
    pub origin: String,
    /// The manifest root, relative to the workspace.
    pub root: String,
    /// The upstream revision the root is pinned at (`first-party` for a corpus
    /// this repository authors).
    pub revision: String,
    /// The manifest or input file that declares the case, relative to the
    /// workspace.
    pub manifest: String,
    /// The SHA-256 of that file, lowercase hex.
    pub digest: String,
    /// The case type, or the SPARQL query or update form.
    pub kind: String,
    /// The dated specification or profile the case is graded under.
    pub profile: String,
    /// The alternate-unit group the case belongs to.
    pub group: String,
    /// The observed engine outcome, independent of the grade.
    pub observed: String,
    /// The grade.
    pub grade: Grade,
    /// Why the grade is what it is, where the grade needs one.
    pub reason: String,
    /// A dated probe: the date and provenance of a measurement this run did not
    /// take, empty for a case observed in this run.
    pub probe: String,
}

/// The number of fields after the marker of a case record.
const CASE_FIELDS: usize = 14;

impl CaseRecord {
    /// A passing case observed as `accepted`, from its pinned source.
    #[must_use]
    pub fn new(slice: &str, source: &Source<'_>, pin: &Pin, id: impl Into<String>) -> Self {
        Self {
            slice: slice.to_owned(),
            id: id.into(),
            origin: source.origin.to_owned(),
            root: source.root.to_owned(),
            revision: source.revision.to_owned(),
            manifest: pin.path.clone(),
            digest: pin.digest.clone(),
            kind: String::new(),
            profile: source.profile.to_owned(),
            group: String::new(),
            observed: "accepted".to_owned(),
            grade: Grade::Pass,
            reason: String::new(),
            probe: String::new(),
        }
    }

    /// Set the case type or query form.
    #[must_use]
    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = kind.into();
        self
    }

    /// Set the alternate-unit group.
    #[must_use]
    pub fn group(mut self, group: impl Into<String>) -> Self {
        self.group = group.into();
        self
    }

    /// Set the observed engine outcome.
    #[must_use]
    pub fn observed(mut self, observed: impl Into<String>) -> Self {
        self.observed = observed.into();
        self
    }

    /// Set the grade and its reason (empty where the grade needs none).
    #[must_use]
    pub fn graded(mut self, grade: Grade, reason: impl Into<String>) -> Self {
        self.grade = grade;
        self.reason = reason.into();
        self
    }

    /// Set the dated probe.
    #[must_use]
    pub fn probe(mut self, probe: impl Into<String>) -> Self {
        self.probe = probe.into();
        self
    }

    /// The fields that place a case: where it comes from and which bytes it is.
    #[must_use]
    pub fn origin_fields(&self) -> [&str; 5] {
        [
            &self.origin,
            &self.root,
            &self.revision,
            &self.manifest,
            &self.digest,
        ]
    }

    fn fields(&self) -> [&str; CASE_FIELDS] {
        [
            &self.slice,
            &self.id,
            &self.origin,
            &self.root,
            &self.revision,
            &self.manifest,
            &self.digest,
            &self.kind,
            &self.profile,
            &self.group,
            &self.observed,
            self.grade.label(),
            &self.reason,
            &self.probe,
        ]
    }

    fn from_fields(fields: &[String]) -> Result<Self, RecordError> {
        let [
            slice,
            id,
            origin,
            root,
            revision,
            manifest,
            digest,
            kind,
            profile,
            group,
            observed,
            grade,
            reason,
            probe,
        ] = fields
        else {
            return Err(RecordError::FieldCount {
                kind: "case",
                expected: CASE_FIELDS,
                found: fields.len(),
            });
        };
        let grade = Grade::parse(grade).ok_or_else(|| RecordError::Value {
            field: "grade",
            value: grade.clone(),
            reason: "a grade token",
        })?;
        let record = Self {
            slice: slice.clone(),
            id: id.clone(),
            origin: origin.clone(),
            root: root.clone(),
            revision: revision.clone(),
            manifest: manifest.clone(),
            digest: digest.clone(),
            kind: kind.clone(),
            profile: profile.clone(),
            group: group.clone(),
            observed: observed.clone(),
            grade,
            reason: reason.clone(),
            probe: probe.clone(),
        };
        record.validate()?;
        Ok(record)
    }

    /// Check the fields every case must carry.
    ///
    /// # Errors
    ///
    /// Names the first required field that is empty or malformed: the slice,
    /// identifier, origin, kind, profile and group are required; the observed
    /// outcome is a token of lowercase letters, digits and `:-._`; a digest is
    /// empty or 64 lowercase hex digits; an expected failure, a skip, an
    /// unattempted and an inapplicable case state their reason.
    pub fn validate(&self) -> Result<(), RecordError> {
        for (field, value) in [
            ("slice", &self.slice),
            ("id", &self.id),
            ("origin", &self.origin),
            ("kind", &self.kind),
            ("profile", &self.profile),
            ("group", &self.group),
        ] {
            if value.is_empty() {
                return Err(RecordError::Value {
                    field,
                    value: String::new(),
                    reason: "a case record states this field",
                });
            }
        }
        if self.observed.is_empty()
            || !self.observed.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b':' | b'-' | b'.' | b'_')
            })
        {
            return Err(RecordError::Value {
                field: "observed",
                value: self.observed.clone(),
                reason: "a token of lowercase letters, digits and `:-._`",
            });
        }
        if !self.digest.is_empty()
            && (self.digest.len() != 64
                || !self
                    .digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        {
            return Err(RecordError::Value {
                field: "digest",
                value: self.digest.clone(),
                reason: "empty, or a lowercase hex SHA-256",
            });
        }
        if self.grade.needs_reason() && self.reason.is_empty() {
            return Err(RecordError::Value {
                field: "reason",
                value: String::new(),
                reason: "an xfail, skipped, unattempted or inapplicable case states its reason",
            });
        }
        Ok(())
    }

    /// The record as one log line, marker included, ending in `\n`.
    #[must_use]
    pub fn line(&self) -> String {
        encode_line(CASE_MARKER, &self.fields())
    }

    /// Write [`Self::line`] to standard output in one write.
    ///
    /// # Panics
    ///
    /// When the record is invalid or cannot be written: a harness that cannot
    /// describe a case it graded is a broken harness.
    pub fn emit(&self) {
        if let Err(error) = self.validate() {
            panic!(
                "conformance case {:?} in {:?}: {error}",
                self.id, self.slice
            );
        }
        write_line(&self.line());
    }
}

/// Where a group of cases comes from: everything a case shares with the other
/// cases of its manifest root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source<'a> {
    /// The suite origin.
    pub origin: &'a str,
    /// The manifest root, relative to the workspace.
    pub root: &'a str,
    /// The upstream revision, or `first-party`.
    pub revision: &'a str,
    /// The dated specification or profile.
    pub profile: &'a str,
}

/// A manifest file, relative to the workspace, and its SHA-256.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    /// The path relative to the workspace root, `/`-separated.
    pub path: String,
    /// The lowercase hex SHA-256 of the file's bytes.
    pub digest: String,
}

impl Pin {
    /// A pin for a case with no file of its own (an inline fixture), naming
    /// the source file that holds it.
    #[must_use]
    pub fn inline(path: &str) -> Self {
        Self {
            path: path.to_owned(),
            digest: String::new(),
        }
    }
}

/// Every pin computed in this process, by absolute path.
static PINS: Mutex<BTreeMap<PathBuf, Pin>> = Mutex::new(BTreeMap::new());

/// Pin `path`: its path relative to the workspace root that contains it and
/// the SHA-256 of its bytes. Each file is read and hashed once per process.
///
/// # Panics
///
/// When the file cannot be read or lies outside any workspace: a case whose
/// manifest cannot be pinned cannot be reported.
#[must_use]
pub fn pin(path: &Path) -> Pin {
    let absolute = path
        .canonicalize()
        .unwrap_or_else(|error| panic!("pin {}: {error}", path.display()));
    if let Some(pin) = PINS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&absolute)
    {
        return pin.clone();
    }
    let bytes = std::fs::read(&absolute)
        .unwrap_or_else(|error| panic!("pin {}: {error}", absolute.display()));
    let root = crate::paths::workspace_root_from(&absolute)
        .unwrap_or_else(|| panic!("pin {}: no workspace contains it", absolute.display()));
    let relative = absolute
        .strip_prefix(&root)
        .unwrap_or_else(|_| panic!("pin {}: outside {}", absolute.display(), root.display()));
    let path = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    let pin = Pin {
        path,
        digest: vectors::sha256_hex(&bytes),
    };
    PINS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(absolute, pin.clone());
    pin
}

/// `text` as an observed-outcome token: ASCII letters lowercased, a run of
/// any other character outside the token alphabet written as one `-`, with no
/// leading or trailing `-`. A harness's own outcome name (`Exceeded`,
/// `PremiseOutsideRl`) becomes a record token this way.
#[must_use]
pub fn token(text: &str) -> String {
    let mut token = String::with_capacity(text.len());
    let mut previous_upper = false;
    for character in text.chars() {
        let allowed = character.is_ascii_alphanumeric() || matches!(character, ':' | '.' | '_');
        if character.is_ascii_uppercase()
            && !previous_upper
            && !token.is_empty()
            && !token.ends_with(['-', ':', '.', '_'])
        {
            token.push('-');
        }
        previous_upper = character.is_ascii_uppercase();
        if allowed {
            token.push(character.to_ascii_lowercase());
        } else if !token.is_empty() && !token.ends_with('-') {
            token.push('-');
        }
    }
    while token.ends_with('-') {
        token.pop();
    }
    token
}

fn encode_line(marker: &str, fields: &[&str]) -> String {
    let mut line = String::from(marker);
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            line.push('\t');
        }
        line.push_str(&vectors::encode_str(field));
    }
    line.push('\n');
    line
}

fn write_line(line: &str) {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    // A record that cannot be written is a lost case: the harness stops.
    lock.write_all(line.as_bytes())
        .and_then(|()| lock.flush())
        .unwrap_or_else(|error| panic!("conformance record not written: {error}"));
}

/// One record read back from a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// A slice record.
    Slice(SliceRecord),
    /// A case record.
    Case(CaseRecord),
}

/// Read the record in `line`, if it holds one. The marker may follow other
/// text on the line; the record runs to the end of the line.
///
/// # Errors
///
/// When a marker is present and what follows it is not a valid record.
pub fn parse_line(line: &str) -> Result<Option<Line>, RecordError> {
    let line = line.trim_end_matches(['\n', '\r']);
    let (marker, start) = match (line.find(SLICE_MARKER), line.find(CASE_MARKER)) {
        (Some(slice), Some(case)) if case < slice => (CASE_MARKER, case),
        (Some(slice), _) => (SLICE_MARKER, slice),
        (None, Some(case)) => (CASE_MARKER, case),
        (None, None) => return Ok(None),
    };
    let fields = line[start + marker.len()..]
        .split('\t')
        .map(vectors::decode_str)
        .collect::<Result<Vec<_>, _>>()?;
    if marker == SLICE_MARKER {
        SliceRecord::from_fields(&fields).map(|record| Some(Line::Slice(record)))
    } else {
        CaseRecord::from_fields(&fields).map(|record| Some(Line::Case(record)))
    }
}

/// A finding about a set of records: a refusal while collecting them, or a
/// difference between a committed and a live inventory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Finding {
    /// A case identifier appears more than once in its slice.
    DoubleCount {
        /// The slice.
        slice: String,
        /// The case identifier.
        id: String,
    },
    /// A slice is announced twice with different fields.
    ConflictingSlice {
        /// The slice.
        slice: String,
    },
    /// A case names a slice no record announces.
    UndeclaredSlice {
        /// The slice.
        slice: String,
        /// The case identifier.
        id: String,
    },
    /// A committed case is missing from the live run.
    Lost {
        /// The slice.
        slice: String,
        /// The case identifier.
        id: String,
    },
    /// A live case is missing from the committed inventory.
    Added {
        /// The slice.
        slice: String,
        /// The case identifier.
        id: String,
    },
    /// A case's origin, root, revision, manifest or manifest digest changed.
    OriginChanged {
        /// The slice.
        slice: String,
        /// The case identifier.
        id: String,
        /// The committed origin fields.
        committed: Vec<String>,
        /// The live origin fields.
        live: Vec<String>,
    },
    /// A case's kind, profile, group, observed outcome, grade, reason or probe
    /// changed.
    OutcomeChanged {
        /// The slice.
        slice: String,
        /// The case identifier.
        id: String,
        /// The committed record line.
        committed: String,
        /// The live record line.
        live: String,
    },
    /// A slice was added, lost, or its record changed.
    SliceChanged {
        /// The slice.
        slice: String,
        /// The committed record line, empty when the slice is new.
        committed: String,
        /// The live record line, empty when the slice is lost.
        live: String,
    },
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DoubleCount { slice, id } => {
                write!(f, "double count: {slice} reports case {id} more than once")
            }
            Self::ConflictingSlice { slice } => {
                write!(
                    f,
                    "conflicting slice: {slice} is announced with different fields"
                )
            }
            Self::UndeclaredSlice { slice, id } => {
                write!(
                    f,
                    "undeclared slice: case {id} names {slice}, which no record announces"
                )
            }
            Self::Lost { slice, id } => write!(f, "lost case: {slice} no longer reports {id}"),
            Self::Added { slice, id } => {
                write!(
                    f,
                    "added case: {slice} reports {id}, which the inventory does not hold"
                )
            }
            Self::OriginChanged {
                slice,
                id,
                committed,
                live,
            } => write!(
                f,
                "origin changed: {slice} case {id} was {committed:?}, is {live:?}"
            ),
            Self::OutcomeChanged {
                slice,
                id,
                committed,
                live,
            } => write!(
                f,
                "outcome changed: {slice} case {id}\n    committed {}\n    live      {}",
                committed.trim_end(),
                live.trim_end()
            ),
            Self::SliceChanged {
                slice,
                committed,
                live,
            } => write!(
                f,
                "slice changed: {slice}\n    committed {}\n    live      {}",
                committed.trim_end(),
                live.trim_end()
            ),
        }
    }
}

/// Every slice and case of a run, keyed by slice and case identifier.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    slices: BTreeMap<String, SliceRecord>,
    cases: BTreeMap<(String, String), CaseRecord>,
}

impl Inventory {
    /// Gather `lines` into an inventory.
    ///
    /// Returns the inventory and every refusal: a case reported twice in its
    /// slice ([`Finding::DoubleCount`]; the first record is kept), a slice
    /// announced twice with different fields, and a case naming a slice no
    /// record announces. Announcing the same slice twice with identical fields
    /// is not a finding, because several test functions of one harness each
    /// announce the slices they grade.
    pub fn collect(lines: impl IntoIterator<Item = Line>) -> (Self, Vec<Finding>) {
        let mut inventory = Self::default();
        let mut findings = Vec::new();
        let mut cases = Vec::new();
        for line in lines {
            match line {
                Line::Slice(slice) => match inventory.slices.get(&slice.id) {
                    Some(seen) if *seen != slice => findings.push(Finding::ConflictingSlice {
                        slice: slice.id.clone(),
                    }),
                    Some(_) => {}
                    None => {
                        inventory.slices.insert(slice.id.clone(), slice);
                    }
                },
                Line::Case(case) => cases.push(case),
            }
        }
        for case in cases {
            if !inventory.slices.contains_key(&case.slice) {
                findings.push(Finding::UndeclaredSlice {
                    slice: case.slice.clone(),
                    id: case.id,
                });
                continue;
            }
            let key = (case.slice.clone(), case.id.clone());
            match inventory.cases.entry(key) {
                std::collections::btree_map::Entry::Occupied(seen) => {
                    let (slice, id) = seen.key().clone();
                    findings.push(Finding::DoubleCount { slice, id });
                }
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(case);
                }
            }
        }
        findings.sort();
        findings.dedup();
        (inventory, findings)
    }

    /// Every slice, by identifier.
    #[must_use]
    pub const fn slices(&self) -> &BTreeMap<String, SliceRecord> {
        &self.slices
    }

    /// Every case of `slice`, in identifier order.
    pub fn cases_of<'a>(&'a self, slice: &'a str) -> impl Iterator<Item = &'a CaseRecord> + 'a {
        self.cases
            .range((slice.to_owned(), String::new())..)
            .take_while(move |((owner, _), _)| owner == slice)
            .map(|(_, case)| case)
    }

    /// Every case, in slice and identifier order.
    pub fn cases(&self) -> impl Iterator<Item = &CaseRecord> {
        self.cases.values()
    }

    /// The inventory as a digest-verified [`crate::vectors`] file: every slice
    /// record, then every case record, each sorted, one per line, with the
    /// record kind as the first field.
    #[must_use]
    pub fn render(&self) -> String {
        let mut recorder = Recorder::new();
        let mut build = || -> Result<(), VectorError> {
            recorder.comment("Conformance case inventory: one slice or case record per line.")?;
            recorder.comment(
                "Generated by `helper-census --conformance-cases --write`; do not edit.",
            )?;
            recorder.header(FORMAT_KEY, FORMAT)?;
            for slice in self.slices.values() {
                recorder.record(&encoded("slice", &slice.fields()))?;
            }
            for case in self.cases.values() {
                recorder.record(&encoded("case", &case.fields()))?;
            }
            Ok(())
        };
        // The header text is fixed and every field went through `encode_str`,
        // which the recorder accepts.
        if let Err(error) = build() {
            panic!("case inventory: {error}");
        }
        recorder.render()
    }

    /// Read an inventory [`Self::render`] wrote.
    ///
    /// # Errors
    ///
    /// When the file does not verify as a vector file, does not declare this
    /// format, holds a malformed record, or holds a duplicate or undeclared
    /// one.
    pub fn parse(text: &str) -> Result<Self, RecordError> {
        let file = VectorFile::parse(text)?;
        if file.header(FORMAT_KEY) != Some(FORMAT) {
            return Err(RecordError::Inventory(format!(
                "the file does not declare `{FORMAT_KEY}: {FORMAT}`"
            )));
        }
        let mut lines = Vec::with_capacity(file.records().len());
        for record in file.records() {
            let fields = record
                .fields
                .iter()
                .map(|field| vectors::decode_str(field))
                .collect::<Result<Vec<_>, _>>()?;
            let Some((kind, rest)) = fields.split_first() else {
                return Err(RecordError::Inventory(format!(
                    "line {} holds no record",
                    record.line
                )));
            };
            lines.push(match kind.as_str() {
                "slice" => Line::Slice(SliceRecord::from_fields(rest)?),
                "case" => Line::Case(CaseRecord::from_fields(rest)?),
                other => {
                    return Err(RecordError::Inventory(format!(
                        "line {} has record kind {other:?}",
                        record.line
                    )));
                }
            });
        }
        let (inventory, findings) = Self::collect(lines);
        if let Some(finding) = findings.first() {
            return Err(RecordError::Inventory(finding.to_string()));
        }
        Ok(inventory)
    }

    /// Every difference between `self`, the committed inventory, and `live`,
    /// case by case: a slice added, lost or changed; a case lost or added; a
    /// case whose origin fields changed; a case whose outcome changed.
    #[must_use]
    pub fn drift(&self, live: &Self) -> Vec<Finding> {
        let mut findings = Vec::new();
        let slices = self.slices.keys().chain(live.slices.keys());
        let mut seen = std::collections::BTreeSet::new();
        for id in slices {
            if !seen.insert(id) {
                continue;
            }
            let committed = self.slices.get(id);
            let current = live.slices.get(id);
            if committed != current {
                findings.push(Finding::SliceChanged {
                    slice: id.clone(),
                    committed: committed.map_or_default(SliceRecord::line),
                    live: current.map_or_default(SliceRecord::line),
                });
            }
        }
        for (key, committed) in &self.cases {
            let Some(current) = live.cases.get(key) else {
                findings.push(Finding::Lost {
                    slice: key.0.clone(),
                    id: key.1.clone(),
                });
                continue;
            };
            if committed.origin_fields() != current.origin_fields() {
                findings.push(Finding::OriginChanged {
                    slice: key.0.clone(),
                    id: key.1.clone(),
                    committed: committed.origin_fields().map(str::to_owned).to_vec(),
                    live: current.origin_fields().map(str::to_owned).to_vec(),
                });
            } else if committed != current {
                findings.push(Finding::OutcomeChanged {
                    slice: key.0.clone(),
                    id: key.1.clone(),
                    committed: committed.line(),
                    live: current.line(),
                });
            }
        }
        for key in live.cases.keys() {
            if !self.cases.contains_key(key) {
                findings.push(Finding::Added {
                    slice: key.0.clone(),
                    id: key.1.clone(),
                });
            }
        }
        findings
    }

    /// The pinned export of one slice for replay by a peer engine: the slice
    /// record and every case of it, as an inventory of its own.
    ///
    /// # Errors
    ///
    /// When the inventory holds no slice `slice`.
    pub fn export(&self, slice: &str) -> Result<Self, RecordError> {
        let record = self
            .slices
            .get(slice)
            .ok_or_else(|| RecordError::Inventory(format!("no slice {slice:?} to export")))?;
        Ok(Self {
            slices: BTreeMap::from([(slice.to_owned(), record.clone())]),
            cases: self
                .cases_of(slice)
                .map(|case| ((case.slice.clone(), case.id.clone()), case.clone()))
                .collect(),
        })
    }
}

fn encoded(kind: &str, fields: &[&str]) -> Vec<String> {
    std::iter::once(vectors::encode_str(kind))
        .chain(fields.iter().map(|field| vectors::encode_str(field)))
        .collect()
}

/// What a peer engine did with one exported case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerOutcome {
    /// The observed outcome, in the same token vocabulary as [`CaseRecord`].
    pub observed: String,
    /// The grade against the same expectation.
    pub grade: Grade,
    /// The reason, where the grade needs one: an inapplicable case states why
    /// the peer cannot run it.
    pub reason: String,
}

/// An independently implemented engine that can replay pinned cases.
///
/// An adapter receives each case of an exported slice with the absolute path
/// of its manifest, whose bytes [`replay`] has already checked against the
/// pinned digest. It runs the case its own way, against the case's declared
/// expectation, and reports an outcome. It reads the manifest itself; nothing
/// of PurRDF's grading is shared with it.
pub trait PeerAdapter {
    /// The engine's name.
    fn engine(&self) -> &str;
    /// The engine's exact version or revision.
    fn version(&self) -> &str;
    /// Run one case.
    fn run(&mut self, case: &CaseRecord, manifest: &Path) -> PeerOutcome;
}

/// Replay every case of the single-slice `export` through `adapter`, reading
/// manifests under `workspace`.
///
/// The result has the export's shape: the same slice identifier, with the
/// surface `peer:<engine>` and the engine's version, and one case per exported
/// case carrying the adapter's outcome. A case whose manifest is missing, whose
/// record pins no digest, or whose manifest no longer matches its pinned digest
/// is not run; it is graded [`Grade::Unattempted`] with the reason.
///
/// # Errors
///
/// When `export` does not hold exactly one slice.
pub fn replay(
    export: &Inventory,
    workspace: &Path,
    adapter: &mut dyn PeerAdapter,
) -> Result<Inventory, RecordError> {
    let mut slices = export.slices.values();
    let (Some(slice), None) = (slices.next(), slices.next()) else {
        return Err(RecordError::Inventory(
            "a replay export holds exactly one slice".to_owned(),
        ));
    };
    let mut peer = Inventory {
        slices: BTreeMap::from([(
            slice.id.clone(),
            SliceRecord {
                surface: format!("peer:{}", adapter.engine()),
                engine: adapter.version().to_owned(),
                ..slice.clone()
            },
        )]),
        cases: BTreeMap::new(),
    };
    for case in export.cases.values() {
        let manifest = workspace.join(&case.manifest);
        let outcome = match std::fs::read(&manifest) {
            Ok(_) if case.digest.is_empty() => PeerOutcome {
                observed: "not-run".to_owned(),
                grade: Grade::Unattempted,
                reason: format!("{} carries no pinned digest to verify", case.manifest),
            },
            Ok(bytes) if vectors::sha256_hex(&bytes) == case.digest => adapter.run(case, &manifest),
            Ok(_) => PeerOutcome {
                observed: "not-run".to_owned(),
                grade: Grade::Unattempted,
                reason: format!("{} does not match its pinned digest", case.manifest),
            },
            Err(error) => PeerOutcome {
                observed: "not-run".to_owned(),
                grade: Grade::Unattempted,
                reason: format!("{}: {error}", case.manifest),
            },
        };
        let record = CaseRecord {
            observed: outcome.observed,
            grade: outcome.grade,
            reason: outcome.reason,
            probe: String::new(),
            ..case.clone()
        };
        peer.cases
            .insert((record.slice.clone(), record.id.clone()), record);
    }
    Ok(peer)
}

/// One case two engines graded differently, or one the peer could not apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disagreement {
    /// The case identifier.
    pub id: String,
    /// This engine's observed outcome and grade.
    pub ours: (String, Grade),
    /// The peer's observed outcome and grade.
    pub peer: (String, Grade),
    /// The peer's reason, for a case it did not grade.
    pub reason: String,
}

/// Every case of `ours` whose grade or applicability differs in `peer`, and
/// every case one side holds that the other does not (graded
/// [`Grade::Unattempted`] on the missing side, with the reason).
#[must_use]
pub fn compare(ours: &Inventory, peer: &Inventory) -> Vec<Disagreement> {
    let missing = || ("not-run".to_owned(), Grade::Unattempted);
    let mut keys: Vec<&(String, String)> = ours.cases.keys().chain(peer.cases.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter_map(|key| {
            let left = ours.cases.get(key);
            let right = peer.cases.get(key);
            let differs = match (left, right) {
                (Some(left), Some(right)) => left.grade != right.grade,
                _ => true,
            };
            differs.then(|| Disagreement {
                id: key.1.clone(),
                ours: left.map_or_else(missing, |case| (case.observed.clone(), case.grade)),
                peer: right.map_or_else(missing, |case| (case.observed.clone(), case.grade)),
                reason: match (left, right) {
                    (_, Some(right)) => right.reason.clone(),
                    (Some(_), None) => "the peer result holds no record of this case".to_owned(),
                    (None, None) => String::new(),
                },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice() -> SliceRecord {
        SliceRecord::rust(
            "demo",
            "Demo row",
            "manifest entry",
            "manifest",
            RowUnit::Case,
            "1.0.0",
        )
    }

    fn case(id: &str, origin: &str) -> CaseRecord {
        let source = Source {
            origin,
            root: "suite/demo",
            revision: "first-party",
            profile: "Demo 2026-01-01",
        };
        CaseRecord::new("demo", &source, &Pin::inline("suite/demo/manifest.ttl"), id)
            .kind("eval")
            .group("suite/demo/manifest.ttl")
    }

    fn run(cases: &[CaseRecord]) -> (Inventory, Vec<Finding>) {
        let text: String = std::iter::once(slice().line())
            .chain(cases.iter().map(CaseRecord::line))
            .fold(String::new(), |mut text, line| {
                text.push_str("test run ... ");
                text.push_str(&line);
                text
            });
        let lines = text
            .lines()
            .map(|line| parse_line(line).expect("valid").expect("a record"));
        Inventory::collect(lines)
    }

    fn committed() -> Inventory {
        let (inventory, findings) = run(&[case("a", "W3C"), case("b", "W3C"), case("c", "W3C")]);
        assert!(findings.is_empty(), "{findings:?}");
        Inventory::parse(&inventory.render()).expect("the rendered inventory reads back")
    }

    /// The drift check names a lost case even when another case takes its
    /// place and the total stays at three; the same cases in another order are
    /// no drift at all.
    #[test]
    fn drift_names_a_lost_case_at_a_constant_total() {
        let (live, findings) = run(&[case("a", "W3C"), case("c", "W3C"), case("d", "W3C")]);
        assert_eq!(findings, Vec::new());
        assert_eq!(live.cases().count(), 3);
        assert_eq!(
            committed().drift(&live),
            [
                Finding::Lost {
                    slice: "demo".into(),
                    id: "b".into()
                },
                Finding::Added {
                    slice: "demo".into(),
                    id: "d".into()
                },
            ]
        );
        let (reordered, findings) = run(&[case("c", "W3C"), case("a", "W3C"), case("b", "W3C")]);
        assert_eq!(findings, Vec::new());
        assert_eq!(committed().drift(&reordered), Vec::new());
    }

    /// A case reported twice is a double count even when a lost case keeps the
    /// record count at three; a slice announced twice with identical fields,
    /// as several test functions of one harness do, is not.
    #[test]
    fn collect_names_a_double_count_at_a_constant_total() {
        let (live, findings) = run(&[case("a", "W3C"), case("a", "W3C"), case("c", "W3C")]);
        assert_eq!(
            findings,
            [Finding::DoubleCount {
                slice: "demo".into(),
                id: "a".into()
            }]
        );
        assert!(committed().drift(&live).contains(&Finding::Lost {
            slice: "demo".into(),
            id: "b".into()
        }));
        let lines = [slice(), slice()]
            .iter()
            .map(SliceRecord::line)
            .chain(["a", "b", "c"].map(|id| case(id, "W3C").line()))
            .map(|line| parse_line(&line).expect("valid").expect("a record"))
            .collect::<Vec<_>>();
        let (announced_twice, findings) = Inventory::collect(lines);
        assert!(findings.is_empty(), "{findings:?}");
        assert_eq!(committed().drift(&announced_twice), Vec::new());
    }

    /// A case that moves to another suite origin keeps its identifier and the
    /// total, and is still reported, apart from an outcome change; a case whose
    /// origin is unchanged is not.
    #[test]
    fn drift_names_an_origin_change_at_a_constant_total() {
        let (live, findings) = run(&[case("a", "W3C"), case("b", "first-party"), case("c", "W3C")]);
        assert_eq!(findings, Vec::new());
        let drift = committed().drift(&live);
        assert_eq!(drift.len(), 1, "{drift:?}");
        assert!(
            matches!(&drift[0], Finding::OriginChanged { id, .. } if id == "b"),
            "{drift:?}"
        );
        let (unchanged, _) = run(&[case("a", "W3C"), case("b", "W3C"), case("c", "W3C")]);
        assert_eq!(committed().drift(&unchanged), Vec::new());
    }

    /// A peer that accepts every case it is handed and counts the runs.
    struct Stub {
        runs: usize,
    }

    impl PeerAdapter for Stub {
        fn engine(&self) -> &'static str {
            "stub"
        }
        fn version(&self) -> &'static str {
            "0"
        }
        fn run(&mut self, _case: &CaseRecord, _manifest: &Path) -> PeerOutcome {
            self.runs += 1;
            PeerOutcome {
                observed: "accepted".to_owned(),
                grade: Grade::Pass,
                reason: String::new(),
            }
        }
    }

    /// Replay verifies the pinned manifest before a case runs: a matching digest
    /// runs the adapter, a changed manifest and a case that pins no digest are
    /// unattempted with their reason, and `compare` lists exactly those.
    #[test]
    fn replay_runs_a_verified_case_and_refuses_a_changed_or_unpinned_manifest() {
        let workspace = crate::paths::workspace_root!();
        let pinned = pin(&workspace.join("crates/testkit/Cargo.toml"));
        let source = Source {
            origin: "demo",
            root: "crates/testkit",
            revision: "first-party",
            profile: "Demo 2026-01-01",
        };
        let make = |id: &str, pin: &Pin| {
            CaseRecord::new("demo", &source, pin, id)
                .kind("eval")
                .group("g")
        };
        let mut changed = pinned.clone();
        changed.digest = "0".repeat(64);
        let cases = [
            make("a-verified", &pinned),
            make("b-changed", &changed),
            make("c-unpinned", &Pin::inline(&pinned.path)),
        ];
        let (ours, findings) = run(&cases);
        assert_eq!(findings, Vec::new());
        let export = ours.export("demo").expect("the slice exports");
        let mut stub = Stub { runs: 0 };
        let peer = replay(&export, &workspace, &mut stub).expect("one slice replays");
        assert_eq!(stub.runs, 1, "only the verified case reaches the adapter");
        let grades: Vec<(&str, Grade)> = peer
            .cases()
            .map(|case| (case.id.as_str(), case.grade))
            .collect();
        assert_eq!(
            grades,
            [
                ("a-verified", Grade::Pass),
                ("b-changed", Grade::Unattempted),
                ("c-unpinned", Grade::Unattempted)
            ]
        );
        let disagreements = compare(&ours, &peer);
        let ids: Vec<&str> = disagreements.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["b-changed", "c-unpinned"]);
        assert!(disagreements[0].reason.contains("pinned digest"));
        assert!(disagreements[1].reason.contains("no pinned digest"));
    }
}
