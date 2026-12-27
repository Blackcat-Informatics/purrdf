// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-file extension proofs from native generation 2 reads.

#![allow(
    clippy::result_large_err,
    reason = "File proof failures preserve the native whole-reader error without allocating on an error path."
)]

use std::collections::TryReserveError;
use std::fmt;
use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::super::fields::{Fields, write_option, write_uint};
use super::super::read::{ReadError, ReadGraph, ReadLimits, read_proof_file};
use super::super::sealing::SealingInputs;
use super::super::signature::SignatureInputs;
use super::super::{FileFinding, WholeFileRead, WireError};

use super::super::range::{Range, RangeFull, WatchedLeaf};
use super::{Assertion, Commitment, Digest, Failure, Finding, Malformed, Path, inclusion};

#[derive(Debug)]
pub(in crate::v2) struct CoveringCommit {
    pub(in crate::v2) commitment: Commitment,
    pub(in crate::v2) path: Option<Vec<Digest>>,
}

#[derive(Debug, Default)]
pub(in crate::v2) struct SegmentObservation {
    pub(in crate::v2) head: Option<Digest>,
    pub(in crate::v2) count: u64,
    pub(in crate::v2) earlier_bad: bool,
    pub(in crate::v2) prefix_head: Option<Digest>,
    pub(in crate::v2) covering: Option<CoveringCommit>,
    watched_index: Option<u64>,
    watch: Option<WatchedLeaf>,
}

impl SegmentObservation {
    pub(in crate::v2) fn open(
        &mut self,
        head: Digest,
        author: bool,
    ) -> Result<(), TryReserveError> {
        self.head = Some(head);
        if let Some(index) = self.watched_index {
            if index == 0 {
                self.prefix_head = Some(head);
            }
            if author {
                self.watch = Some(WatchedLeaf::new(index)?);
            }
        }
        Ok(())
    }

    pub(in crate::v2) fn observe_bad_ordinary(&mut self) {
        self.earlier_bad |= self.watched_index.is_none_or(|index| self.count < index);
    }

    pub(in crate::v2) fn cover(&mut self, range: &Range, root: Digest) {
        let count = range.count().get();
        if self.covering.is_none() && self.watched_index.is_some_and(|index| index < count) {
            self.covering = Some(CoveringCommit {
                commitment: Commitment { count, root },
                path: self.watch.take().and_then(|watch| watch.finish(range)),
            });
        }
    }

    pub(in crate::v2) fn append(
        &mut self,
        range: &mut Range,
        identifier: Digest,
    ) -> Result<(), RangeFull> {
        if self.watched_index == Some(range.count().get()) {
            self.prefix_head = Some(identifier);
        }
        if let Some(watch) = &mut self.watch {
            watch.append(range, &identifier)?;
        } else {
            range.append(&identifier)?;
        }
        self.count = range.count().get() - 1;
        self.head = Some(identifier);
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(in crate::v2) struct Observations {
    pub(in crate::v2) segments: Vec<SegmentObservation>,
    pub(in crate::v2) seen: u64,
    pub(in crate::v2) recovery_unchecked: bool,
    target: bool,
    author: bool,
}

impl Observations {
    pub(in crate::v2) fn target(
        source: &[SegmentObservation],
        author: bool,
    ) -> Result<Self, TryReserveError> {
        let mut segments = Vec::new();
        segments.try_reserve_exact(source.len())?;
        segments.extend(source.iter().map(|old| SegmentObservation {
            watched_index: Some(old.count),
            ..SegmentObservation::default()
        }));
        Ok(Self {
            segments,
            seen: 0,
            recovery_unchecked: false,
            target: true,
            author,
        })
    }

    pub(in crate::v2) fn open(
        &mut self,
        ordinal: u64,
        head: Option<Digest>,
    ) -> Result<(), TryReserveError> {
        self.end_segment();
        self.seen = ordinal + 1;
        if !self.target {
            super::super::fields::push(&mut self.segments, SegmentObservation::default())?;
        }
        let author = self.author;
        if let Some((segment, head)) = self.segment(ordinal).zip(head) {
            segment.open(head, author)?;
        }
        Ok(())
    }

    fn end_segment(&mut self) {
        if let Some(ordinal) = self.seen.checked_sub(1)
            && let Some(segment) = self.segment(ordinal)
        {
            // Only keep a second allocation for an actually selected commit.
            segment.watch = None;
        }
    }

    pub(in crate::v2) fn segment(&mut self, ordinal: u64) -> Option<&mut SegmentObservation> {
        usize::try_from(ordinal)
            .ok()
            .and_then(|index| self.segments.get_mut(index))
    }
}

/// Limits and caller inputs for a generation 2 proof read.
#[derive(Clone, Copy, Debug)]
pub struct ReadInputs<'a> {
    /// Finite whole-read limits.
    pub limits: ReadLimits,
    /// Held keys and trust for the native read.
    pub signatures: &'a SignatureInputs<'a>,
    /// Validated sealing inputs, when supplied.
    pub sealing: Option<&'a SealingInputs>,
}

/// Failure to obtain file evidence or write its proof, separate from wire findings.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The native reader could not produce a whole-file result.
    Read(ReadError),
    /// Storage for the requested observation could not be reserved.
    Allocation(TryReserveError),
    /// The source did not provide all segment counts and heads.
    SourceUnavailable,
    /// The target did not provide a complete whole-file result.
    TargetUnavailable,
    /// Source evidence cannot be retained across a broken or detached ordinary frame.
    SourceNotClean,
    /// The destination could not accept the encoded proof.
    Write(io::Error),
}

thin_rust_error::variant_from! { Error { Read(ReadError), Allocation(TryReserveError), Write(io::Error) } }
purrdf_lex::error_source!(Error {
    Read,
    Allocation,
    Write
});

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => error.fmt(out),
            Self::Allocation(error) => error.fmt(out),
            Self::SourceUnavailable => {
                out.write_str("the GTS source did not provide every segment count and head")
            }
            Self::TargetUnavailable => {
                out.write_str("the GTS target could not be read to its file extent")
            }
            Self::SourceNotClean => {
                out.write_str("the GTS source contains a broken or detached ordinary frame")
            }
            Self::Write(error) => error.fmt(out),
        }
    }
}

impl thin_rust_error::StructuredError for Error {
    thin_rust_error::error_visit! {
        Read(error) => "gts-v2-file-proof-read" { "cause" => Cause(error) },
        Allocation(error) => "gts-v2-file-proof-allocation" { "cause" => Cause(error) },
        SourceUnavailable => "gts-v2-file-proof-source-unavailable" {},
        TargetUnavailable => "gts-v2-file-proof-target-unavailable" {},
        SourceNotClean => "gts-v2-file-proof-source-not-clean" {},
        Write(error) => "gts-v2-file-proof-write" { "cause" => Cause(error) }
    }
}

/// Counts and heads retained only from a source with clean ordinary links.
#[derive(Debug)]
pub struct SourceReceipt {
    source: Observations,
}

/// Retain the count and head of each segment of an original generation 2 file.
///
/// A read that refused an item or recovery charge cannot prove the segment
/// count. These refusals do not establish that an unobserved segment is absent.
///
/// # Errors
/// Returns a native read or capacity failure, or refuses when a source
/// head is unavailable or an ordinary link was broken or detached.
pub fn retain_source(bytes: &[u8], inputs: ReadInputs<'_>) -> Result<SourceReceipt, Error> {
    let source = read_source(bytes, inputs)?;
    if source.segments.iter().any(|s| s.earlier_bad) {
        return Err(Error::SourceNotClean);
    }
    Ok(SourceReceipt { source })
}

fn read_source(bytes: &[u8], inputs: ReadInputs<'_>) -> Result<Observations, Error> {
    let mut observer = Observations::default();
    if !observe_file(bytes, inputs, &mut observer)?
        || observer
            .segments
            .iter()
            .any(|segment| segment.head.is_none())
    {
        return Err(Error::SourceUnavailable);
    }
    Ok(observer)
}

fn observe_file(
    bytes: &[u8],
    inputs: ReadInputs<'_>,
    observer: &mut Observations,
) -> Result<bool, ReadError> {
    let result = read_proof_file(
        bytes,
        inputs.limits,
        inputs.signatures,
        inputs.sealing,
        observer,
    )?;
    observer.end_segment();
    if observer.recovery_unchecked {
        return Ok(false);
    }
    match result {
        WholeFileRead::Opened(opened) => Ok(
            matches!(opened.graph, ReadGraph::Second(graph) if graph.item_refusal.is_none() && graph.recovery_refusal.is_none()),
        ),
        WholeFileRead::Unopened(unopened) => {
            Ok(matches!(unopened.finding(), FileFinding::EmptyInput))
        }
    }
}

#[derive(Clone, Copy)]
struct Inclusion<'a> {
    count: u64,
    index: u64,
    path: Path<'a>,
}

#[derive(Clone, Copy)]
struct Entry<'a> {
    ordinal: u64,
    count: u64,
    head: &'a Digest,
    proof: Option<Inclusion<'a>>,
}

impl<'a> Entry<'a> {
    fn read(fields: &mut Fields<'a>) -> Result<Self, WireError> {
        fields.record(4)?;
        Ok(Self {
            ordinal: fields.uint()?,
            count: fields.uint()?,
            head: fields.fixed_bytes()?,
            proof: fields.option(|fields| {
                fields.record(3)?;
                Ok(Inclusion {
                    count: fields.uint()?,
                    index: fields.uint()?,
                    path: Path::read(fields)?,
                })
            })?,
        })
    }
}

#[derive(Clone, Copy)]
struct Record<'a> {
    fields: Fields<'a>,
    count: u64,
}

impl<'a> Record<'a> {
    fn read(proof: &'a [u8]) -> Result<Self, WireError> {
        let mut fields = Fields::new(proof);
        let count = fields.array()?;
        let record = Self { fields, count };
        for _ in 0..count {
            Entry::read(&mut fields)?;
        }
        fields.finish()?;
        Ok(record)
    }

    fn entries(self) -> impl Iterator<Item = Entry<'a>> {
        let mut fields = self.fields;
        (0..self.count).map(move |_| {
            Entry::read(&mut fields).expect("the entire file proof was already decoded")
        })
    }
}

/// Verify a whole-file extension proof, reading the original and later files.
///
/// # Errors
/// Returns a host failure if either file cannot furnish the native read
/// evidence. A broken or detached original link is instead a proof finding.
pub fn verify(
    original: &[u8],
    later: &[u8],
    inputs: ReadInputs<'_>,
    proof: &[u8],
) -> Result<Finding, Error> {
    let Ok(record) = Record::read(proof) else {
        return Ok(Malformed::Length.into());
    };
    let source = read_source(original, inputs)?;
    verify_record(&source, later, inputs, record)
}

/// Verify using counts and heads from an earlier clean source read.
///
/// # Errors
/// Returns the native read or storage failure when target evidence is unavailable.
pub fn verify_retained(
    original: &SourceReceipt,
    later: &[u8],
    inputs: ReadInputs<'_>,
    proof: &[u8],
) -> Result<Finding, Error> {
    let Ok(record) = Record::read(proof) else {
        return Ok(Malformed::Length.into());
    };
    verify_record(&original.source, later, inputs, record)
}

fn verify_record(
    original: &Observations,
    later: &[u8],
    inputs: ReadInputs<'_>,
    record: Record<'_>,
) -> Result<Finding, Error> {
    let old = &original.segments;
    if record.count != old.len() as u64 {
        return Ok(Malformed::Length.into());
    }
    if record
        .entries()
        .enumerate()
        .any(|(i, entry)| entry.ordinal != i as u64)
    {
        return Ok(Malformed::Order.into());
    }
    if record.entries().zip(old).any(|(entry, source)| {
        entry.count != source.count || Some(entry.head) != source.head.as_ref()
    }) {
        return Ok(Malformed::Count.into());
    }
    let mut target = Observations::target(old, false)?;
    if !observe_file(later, inputs, &mut target)? {
        return Err(Error::TargetUnavailable);
    }

    let mut final_proof = None;
    for (entry, target) in record.entries().zip(&target.segments) {
        match (entry.proof, &target.covering) {
            (Some(proof), Some(commit))
                if proof.count == commit.commitment.count && proof.index == entry.count =>
            {
                final_proof = Some((proof, commit.commitment));
            }
            (None, None) => final_proof = None,
            _ => return Ok(Malformed::Count.into()),
        }
    }
    if old.iter().any(|segment| segment.earlier_bad) {
        return Ok(Finding::Failed(Failure::ConsistencyOldRoot));
    }
    let diverged = Finding::Failed(Failure::ConsistencyDiverged);
    if target.seen < record.count
        || old.iter().zip(&target.segments).any(|(source, target)| {
            target.head.is_none() || target.earlier_bad || target.count < source.count
        })
    {
        return Ok(diverged);
    }
    let Some((last, earlier)) = old.split_last() else {
        return Ok(Finding::Holds(Assertion::Consistency));
    };
    let (target_last, target_earlier) = target
        .segments
        .split_last()
        .expect("an observation slot exists for every source segment");
    if earlier
        .iter()
        .zip(target_earlier)
        .any(|(a, b)| a.count != b.count || a.head != b.head)
    {
        return Ok(diverged);
    }
    if let Some((proof, commitment)) = final_proof {
        let original_head = last.head.as_ref().ok_or(Error::SourceUnavailable)?;
        return Ok(
            match inclusion(
                commitment,
                original_head,
                [proof.count, proof.index],
                proof.path,
            ) {
                Finding::Failed(_) => diverged,
                Finding::Holds(_) => Finding::Holds(Assertion::Consistency),
                malformed => malformed,
            },
        );
    }
    Ok(if last.head == target_last.prefix_head {
        Finding::Holds(Assertion::Consistency)
    } else {
        diverged
    })
}

/// Write the deterministic extension proof for a retained source and later file.
/// A generated record is not a verdict that the later file extends the source.
///
/// # Errors
/// Returns a native read or allocation failure, a target evidence refusal, or the sink's failure.
pub fn write(
    original: &SourceReceipt,
    later: &[u8],
    inputs: ReadInputs<'_>,
    sink: &mut (impl Write + ?Sized),
) -> Result<(), Error> {
    let old = &original.source.segments;
    let mut target = Observations::target(old, true)?;
    if !observe_file(later, inputs, &mut target)? {
        return Err(Error::TargetUnavailable);
    }
    // Validate the captured evidence before writing anything.
    if target
        .segments
        .iter()
        .any(|target| target.covering.as_ref().is_some_and(|c| c.path.is_none()))
    {
        return Err(Error::TargetUnavailable);
    }
    head::write_head(sink, head::ARRAY, old.len() as u64)?;
    for (ordinal, (source, target)) in old.iter().zip(&target.segments).enumerate() {
        let original_head = source.head.as_ref().ok_or(Error::SourceUnavailable)?;
        head::write_head(sink, head::ARRAY, 4)?;
        write_uint(sink, ordinal as u64)?;
        write_uint(sink, source.count)?;
        head::write_bytes(sink, original_head)?;
        write_option(sink, target.covering.as_ref(), |sink, commit| {
            let path = commit
                .path
                .as_deref()
                .expect("the covering path was checked");
            head::write_head(sink, head::ARRAY, 3)?;
            write_uint(sink, commit.commitment.count)?;
            write_uint(sink, source.count)?;
            head::write_head(sink, head::ARRAY, path.len() as u64)?;
            for digest in path {
                head::write_bytes(sink, digest)?;
            }
            Ok::<(), io::Error>(())
        })?;
    }
    Ok(())
}
