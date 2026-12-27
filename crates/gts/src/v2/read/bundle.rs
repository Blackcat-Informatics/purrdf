// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The native whole-file Bundle traversal.

use std::borrow::Cow;
use std::collections::TryReserveError;
use std::io::{self, Write};
use std::ops::Range;

use crate::v2::fields::{push, write_uint};
use crate::v2::profile::slot;
use crate::v2::writer::Buffer;
use crate::v2::{
    DIGEST_LENGTH, Line, Profile, ProfileCheck, ProfileViolation, Referent, ResolvedLeaf, Term,
};
use crate::{FastMap, FastSet};

use super::Plaintext;
use super::file_findings::write_legacy_result;
use super::report_file::RetainedFileReport;
use super::report_header::ReaderClaim;
use super::{
    RdfGraph, ReadError, ReadFailure, ReadGraph, ReadLimits, RebuildState, SignatureInputs,
    StoppedChild, WholeFileRead, WholeReadCharge, shallow_file_outcome,
};

const CLASS: &str = "https://w3id.org/gts/pf/bundle#NestedFile";
const MAX_BYTES: u64 = 1 << 32;
const MAX_DEPTH: u8 = 4;
type Digest = [u8; DIGEST_LENGTH];

/// Numbered checks of the whole-file Bundle profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
#[non_exhaustive]
pub enum BundleCheck {
    /// A declared term does not have exactly one blob binding.
    Binding = 1,
    /// A bound blob exceeds the Bundle size ceiling.
    Size = 2,
    /// A bound blob has no available bytes.
    BytesUnavailable = 3,
    /// The nested read does not describe a generation 2 file.
    NotAFile = 4,
    /// A nested file occurs below the Bundle depth ceiling.
    Depth = 5,
}

impl BundleCheck {
    /// Registered Bundle check label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Binding => "bundle_binding",
            Self::Size => "bundle_size",
            Self::BytesUnavailable => "bundle_bytes_unavailable",
            Self::NotAFile => "bundle_not_a_file",
            Self::Depth => "bundle_depth",
        }
    }
}

const CHECKS: [BundleCheck; 5] = [
    BundleCheck::Binding,
    BundleCheck::Size,
    BundleCheck::BytesUnavailable,
    BundleCheck::NotAFile,
    BundleCheck::Depth,
];

/// A Bundle declaration cannot be authored from the supplied fold.
#[derive(Debug)]
#[non_exhaustive]
pub enum BundleWriteProblem {
    /// A declaration fails a local binding, size or availability check.
    Check {
        /// Failed check.
        check: BundleCheck,
        /// Number of terms that fail it.
        count: u64,
    },
    /// A refusal left these bindings without verified bytes.
    Unchecked(u64),
    /// The supplied bytes did not establish a complete generation 2 file.
    NestedFile(Digest),
    /// The source read limits did not permit validating the supplied bytes.
    Capacity(Digest),
    /// A specific native read failure prevented validating the blob.
    Read {
        /// Digest of the bound blob.
        digest: Digest,
        /// Original failure from the nested reader.
        cause: Box<ReadError>,
    },
}

impl std::fmt::Display for BundleWriteProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Check { check, count } => {
                write!(
                    formatter,
                    "Bundle check {} failed for {count} terms",
                    check.label()
                )
            }
            Self::Unchecked(count) => {
                write!(formatter, "Bundle has {count} unchecked blob bindings")
            }
            Self::NestedFile(digest) => write!(
                formatter,
                "bound blob {} was not established as a complete generation 2 file",
                purrdf_hash::hex::Lower(digest)
            ),
            Self::Capacity(digest) => write!(
                formatter,
                "source read limits prevented validating Bundle blob {}; reread with sufficient capacity",
                purrdf_hash::hex::Lower(digest)
            ),
            Self::Read { digest, cause } => write!(
                formatter,
                "could not validate Bundle blob {}: {cause}",
                purrdf_hash::hex::Lower(digest)
            ),
        }
    }
}

impl std::error::Error for BundleWriteProblem {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { cause, .. } => Some(cause.as_ref()),
            _ => None,
        }
    }
}

impl thin_rust_error::StructuredError for BundleWriteProblem {
    thin_rust_error::error_visit! {
        Check { check, count } => "gts-v2-bundle-write-check" {
            "check" => Unsigned(*check as u128),
            "count" => Unsigned(u128::from(*count)),
        },
        Unchecked(count) => "gts-v2-bundle-write-unchecked" { "count" => Unsigned(u128::from(*count)) },
        NestedFile(digest) => "gts-v2-bundle-write-nested-file" { "digest" => Bytes(digest) },
        Capacity(digest) => "gts-v2-bundle-write-capacity" { "digest" => Bytes(digest) },
        Read { digest, cause } => "gts-v2-bundle-write-read" { "digest" => Bytes(digest), "cause" => Cause(cause.as_ref()) },
    }
}

pub(in crate::v2) fn validate_authoring(
    graph: &RdfGraph<'_>,
    source: &RdfGraph<'_>,
) -> Result<(), crate::v2::SegmentWriteError> {
    use crate::v2::SegmentWriteError;
    let claims = collect_claims(graph)?;
    if let Some((check, count)) = CHECKS
        .into_iter()
        .zip(claims.early)
        .find(|&(_, count)| count != 0)
    {
        return Err(SegmentWriteError::Bundle(BundleWriteProblem::Check {
            check,
            count,
        }));
    }
    if claims.unchecked_terms != 0 {
        return Err(SegmentWriteError::Bundle(BundleWriteProblem::Unchecked(
            claims.unchecked_terms,
        )));
    }
    let mut allowance = source.whole_read_limits;
    allowance.labelling.get_or_insert_with(Default::default);
    let (reports, [_, deep]) = traverse(
        graph,
        &claims.targets,
        &mut allowance,
        &SignatureInputs::default(),
        None,
        ReaderClaim::SecondOnly,
    )
    .map_err(SegmentWriteError::source_read)?;
    for report in reports {
        let digest = report.digest;
        let issue = match report.admission {
            Admission::Current | Admission::Depth => continue,
            Admission::Capacity => BundleWriteProblem::Capacity(digest),
            Admission::NotFile => BundleWriteProblem::NestedFile(digest),
            Admission::Registry(cause) => BundleWriteProblem::Read { digest, cause },
            Admission::Unchecked => BundleWriteProblem::Read {
                digest,
                cause: super::try_boxed(ReadError {
                    offset: 0,
                    failure: ReadFailure::UncheckedBundle,
                })?,
            },
        };
        return Err(SegmentWriteError::Bundle(issue));
    }
    if deep != 0 {
        return Err(SegmentWriteError::Bundle(BundleWriteProblem::Check {
            check: BundleCheck::Depth,
            count: deep,
        }));
    }
    Ok(())
}

// Keep eligibility independent of the PF-bundle framing verdict.
#[derive(Debug)]
enum Admission {
    Current,
    Unchecked,
    Capacity,
    Depth,
    NotFile,
    Registry(Box<ReadError>),
}

#[derive(Debug)]
enum ReportBody {
    Second(RetainedFileReport),
    First(Vec<crate::model::Diagnostic>),
    Unopened,
}

/// One nested read in breadth-first and encoded-name order.
#[derive(Debug)]
#[non_exhaustive]
pub struct NestedBundleRead {
    /// BLAKE3 digest of the qualified blob name.
    pub digest: Digest,
    /// Depth relative to the outer file, starting at one.
    pub depth: u8,
    admission: Admission,
    complete_view: bool,
    prefix: Vec<u8>,
    body: ReportBody,
}

impl NestedBundleRead {
    pub(super) fn registry_failure(&self) -> Option<ReadError> {
        let digest = self.digest;
        let (offset, failure) = match &self.admission {
            Admission::Current => return None,
            Admission::Unchecked => (0, ReadFailure::UncheckedBundle),
            Admission::Registry(error) => {
                let failure = match error.failure {
                    ReadFailure::Wire(cause) => ReadFailure::NestedWire { digest, cause },
                    ReadFailure::Registry(version) => ReadFailure::NestedRegistry {
                        digest,
                        version: Some(version),
                    },
                    _ => ReadFailure::NestedRegistry {
                        digest,
                        version: None,
                    },
                };
                (error.offset, failure)
            }
            Admission::Capacity => (0, ReadFailure::NestedCapacity(digest)),
            Admission::Depth => (0, ReadFailure::NestedDepth(digest)),
            Admission::NotFile => (0, ReadFailure::NestedFile(digest)),
        };
        Some(ReadError { offset, failure })
    }

    /// Write the P7 nested-result record, without the envelope of the outer read.
    /// The legacy encoder receives reader diagnostics only, never the nested fold.
    ///
    /// # Errors
    /// Returns the sink error or the caller's generation 1 encoding error.
    pub fn write_result<W: Write + ?Sized>(
        &self,
        sink: &mut W,
        legacy: impl FnOnce(&[crate::model::Diagnostic]) -> io::Result<Vec<u8>>,
    ) -> io::Result<()> {
        use purrdf_lex::cbor::head;
        sink.write_all(&[0x83, 0x82, 1])?;
        head::write_bytes(sink, &self.digest)?;
        write_uint(sink, u64::from(self.depth))?;
        match &self.body {
            ReportBody::First(diagnostics) => write_legacy_result(
                sink,
                |sink| sink.write_all(&self.prefix),
                &legacy(diagnostics)?,
            ),
            ReportBody::Second(report) => {
                sink.write_all(&self.prefix)?;
                report.write(sink)
            }
            ReportBody::Unopened => sink.write_all(&self.prefix),
        }
    }
}

pub(super) fn own_folds<'a>(
    bytes: &'a [u8],
    mut limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&'a crate::v2::sealing::SealingInputs>,
    mut evidence: super::InitialReadEvidence<'a>,
) -> Result<ReadGraph<'a>, ReadError> {
    super::charge_key_inputs(&mut limits, signatures, sealing, &mut evidence)?;
    super::read_and_label(bytes, limits, signatures, sealing, &mut evidence, None)
}

// Defer the Bundle traversal until the enclosing audience and the
// complete member have passed their independent checks.
pub(in crate::v2) fn read_carrier<'a>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&'a crate::v2::sealing::SealingInputs>,
) -> Result<ReadGraph<'a>, ReadError> {
    own_folds(
        bytes,
        limits,
        signatures,
        sealing,
        super::InitialReadEvidence::default(),
    )
}

impl RdfGraph<'_> {
    // Co-signing requires a complete view even for an ordinary leaf.
    // This policy is independent of the PF-bundle framing verdict.
    pub(in crate::v2) fn complete_signing_view(&self) -> bool {
        self.left_out == 0
            && matches!(self.visibility, crate::v2::Visibility::Complete { .. })
            && self
                .nested_bundle_reads
                .iter()
                .all(|read| read.complete_view)
    }

    /// The separate nested read results, in breadth-first order.
    #[must_use]
    pub fn nested_bundle_reads(&self) -> &[NestedBundleRead] {
        &self.nested_bundle_reads
    }
}

impl WholeFileRead<'_, '_> {
    /// Write the Bundle sidecar without altering the outer P7 read result.
    ///
    /// # Errors
    /// Returns the sink error or the caller's generation 1 encoding error.
    pub fn write_nested_results<W: Write + ?Sized>(
        &self,
        sink: &mut W,
        mut legacy: impl FnMut(&[crate::model::Diagnostic]) -> io::Result<Vec<u8>>,
    ) -> io::Result<()> {
        let reads = match self {
            Self::Opened(file) => match &file.graph {
                ReadGraph::Second(graph) => graph.nested_bundle_reads(),
                ReadGraph::First(_) => &[],
            },
            Self::Unopened(_) => &[],
        };
        purrdf_lex::cbor::head::write_head(sink, 4, reads.len() as u64)?;
        for read in reads {
            read.write_result(sink, &mut legacy)?;
        }
        Ok(())
    }
}

#[derive(Default)]
enum BindingCount {
    #[default]
    Absent,
    Single(Referent),
    Multiple,
}

#[derive(Default)]
struct BlobClaim {
    terms: u64,
    length: Option<u64>,
    present: bool,
    refused: bool,
    verified: Option<usize>,
}

/// Early findings count terms, while each remaining target names one blob.
struct Claims {
    early: [u64; 3],
    targets: Vec<Target>,
    unchecked_terms: u64,
}

impl Claims {
    fn complete(&self, graph: &RdfGraph<'_>) -> bool {
        // A term without a unique blob binding has no nested file.
        // An oversized or unavailable bound blob has an unread one.
        self.early[1..] == [0, 0]
            && self.unchecked_terms == 0
            && graph.item_refusal.is_none()
            && matches!(graph.visibility, crate::v2::Visibility::Complete { .. })
    }
}

struct Target {
    digest: Digest,
    terms: u64,
    verified: usize,
}

#[derive(Clone, Copy)]
enum BodyOwner {
    OuterBlob(usize),
    Decoded(usize),
}

enum Body {
    Empty,
    Slice {
        owner: BodyOwner,
        extent: Range<usize>,
    },
}

enum ChildBody {
    Reused(Body),
    Decoded(Plaintext),
}

impl Body {
    fn outer_blob(index: usize, graph: &RdfGraph<'_>) -> Self {
        Self::Slice {
            owner: BodyOwner::OuterBlob(index),
            extent: 0..graph.blobs[index].bytes.len(),
        }
    }

    fn bytes<'a>(&self, outer: &'a RdfGraph<'_>, decoded: &'a [Plaintext]) -> &'a [u8] {
        match self {
            Self::Empty => &[],
            Self::Slice { owner, extent } => {
                let bytes: &[u8] = match *owner {
                    BodyOwner::OuterBlob(index) => &outer.blobs[index].bytes,
                    BodyOwner::Decoded(index) => decoded[index].as_slice(),
                };
                &bytes[extent.clone()]
            }
        }
    }

    fn child(&self, input: &[u8], child: Cow<'_, [u8]>) -> Result<ChildBody, ReadFailure> {
        if child.is_empty() {
            return Ok(ChildBody::Reused(Self::Empty));
        }
        match child {
            Cow::Owned(bytes) => Ok(ChildBody::Decoded(Plaintext(bytes))),
            Cow::Borrowed(bytes) => {
                let Self::Slice { owner, extent } = self else {
                    return Err(ReadFailure::BundleBlobRange);
                };
                let offset = bytes
                    .as_ptr()
                    .addr()
                    .checked_sub(input.as_ptr().addr())
                    .ok_or(ReadFailure::BundleBlobRange)?;
                let end = offset
                    .checked_add(bytes.len())
                    .filter(|&end| end <= input.len())
                    .ok_or(ReadFailure::BundleBlobRange)?;
                Ok(ChildBody::Reused(Self::Slice {
                    owner: *owner,
                    // The subrange lies in input, itself exactly this extent.
                    extent: extent.start + offset..extent.start + end,
                }))
            }
        }
    }
}

impl ChildBody {
    fn retain(self, decoded: &mut Vec<Plaintext>) -> Result<Body, TryReserveError> {
        match self {
            Self::Reused(body) => Ok(body),
            Self::Decoded(bytes) => {
                let extent = 0..bytes.as_slice().len();
                let index = decoded.len();
                push(decoded, bytes)?;
                Ok(Body::Slice {
                    owner: BodyOwner::Decoded(index),
                    extent,
                })
            }
        }
    }
}

#[derive(Default)]
struct TreeStatus {
    children: Vec<Target>,
    not_a_file: bool,
    consequences: Consequences,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Consequences {
    capacity_limited: bool,
    too_deep: bool,
}

impl Consequences {
    fn union(self, other: Self) -> Self {
        Self {
            capacity_limited: self.capacity_limited || other.capacity_limited,
            too_deep: self.too_deep || other.too_deep,
        }
    }
}

/// Each bit flows from a child to its parents at most once. Shared blobs can
/// point back to an earlier breadth level, so depth order alone does not
/// determine the order in which the consequences settle.
fn settle_tree(
    tree: &mut [TreeStatus],
    by_name: &FastMap<Digest, usize>,
) -> Result<(), TryReserveError> {
    let mut parents = Vec::new();
    parents.try_reserve_exact(tree.len())?;
    parents.resize_with(tree.len(), Vec::new);
    let mut queue = Vec::new();
    for (index, entry) in tree.iter_mut().enumerate() {
        for child in &entry.children {
            if let Some(&child_index) = by_name.get(&child.digest) {
                push(&mut parents[child_index], index)?;
            } else {
                // After traversal an unresolved verified target is one for
                // which no read was made because it is past the depth limit.
                entry.consequences.too_deep = true;
            }
        }
        if entry.consequences != Consequences::default() {
            push(&mut queue, index)?;
        }
    }
    let mut next = 0;
    while let Some(&child) = queue.get(next) {
        next += 1;
        let effects = tree[child].consequences;
        for &parent in &parents[child] {
            let status = &mut tree[parent].consequences;
            let combined = status.union(effects);
            if combined != *status {
                *status = combined;
                push(&mut queue, parent)?;
            }
        }
    }
    Ok(())
}

/// A capacity refusal below a target suppresses both late checks for it.
fn late_counts(
    targets: &[Target],
    tree: &[TreeStatus],
    by_name: &FastMap<Digest, usize>,
) -> [u64; 2] {
    let [mut invalid, mut too_deep] = [0; 2];
    for target in targets {
        match by_name.get(&target.digest).map(|&index| &tree[index]) {
            Some(entry) if entry.consequences.capacity_limited => {}
            Some(entry) if entry.not_a_file => invalid += target.terms,
            Some(entry) if !entry.consequences.too_deep => {}
            _ => too_deep += target.terms,
        }
    }
    [invalid, too_deep]
}

fn collect_claims(graph: &RdfGraph<'_>) -> Result<Claims, TryReserveError> {
    use purrdf_iri::vocab::rdf;

    let visible = &graph.references.visible;
    let mut terms = FastMap::default();
    for line in graph.rdf.lines() {
        let Line::Quad([subject, predicate, class], None) = line else {
            continue;
        };
        if !visible.hides_line(line)
            && matches!(
                graph.rdf.term(subject),
                Some(Term::Iri(_) | Term::Blank { .. })
            )
            && matches!(graph.rdf.term(predicate), Some(Term::Iri(iri)) if iri.as_ref() == rdf::TYPE)
            && matches!(graph.rdf.term(class), Some(Term::Iri(iri)) if iri.as_ref() == CLASS)
        {
            slot(&mut terms, subject)?;
        }
    }
    for (index, binding) in graph.references.bindings.iter().enumerate() {
        if let ResolvedLeaf::Named(subject) = binding.term
            && let Some(prior) = terms.get_mut(&subject)
            && !visible.hides_binding(index)
        {
            *prior = match prior {
                BindingCount::Absent => BindingCount::Single(binding.referent),
                _ => BindingCount::Multiple,
            };
        }
    }

    let mut early = [0; 3];
    let mut blobs = FastMap::<Digest, BlobClaim>::default();
    for binding in terms.into_values() {
        if let BindingCount::Single(Referent::Blob(digest)) = binding {
            slot(&mut blobs, digest)?.terms += 1;
        } else {
            early[0] += 1;
        }
    }
    for entry in &graph.blob_set {
        if let Some(blob) = blobs.get_mut(&entry.name.digest) {
            blob.length = Some(entry.name.length);
            blob.present = entry.present;
        }
    }
    for (index, verified) in graph.blobs.iter().enumerate() {
        if let Some(blob) = blobs.get_mut(&verified.name.digest) {
            blob.verified.get_or_insert(index);
        }
    }
    for rebuild in &graph.rebuilds {
        if !rebuild.is_value
            && matches!(rebuild.state, RebuildState::Refused { .. })
            && let Some(blob) = blobs.get_mut(&rebuild.name.digest)
        {
            blob.refused = true;
        }
    }
    let mut targets = Vec::new();
    let mut unchecked_terms = 0;
    for (digest, blob) in blobs {
        if blob.length.is_some_and(|length| length > MAX_BYTES) {
            early[1] += blob.terms;
        } else if blob.verified.is_none() && blob.refused {
            // A refused rebuild leaves this name unchecked, not incomplete.
            unchecked_terms += blob.terms;
        } else if let Some(verified) = blob.verified.filter(|_| blob.present) {
            push(
                &mut targets,
                Target {
                    digest,
                    terms: blob.terms,
                    verified,
                },
            )?;
        } else {
            early[2] += blob.terms;
        }
    }
    // Every name uses the same algorithm and digest size on this registry.
    // The encoded name therefore sorts in the order of its digest bytes.
    targets.sort_unstable_by_key(|target| target.digest);
    Ok(Claims {
        early,
        targets,
        unchecked_terms,
    })
}

pub(super) fn reporting_segment(graph: &RdfGraph<'_>) -> Option<u64> {
    graph
        .profile_declarations
        .iter()
        .rev()
        .find(|declaration| declaration.profile == Profile::Bundle)
        .map(|declaration| declaration.segment)
}

fn io_failure(error: io::Error) -> ReadError {
    ReadError {
        offset: 0,
        failure: ReadFailure::BundleReport(error.into()),
    }
}

impl RdfGraph<'_> {
    #[expect(
        clippy::result_large_err,
        reason = "preserve the native nested read failure"
    )]
    pub(in crate::v2) fn finish_bundle(
        &mut self,
        mut limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&crate::v2::sealing::SealingInputs>,
        readers: ReaderClaim,
    ) -> Result<ReadLimits, ReadError> {
        if reporting_segment(self).is_some() {
            self.nested_bundle_reads = evaluate(self, &mut limits, signatures, sealing, readers)?;
        } else {
            apply_charge(self.whole_read_charge, &mut limits)?;
        }
        Ok(limits)
    }
}

fn apply_charge(charge: WholeReadCharge, allowance: &mut ReadLimits) -> Result<(), ReadError> {
    *allowance = charge
        .deduct_from(*allowance)
        .map_err(|failure| ReadError { offset: 0, failure })?;
    Ok(())
}

fn violations(
    segment: u64,
    early: [u64; 3],
    late: [u64; 2],
) -> impl Iterator<Item = ProfileViolation> {
    CHECKS
        .into_iter()
        .zip(early.into_iter().chain(late))
        .filter_map(move |(check, count)| {
            (count != 0).then_some(ProfileViolation {
                segment,
                check: ProfileCheck::Bundle(check),
                position: None,
                offset: None,
                length: None,
                count: Some(count),
            })
        })
}

struct Visited {
    report: NestedBundleRead,
    segment: Option<u64>,
    early: [u64; 3],
    tree: TreeStatus,
    outgoing: Vec<(Digest, ChildBody)>,
}

fn unopened_capacity(file: &super::UnopenedFile<'_>) -> bool {
    file.finding.wire_fields().exceeds_capacity()
        || file
            .recovery
            .is_some_and(|finding| finding.wire_fields().exceeds_capacity())
}

#[expect(
    clippy::result_large_err,
    reason = "preserve the native nested read failure"
)]
fn visit(
    input: &[u8],
    (digest, depth): (Digest, u8),
    body: &Body,
    allowance: &mut ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&super::super::sealing::SealingInputs>,
    readers: ReaderClaim,
) -> Result<Visited, ReadError> {
    let read = shallow_file_outcome(input, *allowance, signatures, sealing, None, readers, true)?;
    let mut prefix = Buffer::default();
    let mut tree = TreeStatus {
        not_a_file: true,
        ..TreeStatus::default()
    };
    let mut segment = None;
    let mut early = [0; 3];
    let mut outgoing = Vec::new();
    let mut admission = Admission::NotFile;
    let mut complete_view = false;
    let payload = match read {
        WholeFileRead::Unopened(file) => {
            apply_charge(file.charge, allowance)?;
            tree.consequences.capacity_limited = unopened_capacity(&file);
            if tree.consequences.capacity_limited {
                admission = Admission::Capacity;
            }
            file.write_read_result(&mut prefix).map_err(io_failure)?;
            ReportBody::Unopened
        }
        WholeFileRead::Opened(file) => {
            file.header.write(&mut prefix).map_err(io_failure)?;
            match file.graph {
                ReadGraph::First(graph) => {
                    // P7 delimits the opener before delegating the remaining
                    // procedure to the unchanged first-generation reader.
                    apply_charge(
                        WholeReadCharge {
                            items: 1,
                            cryptographic_units: file.key_input_spent,
                            ..WholeReadCharge::default()
                        },
                        allowance,
                    )?;
                    ReportBody::First(graph.diagnostics)
                }
                ReadGraph::Second(mut graph) => {
                    apply_charge(graph.whole_read_charge, allowance)?;
                    segment = reporting_segment(&graph);
                    let report = graph.retain_file_read_result(segment).map_err(io_failure)?;
                    tree.not_a_file = report.verdict.not_a_file;
                    tree.consequences.capacity_limited = report.verdict.capacity_limited;
                    admission = if let Err(error) = graph.current_openers() {
                        Admission::Registry(
                            super::try_boxed(error).map_err(ReadError::fold_allocation)?,
                        )
                    } else if tree.consequences.capacity_limited {
                        Admission::Capacity
                    } else if tree.not_a_file {
                        Admission::NotFile
                    } else {
                        Admission::Current
                    };
                    if segment.is_some() {
                        let claims = collect_claims(&graph).map_err(ReadError::fold_allocation)?;
                        if matches!(admission, Admission::Current) && !claims.complete(&graph) {
                            admission = Admission::Unchecked;
                        }
                        early = claims.early;
                        if !tree.not_a_file {
                            tree.children = claims.targets;
                            if depth < MAX_DEPTH {
                                outgoing
                                    .try_reserve_exact(tree.children.len())
                                    .map_err(ReadError::fold_allocation)?;
                                for target in &tree.children {
                                    let bytes =
                                        std::mem::take(&mut graph.blobs[target.verified].bytes);
                                    outgoing.push((
                                        target.digest,
                                        body.child(input, bytes)
                                            .map_err(|failure| ReadError { offset: 0, failure })?,
                                    ));
                                }
                            }
                        }
                    }
                    complete_view =
                        graph.complete_signing_view() && graph.require_outer_content().is_ok();
                    ReportBody::Second(report)
                }
            }
        }
    };
    Ok(Visited {
        report: NestedBundleRead {
            digest,
            depth,
            admission,
            complete_view,
            prefix: prefix.into_inner(),
            body: payload,
        },
        segment,
        early,
        tree,
        outgoing,
    })
}

#[expect(
    clippy::result_large_err,
    reason = "preserve the native nested read failure"
)]
pub(super) fn evaluate(
    graph: &mut RdfGraph<'_>,
    allowance: &mut ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&super::super::sealing::SealingInputs>,
    readers: ReaderClaim,
) -> Result<Vec<NestedBundleRead>, ReadError> {
    let Some(segment) = reporting_segment(graph) else {
        return Ok(Vec::new());
    };
    allowance.labelling.get_or_insert_with(Default::default);
    apply_charge(graph.whole_read_charge, allowance)?;
    let root = collect_claims(graph).map_err(ReadError::fold_allocation)?;
    graph.bundle_checked = root.complete(graph);
    let (reports, late) = traverse(
        graph,
        &root.targets,
        allowance,
        signatures,
        sealing,
        readers,
    )?;
    for finding in violations(segment, root.early, late) {
        push(&mut graph.profile_violations, finding).map_err(ReadError::fold_allocation)?;
    }
    graph
        .profile_violations
        .sort_unstable_by_key(|finding| finding.key());
    Ok(reports)
}

#[expect(
    clippy::result_large_err,
    reason = "preserve the native nested read failure"
)]
fn traverse(
    graph: &RdfGraph<'_>,
    targets: &[Target],
    allowance: &mut ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&super::super::sealing::SealingInputs>,
    readers: ReaderClaim,
) -> Result<(Vec<NestedBundleRead>, [u64; 2]), ReadError> {
    let mut frontier = Vec::new();
    frontier
        .try_reserve_exact(targets.len())
        .map_err(ReadError::fold_allocation)?;
    frontier.extend(
        targets
            .iter()
            .map(|target| (target.digest, Body::outer_blob(target.verified, graph))),
    );
    let mut scheduled = FastSet::default();
    scheduled
        .try_reserve(frontier.len())
        .map_err(ReadError::fold_allocation)?;
    scheduled.extend(frontier.iter().map(|(digest, _)| *digest));
    let mut decoded = Vec::new();
    let mut reports = Vec::new();
    let mut result_segments = Vec::new();
    let mut tree = Vec::new();
    let mut by_name = FastMap::default();
    for depth in 1..=MAX_DEPTH {
        if frontier.is_empty() {
            break;
        }
        frontier.sort_unstable_by_key(|(digest, _)| *digest);
        let mut next = Vec::new();
        for (digest, body) in frontier {
            let visited = visit(
                body.bytes(graph, &decoded),
                (digest, depth),
                &body,
                allowance,
                signatures,
                sealing,
                readers,
            )
            .map_err(|mut error| {
                // A stop of a nested read names the nested file beside the
                // unchanged `read_stopped` value.
                if let ReadFailure::Stopped(stop) = &mut error.failure {
                    stop.child.get_or_insert(StoppedChild {
                        name: digest,
                        depth,
                    });
                }
                error
            })?;
            by_name.try_reserve(1).map_err(ReadError::fold_allocation)?;
            by_name.insert(digest, tree.len());
            push(&mut tree, visited.tree).map_err(ReadError::fold_allocation)?;
            push(&mut result_segments, (visited.segment, visited.early))
                .map_err(ReadError::fold_allocation)?;
            push(&mut reports, visited.report).map_err(ReadError::fold_allocation)?;
            for (child, bytes) in visited.outgoing {
                if !scheduled.contains(&child) {
                    scheduled
                        .try_reserve(1)
                        .map_err(ReadError::fold_allocation)?;
                    scheduled.insert(child);
                    let body = bytes
                        .retain(&mut decoded)
                        .map_err(ReadError::fold_allocation)?;
                    push(&mut next, (child, body)).map_err(ReadError::fold_allocation)?;
                }
            }
        }
        frontier = next;
    }

    settle_tree(&mut tree, &by_name).map_err(ReadError::fold_allocation)?;
    for ((report, (segment, early)), node) in reports.iter_mut().zip(result_segments).zip(&tree) {
        if report.depth == MAX_DEPTH
            && node.consequences.too_deep
            && matches!(report.admission, Admission::Current)
        {
            report.admission = Admission::Depth;
        }
        if let (Some(segment), ReportBody::Second(report)) = (segment, &mut report.body) {
            for finding in violations(segment, early, late_counts(&node.children, &tree, &by_name))
            {
                report.add_profile_finding(finding).map_err(io_failure)?;
            }
        }
    }
    Ok((reports, late_counts(targets, &tree, &by_name)))
}

#[cfg(test)]
mod tests {
    use purrdf_lex::cbor::{Limits, Value, decode_deterministic};

    use crate::v2::{
        FileFinding, ReadGraph, ReadLimits, SignatureInputs, WholeFileRead, read_with_file_outcome,
    };

    #[test]
    fn nested_legacy_dispatch_respects_item_allowance_and_returns_only_diagnostics() {
        use super::{Body, ReaderClaim, visit};

        let bytes = include_bytes!("../../../tests/fixtures/v2/P9/reader__first-and-second.bin");
        let direct = crate::reader::read(bytes, true, None);
        let keys = SignatureInputs::default();
        for items in [0, 1] {
            let mut limits = ReadLimits::default();
            limits.second_generation.items = items;
            let visited = visit(
                bytes,
                ([0; 32], 1),
                &Body::Empty,
                &mut limits,
                &keys,
                None,
                ReaderClaim::FirstAndSecond,
            )
            .unwrap();
            assert_eq!(limits.second_generation.items, 0);
            let mut bytes = Vec::new();
            let legacy = [0, 0xff, 0x42];
            visited
                .report
                .write_result(&mut bytes, |diagnostics| {
                    assert_eq!(items, 1);
                    assert_eq!(
                        format!("{diagnostics:?}"),
                        format!("{:?}", direct.diagnostics)
                    );
                    Ok(legacy.to_vec())
                })
                .unwrap();
            let record = decode_deterministic(&bytes, Limits::DEFAULT).unwrap();
            let envelope = record.as_array().unwrap()[2].as_array().unwrap();
            let result = envelope[6].as_array().unwrap();
            if items == 0 {
                assert!(visited.tree.consequences.capacity_limited);
                assert_eq!(result[0], Value::from(2_u64));
                assert_eq!(result[1].as_array().unwrap(), &[] as &[Value]);
            } else {
                assert_eq!(result, &[Value::from(1_u64), Value::Bytes(legacy.to_vec())]);
            }
        }
    }

    #[test]
    fn a_withheld_fold_still_charges_the_items_used_before_refusal() {
        let bytes =
            include_bytes!("../../../tests/fixtures/v2/P7/read__content-order.file-order-a.bin");
        let keys = SignatureInputs::default();
        let mut limits = ReadLimits::default();
        limits.second_generation.items = 1;
        let WholeFileRead::Opened(file) =
            read_with_file_outcome(bytes, limits, &keys, None).unwrap()
        else {
            panic!("the first item opens a segment");
        };
        let ReadGraph::Second(graph) = file.graph else {
            panic!("fixture must be generation 2");
        };
        assert!(graph.item_refusal.is_some());
        assert_eq!(graph.rdf.lines().count(), 0);

        let residual = graph.whole_read_charge.deduct_from(limits).unwrap();
        let WholeFileRead::Unopened(refused) =
            read_with_file_outcome(bytes, residual, &keys, None).unwrap()
        else {
            panic!("the next read has no remaining items");
        };
        assert!(matches!(refused.finding(), FileFinding::ItemCount(_)));
    }
}
