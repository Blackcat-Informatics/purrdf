// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroUsize;
use std::collections::TryReserveError;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Mutex;

use purrdf_lex::allocation::try_boxed;
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError};

use crate::FastMap;
use crate::v2::stored_reference::PayloadSpool;
use crate::v2::{
    DIGEST_LENGTH, FileEnd, FrameType, IndexStorageItem, IndexStorageProblem, LinkState,
    ParityFindingKind, PayloadResourceError, ReadCapacity, ReadFailure, SegmentCheckError,
    StoredState, ValueName, WireError,
};

use super::{
    BlobRecord, ContentFinding, Event, FrameChecks, FrameFold, FrameFoldChange, FrameFoldResult,
    OpaqueReason, OpenerState, PayloadVerdict, PointChange, RecipeReplayError, ResultCursor,
    SegmentOpener, StorageFinding, Stream, Tail, Value,
};

/// Failure to establish and extract a blob from a committed archive segment.
#[derive(Debug)]
#[non_exhaustive]
pub enum BlobArchiveError {
    /// An error reading the archive source.
    Source(io::Error),
    /// An error reading or writing caller-owned scratch storage.
    Spool(io::Error),
    /// An error writing the decoded output.
    Output(io::Error),
    /// The stream could not establish the archive.
    Stream(Box<ReadFailure>),
    /// The selected archive needs a generation 2 segment.
    Legacy,
    /// The archive contains more than one segment or uses recovery.
    Segment,
    /// The frame's wire or content grammar failed at the reported offset.
    Wire {
        /// Position within the archive segment.
        position: u64,
        /// Native grammar refusal.
        cause: WireError,
    },
    /// The archive's parity frame failed verification.
    Parity {
        /// Position within the archive segment.
        position: u64,
        /// First verification finding for the parity frame.
        finding: ParityFindingKind,
    },
    /// A frame did not pass the required checks.
    Frame {
        /// Position within the archive segment.
        position: u64,
        /// Frame admission result.
        state: FrameFold,
        /// Link, payload, storage and commit checks.
        checks: FrameChecks,
    },
    /// A closing offsets item or locator has invalid placement or grammar.
    Storage(StorageFinding),
    /// The next input item exceeded the archive's item capacity.
    ItemCount {
        /// File-relative offset of the refused item.
        offset: u64,
        /// Number of items requested.
        count: u64,
    },
    /// The stream reported omitted or damaged material.
    Omitted,
    /// The archive did not end at a valid commit.
    End(FileEnd),
    /// The archive did not supply the requested inline blob.
    Missing(ValueName),
    /// The caller's in-memory unit index reached its entry limit.
    UnitCapacity(usize),
    /// An indexed unit would exceed the seekable spool's offset range.
    SpoolLength,
    /// The unit index could not allocate an entry.
    Allocation(TryReserveError),
    /// The recipe or one of its units failed replay.
    Replay(Box<RecipeReplayError>),
}

impl BlobArchiveError {
    fn stream(cause: ReadFailure) -> Self {
        match cause {
            ReadFailure::Segment(SegmentCheckError::Payload(PayloadResourceError::Spool(
                error,
            ))) => return Self::Spool(error),
            ReadFailure::Segment(SegmentCheckError::Payload(PayloadResourceError::SpoolLength)) => {
                return Self::SpoolLength;
            }
            _ => {}
        }
        match try_boxed(cause) {
            Ok(cause) => Self::Stream(cause),
            Err(allocation) => Self::Allocation(allocation),
        }
    }

    fn replay(cause: RecipeReplayError) -> Self {
        match try_boxed(cause) {
            Ok(cause) => Self::Replay(cause),
            Err(allocation) => Self::Allocation(allocation),
        }
    }
}

impl fmt::Display for BlobArchiveError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => write!(out, "GTS archive source failed: {error}"),
            Self::Spool(error) => write!(out, "GTS unit spool failed: {error}"),
            Self::Output(error) => write!(out, "GTS blob output failed: {error}"),
            Self::Stream(error) => error.fmt(out),
            Self::Legacy => out.write_str("bounded GTS blob extraction requires generation 2"),
            Self::Segment => out.write_str("GTS blob extraction requires one unrecovered segment"),
            Self::Wire { position, cause } => {
                write!(out, "GTS blob archive frame {position}: {cause}")
            }
            Self::Parity { position, finding } => {
                write!(out, "GTS blob archive parity frame {position}: {finding:?}")
            }
            Self::Frame {
                position,
                state,
                checks,
            } => {
                write!(
                    out,
                    "GTS blob archive frame {position} failed verification ({state:?}, {checks:?})"
                )
            }
            Self::Storage(finding) => write!(
                out,
                "GTS {:?} at byte {}: {:?}",
                finding.item, finding.offset, finding.problem
            ),
            Self::ItemCount { offset, count } => write!(
                out,
                "GTS archive item {count} at byte {offset} exceeds capacity"
            ),
            Self::Omitted => out.write_str("the GTS blob archive contains omitted material"),
            Self::End(end) => write!(out, "the GTS blob archive ends at {end:?}"),
            Self::Missing(name) => write!(out, "the GTS archive has no inline blob named {name:?}"),
            Self::UnitCapacity(limit) => write!(
                out,
                "the GTS unit index reached its limit of {limit} entries"
            ),
            Self::SpoolLength => out.write_str("GTS unit offsets exceed the spool's address range"),
            Self::Allocation(error) => error.fmt(out),
            Self::Replay(error) => error.fmt(out),
        }
    }
}

impl std::error::Error for BlobArchiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(cause) | Self::Spool(cause) | Self::Output(cause) => Some(cause),
            Self::Stream(cause) => Some(cause.as_ref()),
            Self::Wire { cause, .. }
            | Self::Storage(StorageFinding {
                problem: IndexStorageProblem::Malformed(cause),
                ..
            }) => Some(cause),
            Self::Allocation(cause) => Some(cause),
            Self::Replay(cause) => Some(cause.as_ref()),
            _ => None,
        }
    }
}

impl StructuredError for BlobArchiveError {
    thin_rust_error::error_visit! {
        Source(cause) => "gts-v2-blob-archive-source" { "cause" => Cause(cause) },
        Spool(cause) => "gts-v2-blob-archive-spool" { "cause" => Cause(cause) },
        Output(cause) => "gts-v2-blob-archive-output" { "cause" => Cause(cause) },
        Stream(cause) => "gts-v2-blob-archive-stream" { "cause" => Cause(cause.as_ref()) },
        Legacy => "gts-v2-blob-archive-generation" {},
        Segment => "gts-v2-blob-archive-segment" {},
        Wire { position, cause } => "gts-v2-blob-archive-wire" {
            "position" => Unsigned(u128::from(*position)), "cause" => Cause(cause),
        },
        Parity { position, finding } => "gts-v2-blob-archive-parity" {
            "position" => Unsigned(u128::from(*position)), "finding" => Record(finding),
        },
        Frame { position, state, checks } => "gts-v2-blob-archive-frame" {
            "position" => Unsigned(u128::from(*position)), "state" => Code(fold_code(*state)),
            "checks" => Record(checks),
        },
        Storage(finding) => "gts-v2-blob-archive-storage" { "finding" => Record(finding) },
        ItemCount { offset, count } => "gts-v2-blob-archive-item-count" {
            "offset" => Unsigned(u128::from(*offset)), "count" => Unsigned(u128::from(*count)),
        },
        Omitted => "gts-v2-blob-archive-omitted" {},
        End(end) => "gts-v2-blob-archive-end" { "end" => Code(end.error_code()) },
        Missing(name) => "gts-v2-blob-archive-missing" { "name" => Record(name) },
        UnitCapacity(limit) => "gts-v2-blob-archive-unit-capacity" { "limit" => Unsigned(*limit as u128) },
        SpoolLength => "gts-v2-blob-archive-spool-length" {},
        Allocation(cause) => "gts-v2-blob-archive-allocation" { "cause" => Cause(cause) },
        Replay(cause) => "gts-v2-blob-archive-replay" { "cause" => Cause(cause.as_ref()) },
    }
}

impl StructuredError for StorageFinding {
    fn visit<'a>(&'a self, visitor: &mut dyn ErrorVisitor<'a>) {
        visitor.variant("gts-v2-storage-finding");
        visitor.value(
            Some("position"),
            ErrorValue::Unsigned(u128::from(self.position)),
        );
        visitor.value(
            Some("offset"),
            ErrorValue::Unsigned(u128::from(self.offset)),
        );
        visitor.value(
            Some("length"),
            ErrorValue::Unsigned(u128::from(self.length)),
        );
        visitor.value(
            Some("item"),
            ErrorValue::Code(match self.item {
                IndexStorageItem::Offsets => "offsets",
                IndexStorageItem::Locator => "locator",
                IndexStorageItem::SnapshotLocator => "snapshot locator",
            }),
        );
        visitor.value(
            Some("problem"),
            match &self.problem {
                IndexStorageProblem::ClaimMismatch => ErrorValue::Code("claim-mismatch"),
                IndexStorageProblem::Misplaced => ErrorValue::Code("misplaced"),
                IndexStorageProblem::Malformed(cause) => ErrorValue::Cause(cause),
            },
        );
    }
}

impl StructuredError for FrameChecks {
    fn visit<'a>(&'a self, visitor: &mut dyn ErrorVisitor<'a>) {
        visitor.variant("gts-v2-forward-frame-checks");
        visitor.value(
            Some("link"),
            ErrorValue::Code(match self.link {
                LinkState::Linked => "linked",
                LinkState::Healed => "healed",
                LinkState::Broken => "broken",
            }),
        );
        visitor.value(
            Some("stored"),
            match self.stored {
                Some(StoredState::Matches) => ErrorValue::Code("matches"),
                Some(StoredState::Mismatch) => ErrorValue::Code("mismatch"),
                None => ErrorValue::Absent,
            },
        );
        visitor.value(
            Some("payload"),
            match &self.payload {
                PayloadVerdict::SealFailed => ErrorValue::Code("seal_failed"),
                PayloadVerdict::Verified => ErrorValue::Code("verified"),
                PayloadVerdict::Unchecked(cause) => ErrorValue::Cause(cause),
                PayloadVerdict::Malformed => ErrorValue::Code("malformed"),
                PayloadVerdict::DecodeFailed => ErrorValue::Code("decode-failed"),
                PayloadVerdict::TrailingCompressedBytes => {
                    ErrorValue::Code("trailing-compressed-bytes")
                }
                PayloadVerdict::DecodedLength => ErrorValue::Code("decoded-length"),
                PayloadVerdict::PayloadDigest => ErrorValue::Code("payload-digest"),
                PayloadVerdict::ReferenceTarget => ErrorValue::Code("reference-target"),
            },
        );
        if let Some(commit) = self.commit {
            visitor.value(Some("commit-valid"), ErrorValue::Boolean(commit.valid));
            visitor.value(
                Some("count"),
                ErrorValue::Unsigned(u128::from(commit.actual_count)),
            );
            visitor.value(
                Some("count-matches"),
                ErrorValue::Boolean(commit.count_matches),
            );
            visitor.value(
                Some("root-matches"),
                ErrorValue::Boolean(commit.root_matches),
            );
        }
        if let Some(kind) = &self.unknown_type {
            visitor.value(Some("unknown-type"), ErrorValue::Cause(kind));
        }
    }
}

const fn fold_code(state: FrameFold) -> &'static str {
    match state {
        FrameFold::Folded => "folded",
        FrameFold::NotContent => "not-content",
        FrameFold::Opaque(reason) => match reason {
            OpaqueReason::MissingKey => "missing_key",
            OpaqueReason::Malformed => "malformed",
            OpaqueReason::ChainBreak => "broken-link",
            OpaqueReason::Stopped => "stopped",
            OpaqueReason::Damaged => "damaged",
            OpaqueReason::UnsupportedCritical => "unsupported-critical",
            OpaqueReason::UnknownCodec => "unknown-codec",
            OpaqueReason::ExceedsCapacity => "exceeds-capacity",
            OpaqueReason::UnknownFrameType => "unknown-frame-type",
        },
    }
}

// The decoder records a direct target before the unit arrives. The archive
// can then index that same extent for recipe replay. A held frame and its
// witness can both be recorded before delivery, so remember both unit identities.
struct Storage<S> {
    file: S,
    end: u64,
    recent: [Option<(ValueName, u64)>; 2],
    units: FastMap<[u8; DIGEST_LENGTH], (u64, u64)>,
}

impl<S: Write + Seek> Storage<S> {
    fn recent_offset(&self, name: ValueName) -> Option<u64> {
        self.recent
            .iter()
            .flatten()
            .find_map(|&(unit, offset)| (unit == name).then_some(offset))
    }

    fn append(&mut self, bytes: &[u8]) -> Result<u64, PayloadResourceError> {
        let at = self.end;
        let end = at
            .checked_add(bytes.len() as u64)
            .ok_or(PayloadResourceError::SpoolLength)?;
        self.file
            .seek(SeekFrom::Start(at))
            .map_err(PayloadResourceError::Spool)?;
        self.file
            .write_all(bytes)
            .map_err(PayloadResourceError::Spool)?;
        self.end = end;
        Ok(at)
    }
}

struct Spool<S>(Mutex<Storage<S>>);

impl<S> fmt::Debug for Spool<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Spool").finish_non_exhaustive()
    }
}

impl<S> Spool<S> {
    fn storage(&self) -> io::Result<std::sync::MutexGuard<'_, Storage<S>>> {
        self.0
            .try_lock()
            .map_err(|_| io::Error::other("GTS spool is unavailable"))
    }
}

impl<S: Read + Write + Seek + Send> PayloadSpool for Spool<S> {
    fn append(&self, bytes: &[u8]) -> Result<u64, PayloadResourceError> {
        let name = ValueName::of(bytes);
        let mut storage = self.storage().map_err(PayloadResourceError::Spool)?;
        if let Some(&(offset, length)) = storage.units.get(&name.digest)
            && length == name.length
        {
            return Ok(offset);
        }
        if let Some(offset) = storage.recent_offset(name) {
            return Ok(offset);
        }
        let offset = storage.append(bytes)?;
        storage.recent = [Some((name, offset)), storage.recent[0]];
        drop(storage);
        Ok(offset)
    }

    fn read(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let mut storage = self.storage()?;
        storage.file.seek(SeekFrom::Start(offset))?;
        storage.file.read_exact(bytes)?;
        let unit = ValueName::of(bytes);
        if storage.units.get(&unit.digest) != Some(&(offset, unit.length))
            && storage.recent_offset(unit) != Some(offset)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "GTS spool contents changed",
            ));
        }
        drop(storage);
        Ok(())
    }
}

/// Write one inline blob from a single committed generation 2 segment with registry 3.
///
/// Units that precede the recipe are written to the caller's seekable spool
/// from offset zero. The spool also holds direct chunk and blob payloads
/// for same-segment references. Supply independent scratch storage and staged output. The
/// caller controls the number of in-memory unit offsets, the replay buffer,
/// and the forward reader's frame and archive-wide capacities. In particular,
/// `capacity.rebuilt_bytes` bounds the total length replayed across recipes
/// for the requested name. Each matching recipe is verified. Output is written once.
/// `capacity.items` caps retained frame-length records and `capacity.formed_bytes`
/// bounds formed data. Scratch needs to hold one recipe unit. Framing
/// arbitrary CBOR also keeps one count per open indefinite-length container.
/// GTS writers emit definite-length items.
///
/// Plain and conforming GTS Zstandard payloads use the same admission checks
/// as the forward reader. Link healing confirmed by the next frame is accepted.
/// Output remains provisional until this call returns successfully and may
/// already contain bytes on error.
///
/// # Errors
/// Returns typed refusals for a missing blob, unsupported or damaged
/// archive, exceeded capacity, or failed source, spool, or output.
pub fn read_committed_blob(
    mut source: impl Read,
    spool: impl Read + Write + Seek + Send,
    mut output: impl Write,
    name: ValueName,
    capacity: ReadCapacity,
    max_units: NonZeroUsize,
    scratch: &mut [u8],
) -> Result<ValueName, BlobArchiveError> {
    let spool = Spool(Mutex::new(Storage {
        file: spool,
        end: 0,
        recent: [None; 2],
        units: FastMap::default(),
    }));
    let mut stream = Stream::for_blob_archive(capacity, &spool);
    let mut buffer = [0; 16 * 1024];
    let mut archive = Archive {
        name,
        spool: &spool,
        output: &mut output,
        scratch,
        max_units,
        remaining_rebuild: capacity.rebuilt_bytes,
        inline: None,
        written: false,
    };
    loop {
        let count = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(cause) if cause.kind() == io::ErrorKind::Interrupted => continue,
            Err(cause) => return Err(BlobArchiveError::Source(cause)),
        };
        let mut result = Ok(());
        let parsed = stream.feed(&buffer[..count], |event| {
            if result.is_ok() {
                result = archive.observe(event);
            }
        });
        result?;
        parsed.map_err(BlobArchiveError::stream)?;
        if let Some(Tail::ItemCount { offset, count, .. }) = stream.stopped_tail() {
            return Err(BlobArchiveError::ItemCount { offset, count });
        }
        if stream.has_legacy_input() {
            return Err(BlobArchiveError::Legacy);
        }
    }
    let mut result = Ok(());
    let point = stream
        .result_delta(true, &mut ResultCursor::default(), |change| {
            if result.is_ok()
                && let FrameFoldChange::Set(frame) = change
            {
                result = check_frame(frame);
            }
        })
        .map_err(BlobArchiveError::stream)?;
    result?;
    for change in point.iter() {
        match change {
            PointChange::FileEnd(FileEnd::AtValidCommit | FileEnd::AtAuthenticatedCommit) => {}
            PointChange::FileEnd(end) => return Err(BlobArchiveError::End(end)),
            PointChange::Storage(findings) => {
                for finding in findings.into_iter().flatten() {
                    check_storage(finding)?;
                }
            }
            PointChange::ProjectedStorage {
                finding: Some(finding),
                ..
            } => check_storage(finding)?,
            PointChange::LeftOut(count) if count != 0 => return Err(BlobArchiveError::Omitted),
            PointChange::EndRecovery(Some(_)) => return Err(BlobArchiveError::Segment),
            _ => {}
        }
    }
    if !archive.written {
        return Err(BlobArchiveError::Missing(name));
    }
    output.flush().map_err(BlobArchiveError::Output)?;
    Ok(name)
}

struct Archive<'a, S, W> {
    name: ValueName,
    spool: &'a Spool<S>,
    output: &'a mut W,
    scratch: &'a mut [u8],
    max_units: NonZeroUsize,
    remaining_rebuild: u64,
    inline: Option<(u64, u64)>,
    written: bool,
}

impl<S: Read + Write + Seek + Send, W: Write> Archive<'_, S, W> {
    fn observe(&mut self, event: Event<'_>) -> Result<(), BlobArchiveError> {
        match event {
            Event::Opener(SegmentOpener {
                state: OpenerState::Readable { registry, .. },
                segment: 0,
                resync: None,
                ..
            }) => {
                if registry.get() != crate::v2::REGISTRY_VERSION {
                    return Err(BlobArchiveError::stream(ReadFailure::Registry(
                        registry.get(),
                    )));
                }
            }
            Event::Opener(SegmentOpener {
                state: OpenerState::Unreadable(cause),
                ..
            }) => {
                return Err(BlobArchiveError::stream(ReadFailure::Wire(cause)));
            }
            Event::Opener(SegmentOpener {
                state: OpenerState::LinksUnavailable { hash_algorithm, .. },
                ..
            }) => {
                return Err(BlobArchiveError::stream(ReadFailure::UnavailableHash(
                    hash_algorithm,
                )));
            }
            Event::Opener(_) | Event::Recovered { .. } => {
                return Err(BlobArchiveError::Segment);
            }
            Event::Storage { finding, .. } => check_storage(finding)?,
            Event::Fold(frame) | Event::FoldReplaced(frame) => check_frame(&frame)?,
            Event::Opaque { .. } | Event::UnknownItem { .. } | Event::RecoveryCapacity { .. } => {
                return Err(BlobArchiveError::Omitted);
            }
            Event::Arrival(arrival, Value::Blob(record)) => {
                let at = (arrival.position, arrival.index);
                match record {
                    BlobRecord::Declaration {
                        kind: FrameType::Blob,
                        name,
                        ..
                    } if name == self.name && !self.written => {
                        self.inline = Some(at);
                    }
                    BlobRecord::Declaration {
                        kind: FrameType::Recipe,
                        name,
                        entries: Some(entries),
                        ..
                    } if name == self.name => {
                        let Some(remaining) = self.remaining_rebuild.checked_sub(name.length)
                        else {
                            return Err(BlobArchiveError::stream(ReadFailure::RebuildCapacity(
                                name,
                            )));
                        };
                        self.remaining_rebuild = remaining;
                        let mut storage = self.spool.storage().map_err(BlobArchiveError::Spool)?;
                        let mut discard = io::sink();
                        let destination: &mut dyn Write = if self.written {
                            &mut discard
                        } else {
                            &mut *self.output
                        };
                        entries
                            .replay_with_lengths(
                                self.scratch,
                                |unit, bytes| {
                                    let Some(&(offset, length)) = storage.units.get(&unit.digest)
                                    else {
                                        return Ok(None);
                                    };
                                    if length == unit.length {
                                        storage.file.seek(SeekFrom::Start(offset))?;
                                        storage.file.read_exact(bytes)?;
                                    }
                                    Ok(Some(length))
                                },
                                destination,
                            )
                            .map_err(BlobArchiveError::replay)?;
                        self.written = true;
                    }
                    BlobRecord::Unit { name, bytes } => {
                        self.store(name, bytes)?;
                        if self.inline == Some(at) && !self.written && name == self.name {
                            self.output
                                .write_all(bytes)
                                .map_err(BlobArchiveError::Output)?;
                            self.written = true;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn store(&self, name: ValueName, bytes: &[u8]) -> Result<(), BlobArchiveError> {
        let mut storage = self.spool.storage().map_err(BlobArchiveError::Spool)?;
        if storage.units.contains_key(&name.digest) {
            return Ok(());
        }
        if storage.units.len() == self.max_units.get() {
            return Err(BlobArchiveError::UnitCapacity(self.max_units.get()));
        }
        storage
            .units
            .try_reserve(1)
            .map_err(BlobArchiveError::Allocation)?;
        let offset = match storage.recent_offset(name) {
            Some(offset) => offset,
            None => storage.append(bytes).map_err(|cause| {
                BlobArchiveError::stream(ReadFailure::Segment(SegmentCheckError::Payload(cause)))
            })?,
        };
        storage.units.insert(name.digest, (offset, name.length));
        drop(storage);
        Ok(())
    }
}

fn check_storage(finding: StorageFinding) -> Result<(), BlobArchiveError> {
    match finding.problem {
        IndexStorageProblem::ClaimMismatch => Ok(()),
        IndexStorageProblem::Misplaced | IndexStorageProblem::Malformed(_) => {
            Err(BlobArchiveError::Storage(finding))
        }
    }
}

fn check_frame(frame: &FrameFoldResult) -> Result<(), BlobArchiveError> {
    if frame.findings.unit_mismatches != 0 {
        return Err(BlobArchiveError::stream(ReadFailure::BlobDigest));
    }
    if let Some(cause) = frame.findings.wire.or(match frame.findings.content {
        Some(ContentFinding::Malformed(cause)) => Some(cause),
        _ => None,
    }) {
        return Err(BlobArchiveError::Wire {
            position: frame.position,
            cause,
        });
    }
    let checks = frame.checks;
    if let Some(finding) = frame.findings.parity.iter().flatten().next() {
        return Err(BlobArchiveError::Parity {
            position: frame.position,
            finding: *finding,
        });
    }
    if matches!(frame.state, FrameFold::Opaque(_))
        || checks.link == LinkState::Broken
        || checks.stored == Some(StoredState::Mismatch)
        || checks.payload != PayloadVerdict::Verified
        || checks.commit.is_some_and(|check| !check.valid)
    {
        return Err(BlobArchiveError::Frame {
            position: frame.position,
            state: frame.state,
            checks,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use crate::v2::{FrameField, Item, SegmentWriter};

    use super::*;

    #[test]
    fn archive_commits_only_after_the_recipe_and_late_commit_verify() {
        let blob = (0..300 * 1024)
            .map(|index| (index / 257) as u8)
            .collect::<Vec<_>>();
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let name = writer.add_chunked_blob(&blob, None).unwrap();
        writer.add_commit().unwrap();
        let mut bytes = writer.into_inner();

        let mut scratch = vec![0; 256 * 1024];
        let mut read = |bytes: &[u8], units: usize, rebuilt_bytes: u64, output: &mut Vec<u8>| {
            read_committed_blob(
                bytes,
                Cursor::new(Vec::new()),
                output,
                name,
                ReadCapacity {
                    rebuilt_bytes,
                    ..ReadCapacity::default()
                },
                NonZeroUsize::new(units).unwrap(),
                &mut scratch,
            )
        };
        let mut output = Vec::new();
        assert!(matches!(
            read(&bytes, 1, name.length, &mut output),
            Err(BlobArchiveError::UnitCapacity(1))
        ));
        assert_eq!(output, [] as [u8; 0]);
        assert!(matches!(
            read(&bytes, 8, name.length - 1, &mut output),
            Err(BlobArchiveError::Stream(failure))
                if matches!(*failure, ReadFailure::RebuildCapacity(requested) if requested == name)
        ));
        assert_eq!(output, [] as [u8; 0]);
        assert_eq!(read(&bytes, 8, name.length, &mut output).unwrap(), name);
        assert_eq!(output, blob);

        let mut offset = 0;
        loop {
            let item = Item::first(&bytes[offset..]).unwrap().unwrap();
            if offset + item.bytes().len() == bytes.len() {
                let commit = item.frame().unwrap().unwrap();
                let damaged = offset + commit.start(FrameField::Signatures) - 1;
                bytes[damaged] ^= 1;
                break;
            }
            offset += item.bytes().len();
        }
        output.clear();
        let error = read(&bytes, 8, name.length, &mut output).unwrap_err();
        assert!(
            matches!(
                error,
                BlobArchiveError::Frame { .. } | BlobArchiveError::End(_)
            ),
            "{error}"
        );
        assert_eq!(output, blob);
    }
}
