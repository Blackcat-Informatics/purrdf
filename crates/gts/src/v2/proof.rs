// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Detached commitments to the effective identifiers of a GTS range.
//!
//! Proofs bind identifiers to a caller-supplied range root. They do not
//! authenticate the root or attest to any payload bytes.
//!
//! Verification checks the complete record shape before applying any semantic
//! tests. For untrusted input, check [`DETACHED_PROOF_BYTE_LIMIT`] before
//! buffering, or call [`admit_detached_proof`] before passing a slice to a
//! verifier. Admission refusal is separate from the wire finding.

pub mod file;

use std::io::{self, Write};
use std::ops::Range;

use purrdf_lex::cbor::head;

use super::fields::{Fields, write_option, write_uint};
use super::{DIGEST_LENGTH, WireError, range};

type Digest = [u8; DIGEST_LENGTH];

// A prefix has at most one subtree per height. A general interval has
// at most two per height, one on each side of its largest subtree.
const MAX_DIGESTS: u64 = 3 * u64::BITS as u64;

/// A conservative byte ceiling that admits every valid detached proof record.
///
/// This does not bound the separate file-extension proof format or the
/// identifiers supplied alongside a range proof.
pub const DETACHED_PROOF_BYTE_LIMIT: usize = head::head_len(4)
    + 3 * head::head_len(u64::MAX)
    + head::head_len(MAX_DIGESTS)
    + MAX_DIGESTS as usize * (head::head_len(DIGEST_LENGTH as u64) + DIGEST_LENGTH);

/// The detached proof input exceeds its transport ceiling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProofAdmissionError {
    /// Number of encoded bytes the caller supplied.
    pub length: usize,
}

impl std::fmt::Display for ProofAdmissionError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "detached GTS proof has {} bytes, exceeding the {DETACHED_PROOF_BYTE_LIMIT}-byte admission limit",
            self.length
        )
    }
}

impl std::error::Error for ProofAdmissionError {}

impl thin_rust_error::StructuredError for ProofAdmissionError {
    thin_rust_error::error_visit! {
        @record self { length } => "gts-v2-proof-admission" {
            "length" => ByteCount(self.length as u128),
            "limit" => ByteCount(DETACHED_PROOF_BYTE_LIMIT as u128),
        }
    }
}

/// Admit an untrusted detached proof buffer before judging its wire shape.
///
/// # Errors
/// Returns the supplied byte length if it exceeds [`DETACHED_PROOF_BYTE_LIMIT`].
/// No proof finding is produced by this admission check.
pub const fn admit_detached_proof(proof: &[u8]) -> Result<&[u8], ProofAdmissionError> {
    if proof.len() <= DETACHED_PROOF_BYTE_LIMIT {
        Ok(proof)
    } else {
        Err(ProofAdmissionError {
            length: proof.len(),
        })
    }
}

/// A published root and the leaf count it commits to, including the opener.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Commitment {
    /// Number of leaves covered by the root.
    pub count: u64,
    /// Root digest published by the source of the commitment.
    pub root: Digest,
}

/// The single finding that a detached proof produces.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Finding {
    /// All checks in the named procedure hold.
    Holds(Assertion),
    /// The first failed shape, order or count check.
    Malformed(Malformed),
    /// The first digest comparison that fails.
    Failed(Failure),
}

/// The proposition that held.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Assertion {
    /// The identifier occurs at the claimed leaf index.
    Inclusion,
    /// The initial range is a prefix of the later range.
    Consistency,
    /// The identifiers occur in order in the claimed interval.
    Range,
}

/// The kind of malformed proof finding, in the procedure's check order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Malformed {
    /// The deterministic record, digest list, or supplied identifier list has the wrong shape.
    Length,
    /// A claim differs from the supplied commitment or an independently known value.
    Count,
    /// An index, interval or pair of counts is out of order.
    Order,
}

/// The comparison that a well-shaped record did not satisfy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Failure {
    /// The inclusion path gives a different root.
    Inclusion,
    /// The old peaks give a different root from the first commitment.
    ConsistencyOldRoot,
    /// The extension gives a different root from the second commitment.
    ConsistencyNewRoot,
    /// The same extent has two different roots.
    ConsistencyDiverged,
    /// The interval together with its surrounding subtrees gives a different root.
    Range,
}

impl Finding {
    /// Write exactly one deterministic finding record with only the reason present.
    ///
    /// # Errors
    /// Returns the sink's original I/O failure.
    pub fn write(self, sink: &mut (impl Write + ?Sized)) -> io::Result<()> {
        let (kind, reason) = match self {
            Self::Holds(assertion) => (
                39,
                match assertion {
                    Assertion::Inclusion => 47,
                    Assertion::Consistency => 52,
                    Assertion::Range => 51,
                },
            ),
            Self::Malformed(malformed) => (
                37,
                match malformed {
                    Malformed::Length => 45,
                    Malformed::Count => 44,
                    Malformed::Order => 46,
                },
            ),
            Self::Failed(failure) => (
                38,
                match failure {
                    Failure::Inclusion => 47,
                    Failure::ConsistencyOldRoot => 48,
                    Failure::ConsistencyNewRoot => 49,
                    Failure::ConsistencyDiverged => 50,
                    Failure::Range => 51,
                },
            ),
        };
        head::write_head(sink, head::ARRAY, 7)?;
        write_uint(sink, kind)?;
        write_option(sink, Some(reason), write_uint)?;
        for _ in 0..5 {
            write_option(sink, None, write_uint)?;
        }
        Ok(())
    }
}

thin_rust_error::variant_from! { Finding { Malformed(Malformed) } }

#[derive(Clone, Copy)]
struct Path<'a> {
    fields: Fields<'a>,
    count: u64,
}

impl<'a> Path<'a> {
    fn read(fields: &mut Fields<'a>) -> Result<Self, WireError> {
        let count = fields.array()?;
        let path = Self {
            fields: *fields,
            count,
        };
        // Validate every digest before checking count or index relations.
        for _ in 0..count {
            fields.fixed_bytes::<DIGEST_LENGTH>()?;
        }
        Ok(path)
    }

    fn hashes(self) -> impl Iterator<Item = &'a Digest> {
        let mut fields = self.fields;
        (0..self.count).map(move |_| {
            fields
                .fixed_bytes()
                .expect("the complete path was already validated")
        })
    }
}

fn record<const N: usize>(proof: &[u8]) -> Result<([u64; N], Path<'_>), Malformed> {
    let mut fields = Fields::new(proof);
    let parsed = (|| {
        fields.record(N as u64 + 1)?;
        let mut numbers = [0; N];
        for number in &mut numbers {
            *number = fields.uint()?;
        }
        let path = Path::read(&mut fields)?;
        fields.finish()?;
        Ok::<_, WireError>((numbers, path))
    })();
    parsed.map_err(|_| Malformed::Length)
}

#[derive(Clone, Copy)]
struct Subtree {
    first: u64,
    height: u32,
}

impl Subtree {
    const fn end(self) -> u64 {
        self.first + (1 << self.height)
    }
}

fn subtrees(mut span: Range<u64>) -> impl Iterator<Item = Subtree> + Clone {
    core::iter::from_fn(move || {
        let remaining = span.end - span.start;
        if remaining == 0 {
            return None;
        }
        let height = span.start.trailing_zeros().min(remaining.ilog2());
        let tree = Subtree {
            first: span.start,
            height,
        };
        span.start = tree.end();
        Some(tree)
    })
}

fn containing_peak(count: u64, index: u64) -> (usize, Subtree) {
    subtrees(0..count)
        .enumerate()
        .find(|(_, peak)| index < peak.end())
        .expect("an admitted leaf lies in one of the range's peaks")
}

fn compare(matches: bool, success: Assertion, failure: Failure) -> Finding {
    if matches {
        Finding::Holds(success)
    } else {
        Finding::Failed(failure)
    }
}

/// Judge one deterministic inclusion record under a caller-supplied root.
#[must_use]
pub fn verify_inclusion(commitment: Commitment, identifier: &Digest, proof: &[u8]) -> Finding {
    let (fields, path) = match record(proof) {
        Ok(record) => record,
        Err(reason) => return reason.into(),
    };
    inclusion(commitment, identifier, fields, path)
}

fn inclusion(
    commitment: Commitment,
    identifier: &Digest,
    [count, index]: [u64; 2],
    path: Path<'_>,
) -> Finding {
    if count == 0 || index >= count {
        return Malformed::Order.into();
    }
    if count != commitment.count {
        return Malformed::Count.into();
    }
    let (place, peak) = containing_peak(count, index);
    let peak_count = count.count_ones();
    if path.count != u64::from(peak.height + peak_count - 1) {
        return Malformed::Length.into();
    }
    let relative = index - peak.first;
    let mut hashes = path.hashes();
    let mut current = range::leaf(identifier);
    for (level, sibling) in hashes.by_ref().take(peak.height as usize).enumerate() {
        current = if relative & (1 << level) == 0 {
            range::node(&current, sibling)
        } else {
            range::node(sibling, &current)
        };
    }
    let peaks = (0..peak_count as usize).map(|ordinal| {
        if ordinal == place {
            &current
        } else {
            hashes
                .next()
                .expect("the checked path supplies every other peak")
        }
    });
    compare(
        range::root(count, peaks) == commitment.root,
        Assertion::Inclusion,
        Failure::Inclusion,
    )
}

/// Judge one deterministic consistency record under the earlier and later roots.
#[must_use]
pub fn verify_consistency(old: Commitment, new: Commitment, proof: &[u8]) -> Finding {
    let ([first, end], path) = match record(proof) {
        Ok(record) => record,
        Err(reason) => return reason.into(),
    };
    if first == 0 || first > end {
        return Malformed::Order.into();
    }
    if first != old.count || end != new.count {
        return Malformed::Count.into();
    }
    let old_peaks = first.count_ones() as usize;
    if path.count != (old_peaks + subtrees(first..end).count()) as u64 {
        return Malformed::Length.into();
    }
    if range::root(first, path.hashes().take(old_peaks)) != old.root {
        return Finding::Failed(Failure::ConsistencyOldRoot);
    }
    if first == end {
        return compare(
            old.root == new.root,
            Assertion::Consistency,
            Failure::ConsistencyDiverged,
        );
    }
    let mut peaks = [[0; DIGEST_LENGTH]; 64];
    let mut hashes = path.hashes();
    for (tree, hash) in subtrees(0..first).zip(hashes.by_ref()) {
        peaks[tree.height as usize] = *hash;
    }
    for (tree, hash) in subtrees(first..end).zip(hashes) {
        range::carry(&mut peaks, tree.first, tree.height, *hash);
    }
    compare(
        range::peaks_root(&peaks, end) == new.root,
        Assertion::Consistency,
        Failure::ConsistencyNewRoot,
    )
}

/// Judge one deterministic range proof under a caller-supplied root.
#[must_use]
pub fn verify_range(commitment: Commitment, identifiers: &[Digest], proof: &[u8]) -> Finding {
    let ([first, end, count], path) = match record(proof) {
        Ok(record) => record,
        Err(reason) => return reason.into(),
    };
    if count == 0 || first >= end || end > count {
        return Malformed::Order.into();
    }
    if count != commitment.count {
        return Malformed::Count.into();
    }
    if identifiers.len() as u64 != end - first
        || path.count != (subtrees(0..first).count() + subtrees(end..count).count()) as u64
    {
        return Malformed::Length.into();
    }
    let mut hashes = path.hashes();
    let mut peaks = [[0; DIGEST_LENGTH]; 64];
    for (tree, hash) in subtrees(0..first).zip(hashes.by_ref()) {
        range::carry(&mut peaks, tree.first, tree.height, *hash);
    }
    for (index, identifier) in (first..end).zip(identifiers) {
        range::carry(&mut peaks, index, 0, range::leaf(identifier));
    }
    for (tree, hash) in subtrees(end..count).zip(hashes) {
        range::carry(&mut peaks, tree.first, tree.height, *hash);
    }
    compare(
        range::peaks_root(&peaks, count) == commitment.root,
        Assertion::Range,
        Failure::Range,
    )
}

/// A detached proof could not be written.
#[derive(Debug)]
#[non_exhaustive]
pub enum WriteError {
    /// The caller supplied an empty range or a coordinate outside the range.
    Order,
    /// The sink could not accept the deterministic record.
    Write(io::Error),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Order => out.write_str("GTS proof coordinates are outside their leaf range"),
            Self::Write(error) => error.fmt(out),
        }
    }
}

purrdf_lex::error_source!(WriteError { Write });

impl thin_rust_error::StructuredError for WriteError {
    thin_rust_error::error_visit! {
        Order => "gts-v2-proof-order" {},
        Write(error) => "gts-v2-proof-write" { "cause" => Cause(error) }
    }
}

/// Write an inclusion proof over a segment's opener and ordinary identifiers.
///
/// # Errors
/// Returns order before writing if the index lies outside the identifier slice,
/// or the original sink failure if the record cannot be written.
pub fn write_inclusion(
    identifiers: &[Digest],
    index: u64,
    sink: &mut (impl Write + ?Sized),
) -> Result<(), WriteError> {
    let count = identifiers.len() as u64;
    if index >= count {
        return Err(WriteError::Order);
    }
    let (ordinal, peak) = containing_peak(count, index);
    let siblings = (0..peak.height).map(|height| Subtree {
        first: ((index >> height) ^ 1) << height,
        height,
    });
    let other_peaks = subtrees(0..count)
        .enumerate()
        .filter_map(|(i, tree)| (i != ordinal).then_some(tree));
    write_record(
        sink,
        &[count, index],
        identifiers,
        siblings.chain(other_peaks),
    )
    .map_err(WriteError::Write)
}

/// Write a consistency proof between the specified initial prefix and all supplied leaves.
///
/// # Errors
/// Returns order before writing if the old count is zero or exceeds the new,
/// or the original sink failure if the record cannot be written.
pub fn write_consistency(
    identifiers: &[Digest],
    old_count: u64,
    sink: &mut (impl Write + ?Sized),
) -> Result<(), WriteError> {
    let count = identifiers.len() as u64;
    if old_count == 0 || old_count > count {
        return Err(WriteError::Order);
    }
    let outside = subtrees(0..old_count).chain(subtrees(old_count..count));
    write_record(sink, &[old_count, count], identifiers, outside).map_err(WriteError::Write)
}

/// Write a range proof for the nonempty interval in the supplied identifiers.
///
/// # Errors
/// Returns order before writing if the interval is empty, reversed or outside
/// the range, or the original sink failure if the record cannot be written.
pub fn write_range(
    identifiers: &[Digest],
    interval: Range<u64>,
    sink: &mut (impl Write + ?Sized),
) -> Result<(), WriteError> {
    let count = identifiers.len() as u64;
    if interval.is_empty() || interval.end > count {
        return Err(WriteError::Order);
    }
    let outside = subtrees(0..interval.start).chain(subtrees(interval.end..count));
    write_record(
        sink,
        &[interval.start, interval.end, count],
        identifiers,
        outside,
    )
    .map_err(WriteError::Write)
}

fn write_record(
    sink: &mut (impl Write + ?Sized),
    fields: &[u64],
    identifiers: &[Digest],
    subtrees: impl Iterator<Item = Subtree> + Clone,
) -> io::Result<()> {
    head::write_head(sink, head::ARRAY, fields.len() as u64 + 1)?;
    for &field in fields {
        write_uint(sink, field)?;
    }
    head::write_head(sink, head::ARRAY, subtrees.clone().count() as u64)?;
    let mut peaks = [[0; DIGEST_LENGTH]; 64];
    for tree in subtrees {
        // Coordinates were derived within the length of the borrowed slice.
        let leaves = &identifiers[tree.first as usize..tree.end() as usize];
        for (index, identifier) in leaves.iter().enumerate() {
            range::carry(&mut peaks, index as u64, 0, range::leaf(identifier));
        }
        head::write_bytes(sink, &peaks[tree.height as usize])?;
    }
    Ok(())
}
