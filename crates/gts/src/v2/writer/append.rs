// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Checked append separates the structural decision from the whole read.

use std::collections::TryReserveError;
use std::io::{self, Cursor, Write};
use std::num::NonZeroUsize;

use purrdf_hash::blake3::Hasher;
use purrdf_lex::cbor::{DecodeErrorKind, Limits, StructuralError, StructuralRange, head};

use crate::v2::rdf::UNIT_CONTEXT;
use crate::v2::read::{check_append_registry, read_for_append};
use crate::v2::sealing::SealingInputs;
use crate::v2::{
    FileFinding, FramingDamage, Generation, Item, ItemKind, Lineage, RESYNC_MAX_BYTES, ReadError,
    ReadFailure, ReadGraph, ReadLimits, SignatureInputs, SourceReadFailure, WholeFileRead,
};

use super::resync::{AppendReceipt, FramingObservations, OpeningAppend, TailMarks};
use super::{Digest, SegmentWriteError, SegmentWriter};

impl<W: Write> SegmentWriter<W> {
    /// Append an unprofiled resync opener without reading the existing file.
    ///
    /// Supply the last known file length. The callback appends each
    /// slice as one write and reports the position after that write.
    /// If another writer displaced the opener, try to append a fresh opener at
    /// the reported position. The `corrections` budget excludes the first write.
    /// No filler, past digest, lineage or marks
    /// are inferred from the length.
    ///
    /// # Errors
    /// If the write fails or its reported position is invalid, the file may
    /// already contain part or all of an opener. After a confirmed displacement,
    /// the I/O error carries a [`super::DisplacedAppend`] with the last known end.
    /// A spent correction budget returns `WouldBlock`.
    pub fn append_resync(
        mut sink: W,
        length: u64,
        corrections: NonZeroUsize,
        mut append_once: impl FnMut(&mut W, &[u8]) -> io::Result<u64>,
    ) -> io::Result<Self> {
        let (opener, end) =
            length_only(length).append(corrections, |bytes| append_once(&mut sink, bytes))?;
        Ok(Self::after_opener(sink, opener, end))
    }

    /// Append an unprofiled resync opener and its initial frames in one write.
    ///
    /// This mode does not read the file. Supply the last known file length
    /// and scratch space for the entire staged write. On displacement the
    /// next attempt re-encodes the frames against the new opener, so the
    /// frame callback must be replayable. The append callback reports the
    /// position after its own write, not a later end-of-file observation.
    /// The `corrections` budget excludes the first write.
    ///
    /// # Errors
    /// A frame or scratch error does not publish that attempt. A correction
    /// can fail after bytes were written. In that case the I/O error
    /// carries a [`super::DisplacedAppend`] with the last known end. A spent
    /// correction budget returns `WouldBlock`.
    pub fn append_resync_with(
        sink: W,
        length: u64,
        corrections: NonZeroUsize,
        scratch: &mut [u8],
        initial: impl FnMut(&mut SegmentWriter<Cursor<&mut [u8]>>) -> Result<(), SegmentWriteError>,
        append_once: impl FnMut(&mut W, &[u8]) -> io::Result<u64>,
    ) -> Result<Self, SegmentWriteError> {
        append_with_initial(
            length_only(length),
            sink,
            corrections,
            scratch,
            initial,
            append_once,
        )
    }
}

fn length_only(length: u64) -> OpeningAppend<'static> {
    OpeningAppend {
        read_end: length,
        filler: 0,
        profile: None,
        lineage: None,
        past: None,
        marks: TailMarks::None,
        observed: FramingObservations::default(),
    }
}

fn append_with_initial<W: Write>(
    opening: OpeningAppend<'_>,
    mut sink: W,
    corrections: NonZeroUsize,
    scratch: &mut [u8],
    mut initial: impl FnMut(&mut SegmentWriter<Cursor<&mut [u8]>>) -> Result<(), SegmentWriteError>,
    mut append_once: impl FnMut(&mut W, &[u8]) -> io::Result<u64>,
) -> Result<SegmentWriter<W>, SegmentWriteError> {
    let ((staged, length), end) = opening.place(corrections, |filler, opener| {
        let short = || io::Error::from(io::ErrorKind::WriteZero);
        scratch.get_mut(..filler).ok_or_else(short)?.fill(0);
        let mut cursor = Cursor::new(&mut *scratch);
        cursor.set_position(filler as u64);
        cursor.write_all(opener.bytes())?;
        let at = cursor.position();
        let mut writer = SegmentWriter::after_opener(cursor, opener.identifier, at);
        initial(&mut writer)?;
        if writer.head().is_none() {
            return Err(SegmentWriteError::IncompleteFrame);
        }
        let (cursor, value) = writer.replace_sink(io::sink());
        let length = usize::try_from(cursor.position()).map_err(io::Error::other)?;
        let bytes = cursor.into_inner().get(..length).ok_or_else(short)?;
        Ok(AppendReceipt {
            end: append_once(&mut sink, bytes)?,
            length,
            value: (value, length),
        })
    })?;
    let (_, mut writer) = staged.replace_sink(sink);
    // The staged frames were positioned within the scratch buffer, which the
    // sink received ending at `end`. `place` has checked that the write
    // started at or after the file's end.
    let start = end
        .checked_sub(length as u64)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
    writer.positions.rebase(start)?;
    Ok(writer)
}

/// The result of the no-recovery structural walk, independent of the write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum AppendOutcome {
    /// The source is empty or structurally ends at an item boundary.
    Appended = 1,
    /// A generation 2 source does not end at an item boundary.
    AppendedResync = 2,
    /// The source does not establish generation 2.
    RefusedGeneration = 3,
    /// The physical read failed before the outcome could be decided.
    RefusedRead = 4,
}

#[cfg(test)]
impl AppendOutcome {
    /// P1 §2.1a tests the non-recovering walk independently of the
    /// registry and lineage checks needed to publish a segment.
    pub(in crate::v2) fn inspect(bytes: &[u8], read_failed: bool) -> Result<Self, StructuralError> {
        check(bytes, read_failed, None, bytes.len())
    }
}

/// A checked append either opens a segment or returns its sink untouched.
#[derive(Debug)]
#[non_exhaustive]
#[expect(
    clippy::large_enum_variant,
    reason = "return the writer without allocation after append"
)]
pub enum CheckedAppend<W> {
    /// A new opener and any staged frames landed at their intended positions.
    Opened {
        /// The no-recovery check outcome.
        outcome: AppendOutcome,
        /// The writer holds the chain state after the successful append.
        writer: SegmentWriter<W>,
    },
    /// The source check refused before any write.
    Refused {
        /// The reason no append was made.
        outcome: AppendOutcome,
        /// The unchanged caller-owned sink.
        sink: W,
    },
}

/// A native failure constructing or publishing a checked append.
#[derive(Debug)]
#[non_exhaustive]
pub enum CheckedAppendError {
    /// The no-recovery walk could not be performed.
    Structural(StructuralError),
    /// The whole read failed outside its typed file outcomes.
    Read(ReadError),
    /// The source failure does not immediately follow the supplied bytes.
    SourceExtent,
    /// The next lineage ordinal is outside the wire range.
    Ordinal,
    /// There was insufficient storage to complete the terminal item.
    Storage(TryReserveError),
    /// Staging, an append, or its returned position failed.
    Write(io::Error),
    /// An initial frame could not be authored.
    InitialFrames(SegmentWriteError),
    /// A dedicated segment does not begin with the exact minimal header.
    DedicatedOpener,
    /// A dedicated segment does not end at an item boundary: an item after
    /// its header is incomplete or malformed.
    DedicatedIncomplete,
    /// A dedicated input holds more than one segment: an item after its
    /// header is another header or a resync opener.
    DedicatedSegments,
}

impl std::fmt::Display for CheckedAppendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Structural(cause) => cause.fmt(f),
            Self::Read(cause) => cause.fmt(f),
            Self::SourceExtent => {
                f.write_str("failed read extent does not follow the append prefix")
            }
            Self::Ordinal => f.write_str("next GTS lineage ordinal is not representable"),
            Self::Storage(cause) => cause.fmt(f),
            Self::Write(cause) => cause.fmt(f),
            Self::InitialFrames(cause) => cause.fmt(f),
            Self::DedicatedOpener => {
                f.write_str("a dedicated GTS segment must begin with the minimal header")
            }
            Self::DedicatedIncomplete => {
                f.write_str("a dedicated GTS segment must end at an item boundary")
            }
            Self::DedicatedSegments => {
                f.write_str("a dedicated GTS input must hold exactly one segment")
            }
        }
    }
}

purrdf_lex::error_source!(CheckedAppendError {
    Structural,
    Read,
    Storage,
    Write,
    InitialFrames
});

impl thin_rust_error::StructuredError for CheckedAppendError {
    thin_rust_error::error_visit! {
        Structural(cause) => "gts-v2-append-structural" { "cause" => Cause(cause) },
        Read(cause) => "gts-v2-append-read" { "cause" => Cause(cause) },
        SourceExtent => "gts-v2-append-invalid-source-extent" {},
        Ordinal => "gts-v2-append-ordinal-overflow" {},
        Storage(cause) => "gts-v2-append-storage" { "cause" => Cause(cause) },
        Write(cause) => "gts-v2-append-write" { "cause" => Cause(cause) },
        InitialFrames(cause) => "gts-v2-append-initial-frames" { "cause" => Cause(cause) },
        DedicatedOpener => "gts-v2-append-dedicated-opener" {},
        DedicatedIncomplete => "gts-v2-append-dedicated-incomplete" {},
        DedicatedSegments => "gts-v2-append-dedicated-segments" {},
    }
}

/// The result of a checked append of a complete dedicated segment.
#[derive(Debug)]
#[non_exhaustive]
pub enum DedicatedAppend<W> {
    /// The segment landed exactly at the observed end of the file.
    Appended {
        /// The no-recovery check outcome: `Appended`, or `AppendedResync`
        /// when earlier damage stops that walk and the whole read recovers
        /// past it to a clean end.
        outcome: AppendOutcome,
        /// The position after the segment.
        end: u64,
        /// The caller-owned sink after the write.
        sink: W,
    },
    /// Nothing was written. `AppendedResync` asks for a separate recovery
    /// append before the dedicated segment.
    Refused {
        /// The reason no append was made.
        outcome: AppendOutcome,
        /// The unchanged caller-owned sink.
        sink: W,
    },
}

/// Check an observed prefix and append a complete dedicated segment verbatim.
///
/// A dedicated segment starts a fresh run with the exact minimal header and no
/// lineage, so a signed opener is never rewritten. The dedicated segments are
/// a closing publication, an independently distributed assertion segment, a
/// certification carrier and a working segment after its release. The prefix passes the same
/// structural check and whole read as [`append_checked`]. A prefix whose whole
/// read does not end cleanly, because its tail needs filler, ends torn or
/// stays undelimitable, is refused with `AppendedResync`; append the recovery
/// with [`append_checked`] first. Earlier damage that the whole read recovers
/// past, to an end at an item boundary, does not refuse the segment. The
/// callback appends the segment as one write and returns the position after
/// it. A whole read that stops at its item limit before the end of the prefix
/// is refused with `RefusedRead`, because the tail it did not reach is
/// unverified.
///
/// The check observes `bytes` and the write lands wherever the callback
/// appends. The caller serializes the observation and the write against other
/// appenders, or appends conditionally on the observed length. After a
/// displacement the segment is already in the file at the reported end, and
/// repeating the call writes it again: reconcile the actual tail first.
///
/// # Errors
/// [`CheckedAppendError::DedicatedOpener`] when `segment` does not begin with
/// the minimal header followed by at least one item, and
/// [`CheckedAppendError::DedicatedIncomplete`] when an item after that header
/// is incomplete or malformed, and [`CheckedAppendError::DedicatedSegments`]
/// when one is another header or a resync opener; none writes. An item deeper
/// than the format admits returns [`CheckedAppendError::Structural`] before any
/// byte is written. A read or allocation error leaves the sink untouched. A write that does not end at the observed end
/// plus the segment length returns a write error carrying a
/// [`super::DisplacedAppend`] with the reported end.
#[expect(
    clippy::result_large_err,
    reason = "preserve the native whole-read failure"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "keep the checked inputs and the dedicated segment explicit"
)]
pub fn append_dedicated_checked<W: Write>(
    mut sink: W,
    mut bytes: Vec<u8>,
    source_failure: Option<SourceReadFailure>,
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
    segment: &[u8],
    append_once: impl FnOnce(&mut W, &[u8]) -> io::Result<u64>,
) -> Result<DedicatedAppend<W>, CheckedAppendError> {
    let header = &crate::v2::snapshot::transport::HEADER;
    if segment.len() <= header.len() || !segment.starts_with(header) {
        return Err(CheckedAppendError::DedicatedOpener);
    }
    if check(segment, false, None, crate::v2::NESTING_LIMIT)
        .map_err(CheckedAppendError::Structural)?
        != AppendOutcome::Appended
    {
        return Err(CheckedAppendError::DedicatedIncomplete);
    }
    if opens_another_segment(segment) {
        return Err(CheckedAppendError::DedicatedSegments);
    }
    let read_end = bytes.len() as u64;
    if source_failure.is_some_and(|failure| {
        failure.offset != read_end || failure.offset.checked_add(failure.length).is_none()
    }) {
        return Err(CheckedAppendError::SourceExtent);
    }
    let outcome = check(&bytes, source_failure.is_some(), None, bytes.len())
        .map_err(CheckedAppendError::Structural)?;
    // A failed source read leaves the prefix unverified, whatever the
    // structural walk of the bytes that arrived concludes: nothing is written.
    let admitted = matches!(
        outcome,
        AppendOutcome::Appended | AppendOutcome::AppendedResync
    );
    if source_failure.is_some() || !admitted {
        let outcome = if admitted {
            AppendOutcome::RefusedRead
        } else {
            outcome
        };
        return Ok(DedicatedAppend::Refused { outcome, sink });
    }
    if !bytes.is_empty() {
        bytes
            .try_reserve_exact(RESYNC_MAX_BYTES)
            .map_err(CheckedAppendError::Storage)?;
        bytes.resize(bytes.len() + RESYNC_MAX_BYTES, 0);
    }
    let tail = read_tail(&bytes, read_end as usize, None, limits, signatures, sealing)?;
    drop(bytes);
    // A read stopped by its item limit never reached the physical end, so a
    // torn item there is unobserved, whatever the structural walk found.
    if tail.item_limited {
        return Ok(DedicatedAppend::Refused {
            outcome: AppendOutcome::RefusedRead,
            sink,
        });
    }
    // A walk stopped by earlier damage defers to the whole read, which must
    // recover past it and end at an item boundary.
    let recovered = outcome == AppendOutcome::Appended || tail.clean_end;
    if tail.filler != 0 || tail.torn_start.is_some() || !recovered {
        return Ok(DedicatedAppend::Refused {
            outcome: AppendOutcome::AppendedResync,
            sink,
        });
    }
    let end = append_once(&mut sink, segment).map_err(CheckedAppendError::Write)?;
    if read_end.checked_add(segment.len() as u64) != Some(end) {
        return Err(CheckedAppendError::Write(io::Error::other(
            super::DisplacedAppend {
                confirmed_end: end,
                cause: io::Error::from(io::ErrorKind::InvalidData),
            },
        )));
    }
    Ok(DedicatedAppend::Appended { outcome, end, sink })
}

/// Check an observed prefix and append a new, unprofiled resync segment.
///
/// `bytes` is the contiguous prefix of the same file the sink appends to.
/// Supply the failed request if obtaining that prefix failed. The callback
/// appends each provided slice as one write and returns the position after
/// that write. A concurrent appender can displace the opener, in which case
/// the callback receives a new opener with the corrected position, up to the
/// caller's correction budget, which excludes the first write.
/// The opener groups observed framing defects from the original read and
/// records any filler and the tear it completed as separate marks.
/// A torn first item consistent with a generation 2 opener can end before
/// its registry field. In that case the writer appends a registry 3 resync
/// opener without filler or lineage.
/// A caller that must keep subsequent frames in this scope needs exclusive
/// appending across those writes.
///
/// # Errors
/// A read failure leaves the sink untouched. Each delimited segment opener
/// in the prefix or a Bundle member must declare the current registry.
/// Damage after a readable current declaration can permit filler without
/// supplying lineage.
/// An allocation error also leaves the sink untouched. A sink or
/// position error can leave a partial or displaced opener in the file. After
/// confirmed displacement, the write error carries a [`super::DisplacedAppend`].
/// A spent correction budget returns `WouldBlock` as the write error kind.
#[expect(
    clippy::result_large_err,
    reason = "preserve the native whole-read failure"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "keep the checked inputs and correction budget explicit"
)]
pub fn append_checked<W: Write>(
    sink: W,
    bytes: Vec<u8>,
    source_failure: Option<SourceReadFailure>,
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
    corrections: NonZeroUsize,
    mut append_once: impl FnMut(&mut W, &[u8]) -> io::Result<u64>,
) -> Result<CheckedAppend<W>, CheckedAppendError> {
    checked_open(
        sink,
        bytes,
        source_failure,
        limits,
        signatures,
        sealing,
        |mut sink, opening| {
            let (opener, end) = opening
                .append(corrections, |bytes| append_once(&mut sink, bytes))
                .map_err(CheckedAppendError::Write)?;
            Ok(SegmentWriter::after_opener(sink, opener, end))
        },
    )
}

/// Check a file prefix and append filler, an opener and initial frames together.
///
/// The read, refusal and opener evidence follow [`append_checked`].
/// Scratch holds the entire attempted write. The append callback receives
/// that write in one slice. If it lands elsewhere, the next attempt omits
/// filler and stale read evidence and runs the replayable frame builder
/// again against the replacement opener. The correction budget excludes the
/// first write.
///
/// # Errors
/// A read or staging error does not publish that attempt. A sink or
/// position error can leave a partial or displaced attempt in the file.
/// After confirmed displacement, the write error carries a
/// [`super::DisplacedAppend`] even if staging the correction fails. A spent
/// correction budget returns `WouldBlock` as the write error kind.
#[expect(
    clippy::result_large_err,
    reason = "preserve the native read and frame failures"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "keep the checked inputs and the staged writer inputs explicit"
)]
pub fn append_checked_with<W: Write>(
    sink: W,
    bytes: Vec<u8>,
    source_failure: Option<SourceReadFailure>,
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
    corrections: NonZeroUsize,
    scratch: &mut [u8],
    initial: impl FnMut(&mut SegmentWriter<Cursor<&mut [u8]>>) -> Result<(), SegmentWriteError>,
    append_once: impl FnMut(&mut W, &[u8]) -> io::Result<u64>,
) -> Result<CheckedAppend<W>, CheckedAppendError> {
    checked_open(
        sink,
        bytes,
        source_failure,
        limits,
        signatures,
        sealing,
        |sink, opening| {
            append_with_initial(opening, sink, corrections, scratch, initial, append_once).map_err(
                |error| match error {
                    SegmentWriteError::Io(cause) => CheckedAppendError::Write(cause),
                    cause => CheckedAppendError::InitialFrames(cause),
                },
            )
        },
    )
}

#[expect(
    clippy::result_large_err,
    reason = "preserve the native whole-read failure"
)]
fn checked_open<W: Write>(
    sink: W,
    mut bytes: Vec<u8>,
    source_failure: Option<SourceReadFailure>,
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
    publish: impl FnOnce(W, OpeningAppend<'_>) -> Result<SegmentWriter<W>, CheckedAppendError>,
) -> Result<CheckedAppend<W>, CheckedAppendError> {
    let read_end = bytes.len() as u64;
    if source_failure.is_some_and(|failure| {
        failure.offset != read_end || failure.offset.checked_add(failure.length).is_none()
    }) {
        return Err(CheckedAppendError::SourceExtent);
    }
    let mut hash = source_failure
        .is_none()
        .then(|| Hasher::new_derive_key(UNIT_CONTEXT));
    let outcome = check(&bytes, source_failure.is_some(), hash.as_mut(), bytes.len())
        .map_err(CheckedAppendError::Structural)?;
    if matches!(
        outcome,
        AppendOutcome::RefusedGeneration | AppendOutcome::RefusedRead
    ) {
        return Ok(CheckedAppend::Refused { outcome, sink });
    }
    if source_failure.is_none() && !bytes.is_empty() {
        bytes
            .try_reserve_exact(RESYNC_MAX_BYTES)
            .map_err(CheckedAppendError::Storage)?;
        bytes.resize(bytes.len() + RESYNC_MAX_BYTES, 0);
    }
    let original = read_tail(
        &bytes,
        read_end as usize,
        source_failure,
        limits,
        signatures,
        sealing,
    )?;
    let filler = original.filler;
    let lineage = if original.changed_healing_witness {
        // A newly complete witness can change the preceding link verdict.
        // Resolve that verdict against the actual filled bytes before
        // publishing the final lineage.
        let end = read_end as usize + filler;
        read_tail(&bytes[..end], end, None, limits, signatures, sealing)?.lineage()?
    } else {
        original.lineage()?
    };
    let marks = match original.torn_start {
        Some(start) if filler != 0 => TailMarks::Filled {
            torn_start: start,
            filler_start: read_end,
        },
        Some(start) => TailMarks::Torn { start },
        None => TailMarks::None,
    };
    let past = hash.map(|mut hash| {
        hash.update(&bytes[read_end as usize..read_end as usize + filler]);
        *hash.finalize().as_bytes()
    });
    let opening = OpeningAppend {
        read_end,
        filler,
        profile: None,
        lineage: lineage.as_ref().map(|link| Lineage {
            previous_head: &link.previous_head,
            ordinal: link.ordinal,
        }),
        past: past.as_ref(),
        marks,
        observed: original.observed,
    };
    drop(bytes);
    Ok(CheckedAppend::Opened {
        outcome,
        writer: publish(sink, opening)?,
    })
}

#[derive(Default)]
struct Tail {
    last_segment: Option<(Digest, Option<u64>)>,
    filler: usize,
    torn_start: Option<u64>,
    /// The whole read opened generation 2 and ends at an item boundary with
    /// no unrecovered framing damage.
    clean_end: bool,
    /// The whole read stopped at its item limit before the physical end.
    item_limited: bool,
    changed_healing_witness: bool,
    observed: FramingObservations,
}

impl Tail {
    #[expect(
        clippy::result_large_err,
        reason = "reuse the caller's typed failure without allocation"
    )]
    fn lineage(&self) -> Result<Option<Lineage<Digest>>, CheckedAppendError> {
        self.last_segment
            .map(|(previous_head, ordinal)| {
                Lineage::next(previous_head, ordinal).ok_or(CheckedAppendError::Ordinal)
            })
            .transpose()
    }
}

#[expect(
    clippy::result_large_err,
    reason = "preserve the native whole-read failure"
)]
fn read_tail(
    bytes: &[u8],
    length: usize,
    failure: Option<SourceReadFailure>,
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
) -> Result<Tail, CheckedAppendError> {
    let result = read_for_append(bytes, length, limits, signatures, sealing, failure)
        .map_err(CheckedAppendError::Read)?;
    check_append_registry(&result, &bytes[..length], limits, signatures)
        .map_err(CheckedAppendError::Read)?;
    Ok(match result {
        WholeFileRead::Opened(file) => match file.graph {
            ReadGraph::Second(graph) => {
                let filled = graph.append_tail.filled.as_ref();
                let (torn_start, filler) = filled.map_or_else(
                    || (tear(graph.framing_tail), 0),
                    |tail| (Some(tail.start), tail.filler),
                );
                let mut observed = FramingObservations::default();
                let (resyncs, recoveries) = filled.map_or(
                    (
                        graph.resynchronizations.len(),
                        graph.parity_recoveries.len(),
                    ),
                    |tail| (tail.resynchronizations, tail.parity_recoveries),
                );
                for damage in graph.recovered_framing_damage(resyncs, recoveries) {
                    observed.record(damage, length);
                }
                if filled.is_none()
                    && let Some(damage @ FramingDamage::Undelimitable { .. }) = graph.framing_tail
                {
                    observed.record(damage, length);
                }
                Tail {
                    last_segment: graph.append_tail.last_segment,
                    filler,
                    torn_start,
                    clean_end: filled.is_none() && graph.framing_tail.is_none(),
                    item_limited: graph.item_refusal.is_some(),
                    changed_healing_witness: graph.append_tail.changed_healing_witness,
                    observed,
                }
            }
            ReadGraph::First(_) => {
                return Err(CheckedAppendError::Read(ReadError {
                    offset: 0,
                    failure: ReadFailure::Generation(Generation::First),
                }));
            }
        },
        WholeFileRead::Unopened(file) => {
            let mut tail = Tail::default();
            if let FileFinding::ItemCount(_) = file.finding() {
                tail.item_limited = true;
            }
            if let Some(damage) = file.framing_before_failure() {
                tail.observed.record(damage, length);
            }
            if let FileFinding::Damage(damage) = file.finding() {
                tail.torn_start = tear(Some(damage));
                if tail.torn_start.is_none() {
                    tail.observed.record(damage, length);
                }
            }
            tail
        }
    })
}

/// Whether an item after the opener of a dedicated segment is another header
/// or a resync opener. The dedicated input is complete, so every item
/// delimits.
fn opens_another_segment(segment: &[u8]) -> bool {
    let registry = crate::v2::snapshot::transport::REGISTRY;
    let Ok(Some(opener)) = first_item(segment) else {
        return false;
    };
    let mut rest = &segment[opener.bytes().len()..];
    while let Ok(Some(item)) = first_item(rest) {
        if matches!(
            item.classify(registry),
            Ok(ItemKind::Header | ItemKind::Resync)
        ) {
            return true;
        }
        rest = &rest[item.bytes().len()..];
    }
    false
}

fn tear(damage: Option<FramingDamage>) -> Option<u64> {
    match damage {
        Some(FramingDamage::TornTail { offset, .. }) => Some(offset as u64),
        _ => None,
    }
}

/// Walks `bytes` item by item. `max_depth` bounds every item after the
/// opener: a supplied segment is held to the format's nesting bound, so an
/// item the reader refuses for its depth is refused before any byte is written.
fn check(
    bytes: &[u8],
    read_failed: bool,
    mut hash: Option<&mut Hasher>,
    max_depth: usize,
) -> Result<AppendOutcome, StructuralError> {
    use AppendOutcome::{Appended, AppendedResync, RefusedGeneration, RefusedRead};
    let terminal = if read_failed { RefusedRead } else { Appended };
    let incomplete = if read_failed {
        RefusedRead
    } else {
        AppendedResync
    };
    let opener = match first_item(bytes) {
        Ok(Some(opener)) => opener,
        Ok(None) => return Ok(terminal),
        Err(error) => {
            return match error.kind() {
                DecodeErrorKind::Malformed(_) => Ok(RefusedGeneration),
                DecodeErrorKind::Truncated if partial_opener(bytes)? => {
                    hash_bytes(hash, bytes);
                    Ok(incomplete)
                }
                DecodeErrorKind::Truncated => Ok(RefusedGeneration),
                _ => Err(error),
            };
        }
    };
    if opener.generation()? != Generation::Second {
        return Ok(RefusedGeneration);
    }
    let mut source = Cursor::new(bytes);
    let mut offset = opener.bytes().len() as u64;
    hash_bytes(hash.as_deref_mut(), opener.bytes());
    let end = bytes.len() as u64;
    let limits = Limits { max_depth };
    loop {
        match StructuralRange::scan(&mut source, offset, end, limits) {
            Ok(Some(item)) => {
                hash_bytes(
                    hash.as_deref_mut(),
                    &bytes[offset as usize..item.end() as usize],
                );
                offset = item.end();
            }
            Ok(None) => return Ok(terminal),
            Err(error) => {
                return match error.kind() {
                    DecodeErrorKind::Malformed(_) => {
                        hash_bytes(hash, &bytes[offset as usize..]);
                        Ok(AppendedResync)
                    }
                    DecodeErrorKind::Truncated => {
                        hash_bytes(hash, &bytes[offset as usize..]);
                        Ok(incomplete)
                    }
                    _ => Err(error),
                };
            }
        }
    }
}

fn hash_bytes(hash: Option<&mut Hasher>, bytes: &[u8]) {
    if let Some(hash) = hash {
        hash.update(bytes);
    }
}

fn partial_opener(bytes: &[u8]) -> Result<bool, StructuralError> {
    if bytes.first().is_none_or(|byte| byte >> 5 != head::ARRAY) {
        return Ok(false);
    }
    let mut fields = bytes;
    if let Some(tail) = bytes.strip_prefix(&[0x9f]) {
        fields = tail;
    } else if head::read_argument(&mut fields, head::ARRAY).is_none() {
        return Ok(true);
    }
    let mut source = Cursor::new(bytes);
    let end = bytes.len() as u64;
    let limits = Limits {
        max_depth: bytes.len(),
    };
    let mut offset = (bytes.len() - fields.len()) as u64;
    for expected in [&[1, 5][..], &[2][..]] {
        match StructuralRange::scan(&mut source, offset, end, limits) {
            Ok(Some(field)) => {
                let mut bytes = &bytes[offset as usize..field.end() as usize];
                if !head::read_argument(&mut bytes, head::UNSIGNED)
                    .is_some_and(|value| expected.contains(&value))
                {
                    return Ok(false);
                }
                offset = field.end();
            }
            Ok(None) => return Ok(true),
            Err(error) if error.kind() == DecodeErrorKind::Truncated => {
                return Ok(bytes
                    .get(offset as usize)
                    .is_some_and(|byte| byte >> 5 == head::UNSIGNED));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

/// Delimits an item of a supplied segment under the format's nesting bound, so
/// an item the reader refuses for its depth is refused before any byte is written.
fn first_item(bytes: &[u8]) -> Result<Option<Item<'_>>, StructuralError> {
    Item::first_with_depth(bytes, crate::v2::NESTING_LIMIT)
}
