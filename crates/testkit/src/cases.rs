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
//! not run. [`compare`] lists the cases two inventories of the same slice do
//! not agree on: a case only one holds, a case whose records pin different
//! inputs or grade it as a different case type or under a different profile,
//! a case the peer did not execute, a case this engine did not execute and a
//! case graded differently, each with its reason. The export of a group slice
//! or of a slice reported apart from its row's counts is marked
//! [`Coverage::Unreconciled`], and the replay and the comparison carry that
//! mark, because no count establishes that such a slice holds every case its
//! run produced.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use thin_rust_error::{ErrorValue, IoFailure, StructuredError};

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
/// The record kind an unreconciled inventory carries in its body ([`Coverage`]),
/// so the file's body digest covers the mark.
const COVERAGE_KIND: &str = "coverage";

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

/// Whether an inventory's cases are known to be every case its run reported.
///
/// [`Inventory::export`] states it, an export file carries it, and [`replay`]
/// and [`compare`] pass it on, so a consumer of a peer comparison sees when no
/// count stands behind the case set it compared.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Coverage {
    /// The default: no coverage mark. A whole-run inventory carries it and
    /// writes no coverage record, even when it holds group or apart slices.
    /// An export carries it only when its slice counts its cases in its matrix
    /// row ([`RowUnit::Case`]), so the row's counts establish the case set
    /// once the caller reconciles them (`helper-census --conformance-cases
    /// --export` does).
    #[default]
    Counted,
    /// The export holds a slice whose row does not count its cases: one
    /// marked [`RowUnit::Apart`], or one marked [`RowUnit::Group`], whose row
    /// counts groups and so cannot show that a group lost none of its cases.
    /// No count establishes that it holds every case the run produced. The
    /// file carries the body record `coverage` `unreconciled`, inside the
    /// body digest, so the mark cannot be dropped from a file that still
    /// verifies.
    Unreconciled,
}

impl Coverage {
    /// The value of the `coverage` record an unreconciled inventory carries.
    const UNRECONCILED: &'static str = "unreconciled";

    /// The weaker of two coverages: unreconciled when either is.
    #[must_use]
    pub fn and(self, other: Self) -> Self {
        self.max(other)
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
    /// An inventory file does not declare the inventory format.
    Format {
        /// The format the file declares, if any.
        found: Option<String>,
    },
    /// An inventory line holds no record kind.
    EmptyRecord {
        /// The 1-based line number.
        line: usize,
    },
    /// An inventory line names a record kind other than `slice` or `case`.
    RecordKind {
        /// The 1-based line number.
        line: usize,
        /// The kind found.
        kind: String,
    },
    /// Collecting the records of an inventory file refused them: a double
    /// count, a conflicting slice or an undeclared slice.
    Collection(Finding),
    /// [`Inventory::export`] was asked for a slice the inventory does not hold.
    NoSlice {
        /// The slice asked for.
        slice: String,
    },
    /// [`replay`] was handed an export that does not hold exactly one slice.
    ReplaySlices {
        /// The number of slices the export holds.
        found: usize,
    },
    /// [`replay`] could not make the workspace path absolute.
    Workspace {
        /// The workspace path given.
        path: PathBuf,
        /// The native I/O failure; its kind is what the message names.
        cause: IoFailure,
    },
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
            Self::Format { found } => write!(
                f,
                "case inventory: the file does not declare `{FORMAT_KEY}: {FORMAT}` (found {found:?})"
            ),
            Self::EmptyRecord { line } => write!(f, "case inventory: line {line} holds no record"),
            Self::RecordKind { line, kind } => {
                write!(f, "case inventory: line {line} has record kind {kind:?}")
            }
            Self::Collection(finding) => write!(f, "case inventory: {finding}"),
            Self::NoSlice { slice } => write!(f, "case inventory: no slice {slice:?} to export"),
            Self::ReplaySlices { found } => write!(
                f,
                "case inventory: a replay export holds exactly one slice, found {found}"
            ),
            Self::Workspace { path, cause } => write!(
                f,
                "case inventory: workspace {} cannot be made absolute: {}",
                path.display(),
                cause.kind()
            ),
        }
    }
}

impl std::error::Error for RecordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Field(error) => Some(error),
            Self::Workspace { cause, .. } => Some(cause),
            _ => None,
        }
    }
}

impl StructuredError for RecordError {
    thin_rust_error::error_visit! {
        Field(error) => "case-record-field" { "cause" => Cause(error) },
        FieldCount { kind, expected, found } => "case-record-field-count" {
            "kind" => Code(kind),
            "expected" => Unsigned(*expected as u128),
            "found" => Unsigned(*found as u128),
        },
        Value { field, value, reason } => "case-record-value" {
            "field" => Code(field),
            "value" => Text(value),
            "reason" => Message(reason),
        },
        Format { found } => "case-inventory-format" {
            "found" => Value(found.as_deref().map_or(ErrorValue::Absent, ErrorValue::Text)),
        },
        EmptyRecord { line } => "case-inventory-empty-record" {
            "line" => Unsigned(*line as u128),
        },
        RecordKind { line, kind } => "case-inventory-record-kind" {
            "line" => Unsigned(*line as u128),
            "kind" => Text(kind),
        },
        Collection(finding) => "case-inventory-collection" { "finding" => Record(finding) },
        NoSlice { slice } => "case-inventory-no-slice" { "slice" => Text(slice) },
        ReplaySlices { found } => "case-inventory-replay-slices" {
            "found" => Unsigned(*found as u128),
        },
        Workspace { path, cause } => "case-inventory-workspace" {
            "path" => Bytes(path.as_os_str().as_encoded_bytes()),
            "cause" => Cause(cause),
        },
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
    /// unattempted and an inapplicable case state their reason; the manifest is
    /// a `/`-separated workspace-relative path that cannot leave the workspace:
    /// not absolute, no `\\`, no `..` component.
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
        if !is_confined(&self.manifest) {
            return Err(RecordError::Value {
                field: "manifest",
                value: self.manifest.clone(),
                reason: "a `/`-separated path relative to the workspace, with no `..` component",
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

/// Whether `manifest` names a file inside whatever workspace it is joined to:
/// relative, `/`-separated (no `\\`, no drive prefix such as `C:` or root) and with no `..`
/// component. A `.` inside a name, such as `a/b.ttl` or `a/..b`, is ordinary.
fn is_confined(manifest: &str) -> bool {
    let drive_relative = manifest
        .as_bytes()
        .first_chunk::<2>()
        .is_some_and(|[letter, colon]| letter.is_ascii_alphabetic() && *colon == b':');
    !drive_relative
        && !manifest.starts_with('/')
        && !manifest.contains('\\')
        && !Path::new(manifest).has_root()
        && !Path::new(manifest).is_absolute()
        && manifest.split('/').all(|component| component != "..")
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

impl StructuredError for Finding {
    thin_rust_error::error_visit! {
        DoubleCount { slice, id } => "case-double-count" {
            "slice" => Text(slice),
            "id" => Text(id),
        },
        ConflictingSlice { slice } => "case-conflicting-slice" { "slice" => Text(slice) },
        UndeclaredSlice { slice, id } => "case-undeclared-slice" {
            "slice" => Text(slice),
            "id" => Text(id),
        },
        Lost { slice, id } => "case-lost" { "slice" => Text(slice), "id" => Text(id) },
        Added { slice, id } => "case-added" { "slice" => Text(slice), "id" => Text(id) },
        OriginChanged { slice, id, committed, live } => "case-origin-changed" {
            "slice" => Text(slice),
            "id" => Text(id),
            "committed" => List(committed.iter().map(|field| ErrorValue::Text(field))),
            "live" => List(live.iter().map(|field| ErrorValue::Text(field))),
        },
        OutcomeChanged { slice, id, committed, live } => "case-outcome-changed" {
            "slice" => Text(slice),
            "id" => Text(id),
            "committed" => Text(committed),
            "live" => Text(live),
        },
        SliceChanged { slice, committed, live } => "case-slice-changed" {
            "slice" => Text(slice),
            "committed" => Text(committed),
            "live" => Text(live),
        },
    }
}

/// Every slice and case of a run, keyed by slice and case identifier.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    slices: BTreeMap<String, SliceRecord>,
    cases: BTreeMap<(String, String), CaseRecord>,
    coverage: Coverage,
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

    /// Whether the cases are known to be every case the run reported.
    #[must_use]
    pub const fn coverage(&self) -> Coverage {
        self.coverage
    }

    /// The inventory as a digest-verified [`crate::vectors`] file: every slice
    /// record, then every case record, each sorted, one per line, with the
    /// record kind as the first field. An [`Coverage::Unreconciled`] inventory
    /// carries one `coverage` record, `unreconciled`, before its slices; the
    /// body digest covers it.
    #[must_use]
    pub fn render(&self) -> String {
        let mut recorder = Recorder::new();
        let mut build = || -> Result<(), VectorError> {
            recorder.comment("Conformance case inventory: one slice or case record per line.")?;
            recorder.comment(
                "Generated by `helper-census --conformance-cases --write`; do not edit.",
            )?;
            recorder.header(FORMAT_KEY, FORMAT)?;
            if self.coverage == Coverage::Unreconciled {
                recorder.record(&encoded(COVERAGE_KIND, &[Coverage::UNRECONCILED]))?;
            }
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
        let declared = file.header(FORMAT_KEY);
        if declared != Some(FORMAT) {
            return Err(RecordError::Format {
                found: declared.map(str::to_owned),
            });
        }
        let mut coverage = Coverage::Counted;
        let mut lines = Vec::with_capacity(file.records().len());
        for record in file.records() {
            let fields = record
                .fields
                .iter()
                .map(|field| vectors::decode_str(field))
                .collect::<Result<Vec<_>, _>>()?;
            let Some((kind, rest)) = fields.split_first() else {
                return Err(RecordError::EmptyRecord { line: record.line });
            };
            lines.push(match kind.as_str() {
                COVERAGE_KIND => {
                    match (rest, coverage) {
                        ([value], Coverage::Counted) if value == Coverage::UNRECONCILED => {
                            coverage = Coverage::Unreconciled;
                        }
                        _ => {
                            return Err(RecordError::Value {
                                field: COVERAGE_KIND,
                                value: rest.join("\t"),
                                reason: "at most one coverage record, `unreconciled`",
                            });
                        }
                    }
                    continue;
                }
                "slice" => Line::Slice(SliceRecord::from_fields(rest)?),
                "case" => Line::Case(CaseRecord::from_fields(rest)?),
                other => {
                    return Err(RecordError::RecordKind {
                        line: record.line,
                        kind: other.to_owned(),
                    });
                }
            });
        }
        let (inventory, findings) = Self::collect(lines);
        if let Some(finding) = findings.into_iter().next() {
            return Err(RecordError::Collection(finding));
        }
        Ok(Self {
            coverage,
            ..inventory
        })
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
    /// The export holds the cases this inventory holds. For a slice whose row
    /// counts its cases ([`RowUnit::Case`]) the export is [`Coverage::Counted`],
    /// and a caller that hands it to a peer establishes coverage first, by
    /// reconciling the slice's cases with the counts its run reported
    /// (`helper-census --conformance-cases --export` does). A slice marked
    /// [`RowUnit::Group`] reconciles only its groups, which a group that lost
    /// some of its cases still satisfies, and one marked [`RowUnit::Apart`]
    /// has no count at all, so either export is [`Coverage::Unreconciled`] and
    /// says so in its file. An inventory that is itself unreconciled keeps that
    /// mark.
    ///
    /// # Errors
    ///
    /// [`RecordError::NoSlice`] when the inventory holds no slice `slice`.
    pub fn export(&self, slice: &str) -> Result<Self, RecordError> {
        let record = self.slices.get(slice).ok_or_else(|| RecordError::NoSlice {
            slice: slice.to_owned(),
        })?;
        let own = match record.row_unit {
            RowUnit::Case => Coverage::Counted,
            RowUnit::Group | RowUnit::Apart => Coverage::Unreconciled,
        };
        Ok(Self {
            slices: BTreeMap::from([(slice.to_owned(), record.clone())]),
            cases: self
                .cases_of(slice)
                .map(|case| ((case.slice.clone(), case.id.clone()), case.clone()))
                .collect(),
            coverage: self.coverage.and(own),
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
/// pinned digest. The adapter reads the manifest, executes the case with its
/// engine and grades that engine's outcome against the declared expectation.
/// It uses the native case record to identify and verify the fixture.
pub trait PeerAdapter {
    /// The engine's name.
    fn engine(&self) -> &str;
    /// The engine's exact version or revision.
    fn version(&self) -> &str;
    /// Run one case.
    fn run(&mut self, case: &CaseRecord, manifest: &Path) -> PeerOutcome;
}

/// Replay every case of the single-slice `export` through `adapter`, reading
/// manifests under `workspace`, which is made absolute first (against the
/// current directory when it is relative; an empty path is the current
/// directory) so the adapter receives the absolute manifest path
/// [`PeerAdapter`] promises.
///
/// The result has the export's shape: the same slice identifier, with the
/// surface `peer:<engine>` and the engine's version, the export's
/// [`Coverage`], and one case per exported case carrying the adapter's outcome
/// and the export's pins unchanged. A case whose manifest is missing, resolves
/// outside the workspace (through a symbolic link; a record's own path cannot
/// leave it, see [`CaseRecord::validate`]), whose record pins no digest, or
/// whose manifest no longer matches its pinned digest is not run; it is
/// graded [`Grade::Unattempted`] with the reason. A manifest outside the
/// workspace is never read.
///
/// # Errors
///
/// [`RecordError::ReplaySlices`] when `export` does not hold exactly one
/// slice, and [`RecordError::Workspace`] when `workspace` cannot be made
/// absolute.
pub fn replay(
    export: &Inventory,
    workspace: &Path,
    adapter: &mut dyn PeerAdapter,
) -> Result<Inventory, RecordError> {
    let mut slices = export.slices.values();
    let (Some(slice), None) = (slices.next(), slices.next()) else {
        return Err(RecordError::ReplaySlices {
            found: export.slices.len(),
        });
    };
    // An empty path names the current directory, as it does for a relative
    // path's resolution.
    let base = if workspace.as_os_str().is_empty() {
        Path::new(".")
    } else {
        workspace
    };
    let workspace = std::path::absolute(base).map_err(|error| RecordError::Workspace {
        path: workspace.to_owned(),
        cause: IoFailure::from(error),
    })?;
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
        coverage: export.coverage,
    };
    // A symbolic link inside the workspace can still name a file outside it,
    // so the resolved manifest must lie under the resolved workspace before it
    // is read at all.
    let root = workspace.canonicalize();
    for case in export.cases.values() {
        let manifest = workspace.join(&case.manifest);
        let confined = match (&root, manifest.canonicalize()) {
            (Ok(root), Ok(resolved)) if resolved.starts_with(root) => Ok(resolved),
            (Ok(_), Ok(resolved)) => Err(format!(
                "{} resolves to {}, outside the workspace",
                case.manifest,
                resolved.display()
            )),
            (Err(error), _) => Err(format!("workspace {}: {error}", workspace.display())),
            (_, Err(error)) => Err(format!("{}: {error}", case.manifest)),
        };
        // The resolved path is both checked and read, so a link swapped after
        // the check cannot redirect the read.
        let read = confined.and_then(|resolved| {
            std::fs::read(&resolved)
                .map(|bytes| (resolved, bytes))
                .map_err(|error| format!("{}: {error}", case.manifest))
        });
        let outcome = match read {
            Ok(_) if case.digest.is_empty() => PeerOutcome {
                observed: "not-run".to_owned(),
                grade: Grade::Unattempted,
                reason: format!("{} carries no pinned digest to verify", case.manifest),
            },
            Ok((resolved, bytes)) if vectors::sha256_hex(&bytes) == case.digest => {
                adapter.run(case, &resolved)
            }
            Ok(_) => PeerOutcome {
                observed: "not-run".to_owned(),
                grade: Grade::Unattempted,
                reason: format!("{} does not match its pinned digest", case.manifest),
            },
            Err(reason) => PeerOutcome {
                observed: "not-run".to_owned(),
                grade: Grade::Unattempted,
                reason,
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

/// Why [`compare`] lists a case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisagreementKind {
    /// Only one side holds the case; the missing side reads `not-run`,
    /// [`Grade::Unattempted`].
    Missing,
    /// The two records pin different inputs (origin, root, revision, manifest
    /// or manifest digest) or grade the case as a different case type or
    /// under a different profile, so their grades are not evidence about one
    /// case and are not compared.
    Provenance,
    /// The peer did not execute the case: its grade is skipped, unattempted
    /// or inapplicable, whatever this engine's grade is.
    PeerNotAttempted,
    /// The peer executed the case and this engine did not: this engine's
    /// grade is skipped, unattempted or inapplicable.
    OursNotAttempted,
    /// Both engines executed the same pinned case and graded it differently.
    Grade,
}

/// One case two engines do not agree on, or one the peer could not apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disagreement {
    /// The slice the case belongs to.
    pub slice: String,
    /// The case identifier.
    pub id: String,
    /// Why the case is listed.
    pub kind: DisagreementKind,
    /// This engine's observed outcome and grade.
    pub ours: (String, Grade),
    /// The peer's observed outcome and grade.
    pub peer: (String, Grade),
    /// The peer's reason for its grade, or why the case is listed when the
    /// peer holds no record of it or pins another input.
    pub reason: String,
}

/// What makes two records evidence about the same graded case: the pinned
/// input ([`CaseRecord::origin_fields`]), the case type and the profile.
fn graded_as(case: &CaseRecord) -> ([&str; 5], &str, &str) {
    (case.origin_fields(), &case.kind, &case.profile)
}

/// What [`compare`] found: the disagreements, and whether the compared case
/// set is known to be whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    /// [`Coverage::Unreconciled`] when either side is: an empty
    /// [`Self::disagreements`] then means agreement on the cases compared, not
    /// on every case the run produced.
    pub coverage: Coverage,
    /// Every case the two sides do not agree on, in slice and identifier
    /// order.
    pub disagreements: Vec<Disagreement>,
}

/// Every case `ours` and `peer`, two inventories of the same slices, do not
/// agree on, in slice and identifier order: a case only one side holds
/// ([`DisagreementKind::Missing`]); a case whose two records pin different
/// inputs, or grade it as another case type or under another profile
/// ([`DisagreementKind::Provenance`]); a case the peer did not execute,
/// with its reason, even when this engine has the same grade
/// ([`DisagreementKind::PeerNotAttempted`]); a case the peer executed and this
/// engine did not ([`DisagreementKind::OursNotAttempted`]); and a case both
/// executed and graded differently ([`DisagreementKind::Grade`]). A case both
/// executed on the same pinned input, as the same type under the same profile,
/// with the same grade is agreement and is not listed.
/// The result carries the weaker [`Coverage`] of the two sides, so a
/// comparison of an unreconciled export stays marked unreconciled.
#[must_use]
pub fn compare(ours: &Inventory, peer: &Inventory) -> Comparison {
    let missing = || ("not-run".to_owned(), Grade::Unattempted);
    let mut keys: Vec<&(String, String)> = ours.cases.keys().chain(peer.cases.keys()).collect();
    keys.sort();
    keys.dedup();
    let disagreements = keys
        .into_iter()
        .filter_map(|key| {
            let left = ours.cases.get(key);
            let right = peer.cases.get(key);
            let (kind, reason) = match (left, right) {
                (Some(_), None) => (
                    DisagreementKind::Missing,
                    "the peer result holds no record of this case".to_owned(),
                ),
                (None, Some(right)) => (DisagreementKind::Missing, right.reason.clone()),
                (None, None) => return None,
                (Some(left), Some(right)) if graded_as(left) != graded_as(right) => (
                    DisagreementKind::Provenance,
                    format!(
                        "the records pin different inputs or grade the case differently: \
                         ours {:?}, the peer's {:?}",
                        graded_as(left),
                        graded_as(right)
                    ),
                ),
                (Some(_), Some(right)) if !right.grade.attempted() => {
                    (DisagreementKind::PeerNotAttempted, right.reason.clone())
                }
                (Some(left), Some(_)) if !left.grade.attempted() => (
                    DisagreementKind::OursNotAttempted,
                    format!("this engine did not execute the case: {}", left.reason),
                ),
                (Some(left), Some(right)) if left.grade != right.grade => {
                    (DisagreementKind::Grade, right.reason.clone())
                }
                (Some(_), Some(_)) => return None,
            };
            Some(Disagreement {
                slice: key.0.clone(),
                id: key.1.clone(),
                kind,
                ours: left.map_or_else(missing, |case| (case.observed.clone(), case.grade)),
                peer: right.map_or_else(missing, |case| (case.observed.clone(), case.grade)),
                reason,
            })
        })
        .collect();
    Comparison {
        coverage: ours.coverage.and(peer.coverage),
        disagreements,
    }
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

    /// A peer that accepts every case it is handed, counts the runs and keeps
    /// the manifest paths it was given.
    struct Stub {
        runs: usize,
        manifests: Vec<PathBuf>,
    }

    impl PeerAdapter for Stub {
        fn engine(&self) -> &'static str {
            "stub"
        }
        fn version(&self) -> &'static str {
            "0"
        }
        fn run(&mut self, _case: &CaseRecord, manifest: &Path) -> PeerOutcome {
            self.runs += 1;
            self.manifests.push(manifest.to_owned());
            PeerOutcome {
                observed: "accepted".to_owned(),
                grade: Grade::Pass,
                reason: String::new(),
            }
        }
    }

    /// Replay verifies the pinned manifest before a case runs: a matching digest
    /// runs the adapter with the absolute manifest path even when the workspace
    /// is given relative to the current directory, a changed manifest and a
    /// case that pins no digest are unattempted with their reason. `compare`
    /// lists exactly those, including an unpinned case this engine also left
    /// unattempted: equal non-execution grades are still missing peer evidence.
    #[test]
    fn replay_runs_a_verified_case_and_refuses_a_changed_or_unpinned_manifest() {
        let workspace = crate::paths::workspace_root!();
        let relative = Path::new("../..");
        let current = std::env::current_dir().expect("the test's current directory");
        assert_eq!(
            current.join(relative).canonicalize().ok(),
            workspace.canonicalize().ok(),
            "the test runs in its crate directory, two levels below the workspace"
        );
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
            make("c-unpinned", &Pin::inline(&pinned.path))
                .observed("not-run")
                .graded(Grade::Unattempted, "this run did not execute it"),
        ];
        let (ours, findings) = run(&cases);
        assert_eq!(findings, Vec::new());
        let export = ours.export("demo").expect("the slice exports");
        let mut stub = Stub {
            runs: 0,
            manifests: Vec::new(),
        };
        // An empty workspace is the current directory, the crate directory
        // here: a case pinned relative to it runs, with an absolute path.
        let crate_relative = Pin {
            path: "Cargo.toml".to_owned(),
            digest: pinned.digest,
        };
        let (local, findings) = run(&[make("a-verified", &crate_relative)]);
        assert_eq!(findings, Vec::new());
        let mut here = Stub {
            runs: 0,
            manifests: Vec::new(),
        };
        let from_here = replay(
            &local.export("demo").expect("the slice exports"),
            Path::new(""),
            &mut here,
        )
        .expect("an empty path replays");
        assert_eq!(here.runs, 1, "the crate-relative verified case runs");
        assert!(
            here.manifests.iter().all(|path| path.is_absolute()),
            "{:?}",
            here.manifests
        );
        assert_eq!(from_here.cases.len(), 1);
        let peer = replay(&export, relative, &mut stub).expect("one slice replays");
        assert_eq!(stub.runs, 1, "only the verified case reaches the adapter");
        assert!(
            stub.manifests.iter().all(|path| path.is_absolute()),
            "{:?}",
            stub.manifests
        );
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
        let comparison = compare(&ours, &peer);
        assert_eq!(comparison.coverage, Coverage::Counted);
        let disagreements = comparison.disagreements;
        let listed: Vec<(&str, DisagreementKind)> = disagreements
            .iter()
            .map(|d| (d.id.as_str(), d.kind))
            .collect();
        assert_eq!(
            listed,
            [
                ("b-changed", DisagreementKind::PeerNotAttempted),
                ("c-unpinned", DisagreementKind::PeerNotAttempted)
            ]
        );
        assert!(disagreements[0].reason.contains("pinned digest"));
        assert!(disagreements[1].reason.contains("no pinned digest"));
    }

    /// The export of a slice reported apart from its row is marked
    /// unreconciled, and the mark survives the export file, the replay and the
    /// comparison, so an empty disagreement list cannot read as agreement on a
    /// whole case set. The whole-run inventory and the export of a slice that
    /// counts its cases in its row carry no mark and write no coverage record,
    /// so the committed inventory's bytes do not change; a slice whose row
    /// counts groups exports unreconciled.
    #[test]
    fn an_apart_export_stays_marked_unreconciled_through_replay_and_compare() {
        let apart = SliceRecord {
            id: "aside".to_owned(),
            row_unit: RowUnit::Apart,
            ..slice()
        };
        let mut beside = case("x", "W3C");
        beside.slice = "aside".to_owned();
        let lines = [
            Line::Slice(slice()),
            Line::Slice(apart),
            Line::Case(case("a", "W3C")),
            Line::Case(beside),
        ];
        let (whole, findings) = Inventory::collect(lines);
        assert_eq!(findings, Vec::new());
        assert_eq!(whole.coverage(), Coverage::Counted);
        assert!(!whole.render().contains("coverage"));

        let counted = whole.export("demo").expect("the counted slice exports");
        assert_eq!(counted.coverage(), Coverage::Counted);

        let export = whole.export("aside").expect("the apart slice exports");
        assert_eq!(export.cases().count(), 1);
        let file = export.render();
        let mark = "\ncoverage\tunreconciled\n";
        assert!(file.contains(mark), "{file}");
        let read = Inventory::parse(&file).expect("the marked export reads back");
        assert_eq!(read.coverage(), Coverage::Unreconciled);
        // The mark is inside the body digest: a file that lost it no longer
        // verifies, so it cannot read back as counted.
        let stripped = file.replacen(mark, "\n", 1);
        assert!(
            matches!(Inventory::parse(&stripped), Err(RecordError::Field(_))),
            "a file whose coverage record was removed is refused"
        );
        let coverage_file = |values: &[&[&str]]| {
            let mut recorder = Recorder::new();
            recorder.header(FORMAT_KEY, FORMAT).expect("header");
            for value in values {
                recorder
                    .record(&encoded(COVERAGE_KIND, value))
                    .expect("coverage record");
            }
            recorder.render()
        };
        assert_eq!(
            Inventory::parse(&coverage_file(&[&["unreconciled"]]))
                .expect("one unreconciled record reads")
                .coverage(),
            Coverage::Unreconciled
        );
        for refused in [
            coverage_file(&[&["partial"]]),
            coverage_file(&[&["unreconciled"], &["unreconciled"]]),
        ] {
            assert!(
                matches!(
                    Inventory::parse(&refused),
                    Err(RecordError::Value {
                        field: COVERAGE_KIND,
                        ..
                    })
                ),
                "an unknown or repeated coverage record is refused"
            );
        }

        // A slice whose row counts groups reconciles its groups only, which a
        // group that lost cases still satisfies: its export is unreconciled.
        let grouped = SliceRecord {
            id: "grouped".to_owned(),
            row_unit: RowUnit::Group,
            ..slice()
        };
        let mut member = case("y", "W3C");
        member.slice = "grouped".to_owned();
        let (with_group, findings) = Inventory::collect([Line::Slice(grouped), Line::Case(member)]);
        assert_eq!(findings, Vec::new());
        assert_eq!(
            with_group
                .export("grouped")
                .expect("the group slice exports")
                .coverage(),
            Coverage::Unreconciled
        );

        let mut stub = Stub {
            runs: 0,
            manifests: Vec::new(),
        };
        let peer = replay(&read, Path::new("."), &mut stub).expect("one slice replays");
        assert_eq!(peer.coverage(), Coverage::Unreconciled);
        assert_eq!(compare(&whole, &peer).coverage, Coverage::Unreconciled);
        assert_eq!(compare(&whole, &whole).coverage, Coverage::Counted);
    }

    /// `compare` refuses to call equal grades agreement when the two records
    /// pin different inputs, and calls the same grades on the same pins
    /// agreement.
    #[test]
    fn compare_names_a_provenance_mismatch_behind_equal_grades() {
        let (ours, findings) = run(&[case("a", "W3C"), case("b", "W3C")]);
        assert_eq!(findings, Vec::new());
        assert_eq!(compare(&ours, &ours).disagreements, Vec::new());
        let mut repinned = case("b", "W3C");
        repinned.digest = "0".repeat(64);
        let (peer, findings) = run(&[case("a", "W3C"), repinned]);
        assert_eq!(findings, Vec::new());
        let disagreements = compare(&ours, &peer).disagreements;
        assert_eq!(disagreements.len(), 1, "{disagreements:?}");
        assert_eq!(disagreements[0].id, "b");
        assert_eq!(disagreements[0].kind, DisagreementKind::Provenance);
        assert_eq!(disagreements[0].ours.1, disagreements[0].peer.1);
    }

    /// Equal grades on the same pinned input are not agreement when the two
    /// records grade the case as another type or under another profile; the
    /// same type and profile are.
    #[test]
    fn compare_names_a_kind_or_profile_change_behind_equal_grades() {
        let (ours, _) = run(&[case("a", "W3C")]);
        let mut retyped = case("a", "W3C");
        retyped.kind = "syntax".to_owned();
        let mut reprofiled = case("a", "W3C");
        reprofiled.profile = "Demo 2027-01-01".to_owned();
        for changed in [retyped, reprofiled] {
            let (peer, _) = run(&[changed]);
            let listed = compare(&ours, &peer).disagreements;
            assert_eq!(listed.len(), 1, "{listed:?}");
            assert_eq!(listed[0].kind, DisagreementKind::Provenance);
        }
        let (same, _) = run(&[case("a", "W3C")]);
        assert_eq!(compare(&ours, &same).disagreements, Vec::new());
    }

    /// A case the peer executed and this engine did not is listed as this
    /// engine's non-attempt, never as a grade disagreement; two executions
    /// graded differently remain a grade disagreement.
    #[test]
    fn compare_names_a_local_non_attempt_apart_from_a_grade_change() {
        let skipped = case("a", "W3C")
            .observed("skipped")
            .graded(Grade::Skipped, "not implemented here");
        let failed = case("b", "W3C")
            .observed("accepted")
            .graded(Grade::Fail, "wrong answer");
        let (ours, _) = run(&[skipped, failed]);
        let (peer, _) = run(&[case("a", "W3C"), case("b", "W3C")]);
        let listed: Vec<(String, DisagreementKind)> = compare(&ours, &peer)
            .disagreements
            .into_iter()
            .map(|d| (d.id, d.kind))
            .collect();
        assert_eq!(
            listed,
            [
                ("a".to_owned(), DisagreementKind::OursNotAttempted),
                ("b".to_owned(), DisagreementKind::Grade)
            ]
        );
    }

    /// A manifest path that could leave the workspace is refused when the
    /// record is read: an absolute path, a `..` component and a `\\`
    /// separator. A plain relative path and a name holding dots read.
    #[test]
    fn a_manifest_path_that_leaves_the_workspace_is_refused() {
        let with_manifest = |manifest: &str| {
            let mut record = case("a", "W3C");
            record.manifest = manifest.to_owned();
            record.validate()
        };
        for refused in [
            "/etc/passwd",
            "../outside.ttl",
            "suite/../../x.ttl",
            "suite\\x.ttl",
            "C:x.ttl",
        ] {
            assert!(
                matches!(
                    with_manifest(refused),
                    Err(RecordError::Value {
                        field: "manifest",
                        ..
                    })
                ),
                "{refused} is refused"
            );
        }
        for accepted in [
            "suite/demo/manifest.ttl",
            "suite/..d/a.b.ttl",
            "./suite/x.ttl",
            "suite/c:x.ttl",
        ] {
            assert_eq!(with_manifest(accepted), Ok(()), "{accepted} reads");
        }
    }

    /// A symbolic link inside the workspace that names a file outside it is
    /// not read by replay, whatever the digest says; a file inside runs.
    #[cfg(unix)]
    #[test]
    fn replay_does_not_read_a_manifest_that_resolves_outside_the_workspace() {
        let base =
            std::env::temp_dir().join(format!("purrdf-replay-confine-{}", std::process::id()));
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).expect("make the workspace");
        let outside = base.join("outside.ttl");
        let inside = workspace.join("inside.ttl");
        let link = workspace.join("link.ttl");
        std::fs::write(&outside, "outside").expect("write the outside file");
        std::fs::write(&inside, "inside").expect("write the inside file");
        std::os::unix::fs::symlink(&outside, &link).expect("link to the outside file");
        let pinned = |path: &str, bytes: &[u8]| Pin {
            path: path.to_owned(),
            digest: vectors::sha256_hex(bytes),
        };
        let source = Source {
            origin: "demo",
            root: "workspace",
            revision: "first-party",
            profile: "Demo 2026-01-01",
        };
        let make = |id: &str, pin: &Pin| {
            CaseRecord::new("demo", &source, pin, id)
                .kind("eval")
                .group("g")
        };
        let (ours, findings) = run(&[
            make("inside", &pinned("inside.ttl", b"inside")),
            make("linked", &pinned("link.ttl", b"outside")),
        ]);
        assert_eq!(findings, Vec::new());
        let mut stub = Stub {
            runs: 0,
            manifests: Vec::new(),
        };
        let peer = replay(
            &ours.export("demo").expect("exports"),
            &workspace,
            &mut stub,
        )
        .expect("one slice replays");
        for file in [&link, &inside, &outside] {
            std::fs::remove_file(file).expect("remove a fixture file");
        }
        std::fs::remove_dir(&workspace).expect("remove the workspace");
        std::fs::remove_dir(&base).expect("remove the fixture directory");
        assert_eq!(stub.runs, 1, "only the file inside the workspace runs");
        let linked = peer
            .cases()
            .find(|case| case.id == "linked")
            .expect("the linked case is recorded");
        assert_eq!(linked.grade, Grade::Unattempted);
        assert!(
            linked.reason.contains("outside the workspace"),
            "{}",
            linked.reason
        );
    }

    /// A workspace that cannot be made absolute keeps the native I/O failure
    /// as the error's source, and a copy of the error is equal to it.
    #[test]
    fn a_workspace_error_keeps_its_native_cause() {
        let error = RecordError::Workspace {
            path: PathBuf::from("w"),
            cause: IoFailure::from(std::io::Error::from(std::io::ErrorKind::NotFound)),
        };
        let source = std::error::Error::source(&error).expect("the native cause");
        let cause = source
            .downcast_ref::<IoFailure>()
            .expect("the cause is the I/O failure");
        assert_eq!(cause.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(error.clone(), error);
        assert!(error.to_string().contains("not found"), "{error}");
    }

    /// An inventory file that double-counts a case is refused with the finding
    /// itself as typed error data, not its rendering; the same file without
    /// the second record reads back.
    #[test]
    fn parse_keeps_a_collection_finding_as_typed_error_data() {
        let file = |records: &[CaseRecord]| {
            let mut recorder = Recorder::new();
            recorder.header(FORMAT_KEY, FORMAT).expect("header");
            recorder
                .record(&encoded("slice", &slice().fields()))
                .expect("slice record");
            for record in records {
                recorder
                    .record(&encoded("case", &record.fields()))
                    .expect("case record");
            }
            recorder.render()
        };
        let error = Inventory::parse(&file(&[case("a", "W3C"), case("a", "W3C")]))
            .expect_err("a double count is refused");
        assert_eq!(
            error,
            RecordError::Collection(Finding::DoubleCount {
                slice: "demo".into(),
                id: "a".into()
            })
        );
        let capture = crate::error_capture::Capture::read(&error);
        assert_eq!(capture.code, "case-inventory-collection");
        let read = Inventory::parse(&file(&[case("a", "W3C")])).expect("one record reads back");
        assert_eq!(read.cases().count(), 1);
    }
}
