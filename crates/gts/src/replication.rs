// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Replication inventory helpers for the Rust CLI.
//!
//! These helpers expose byte ranges and frame boundaries from the same CBOR
//! sequence and hash primitives as the reader, without adding runtime JSON
//! dependencies.

mod error;
pub use error::{InventoryProblem, ReplicationError};

use purrdf_hash::Domain;
use purrdf_hash::hex::Lower;
use purrdf_iri::json_escape::{JsonEscapes, push_string};
use purrdf_lex::cbor::Value;

pub use crate::model::ByteRange;
use crate::model::{Diagnostic, StreamableInfo};
use crate::reader::{
    GtsReadLimitError, GtsReadLimits, is_header_item, read_file_segments,
    read_file_segments_with_limits,
};
use crate::wire::{
    blake3_256, canonical, content_id, header_id, iter_items, map_get, unwrap_header,
};

/// Byte range, identity, and chain-validation state for one frame.
#[derive(Clone, Debug)]
pub struct FrameInventory {
    /// Absolute CBOR sequence item index.
    pub item_index: u64,
    /// Zero-based frame index within the segment.
    pub frame_index: u64,
    /// Start byte offset in the original file.
    pub start: u64,
    /// End byte offset, exclusive.
    pub end: u64,
    /// Stored frame id when present, otherwise the computed content id.
    pub id: Vec<u8>,
    /// Wire frame `"t"` value.
    pub frame_type: String,
    /// True when both self-id and `prev` chain checks passed for this frame.
    pub valid: bool,
    /// Stored `prev` chain-link bytes the frame claims to chain onto.
    ///
    /// `None` for header-derived seed frames and non-map placeholder frames.
    pub prev: Option<Vec<u8>>,
}

/// Inventory for one segment in a possibly concatenated GTS file.
#[derive(Clone, Debug)]
pub struct SegmentInventory {
    /// Zero-based segment index.
    pub index: u64,
    /// Absolute CBOR item index of the segment header.
    pub item_start: u64,
    /// Absolute CBOR item index one past the segment.
    pub item_end: u64,
    /// Start byte offset of the segment.
    pub start: u64,
    /// End byte offset, exclusive.
    pub end: u64,
    /// Segment profile from the header.
    pub profile: String,
    /// Segment head id, when the segment was foldable.
    pub head: Option<Vec<u8>>,
    /// Number of frames after the header.
    pub frame_count: u64,
    /// Computed layout/streamability state.
    pub layout: StreamableInfo,
    /// Diagnostics produced while folding this segment.
    pub diagnostics: Vec<Diagnostic>,
    /// Per-frame byte ranges and chain validation state.
    pub frames: Vec<FrameInventory>,
}

/// Byte and segment inventory for a GTS file.
#[derive(Clone, Debug)]
pub struct Inventory {
    /// Segment inventories in file order.
    pub segments: Vec<SegmentInventory>,
    /// Fatal file-level diagnostic, if no segment inventory can be trusted.
    pub fatal: Option<Diagnostic>,
    /// Offset of a torn trailing CBOR item.
    pub torn: Option<crate::wire::TornAppendError>,
    /// End offset of the last complete CBOR item.
    pub clean_end: u64,
    /// Number of complete CBOR items parsed before any torn append.
    pub item_count: u64,
}

/// Result category for a replication missing-range query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MissingStatus {
    /// The peer head is already current.
    Complete,
    /// Concrete byte ranges can resume the peer.
    Ranges,
    /// The peer head is unknown; a full scan or full transfer is needed.
    Unknown,
    /// The inventory is not trustworthy enough to compute ranges.
    Error,
}

/// Missing byte-range result relative to a peer's known head.
#[derive(Clone, Debug)]
pub struct MissingResult {
    /// High-level result category.
    pub status: MissingStatus,
    /// Peer head used for the query.
    pub from_head: Vec<u8>,
    /// Byte ranges needed by the peer.
    pub ranges: Vec<ByteRange>,
    /// Whether the peer must scan or re-request broader state.
    pub scan_required: bool,
    /// Original native reason for `Unknown` or `Error`.
    pub detail: Option<ReplicationError>,
}

impl Inventory {
    /// True when the inventory contains file-level, segment-level, or torn-append problems.
    pub fn has_problems(&self) -> bool {
        self.fatal.is_some()
            || self.torn.is_some()
            || self
                .segments
                .iter()
                .any(|segment| !segment.diagnostics.is_empty())
    }

    /// Retain the first original file, torn-item or segment finding.
    pub fn problem(&self) -> Option<InventoryProblem> {
        if let Some(fatal) = &self.fatal {
            return Some(InventoryProblem::Fatal(fatal.clone()));
        }
        if let Some(error) = &self.torn {
            return Some(InventoryProblem::Torn(error.clone()));
        }
        self.segments.iter().find_map(|segment| {
            segment
                .diagnostics
                .first()
                .map(|diagnostic| InventoryProblem::Segment {
                    segment: segment.index,
                    diagnostic: diagnostic.clone(),
                })
        })
    }
}

fn item_end(items: &[(usize, Value)], torn: Option<usize>, data_len: usize, index: usize) -> usize {
    items
        .get(index + 1)
        .map_or_else(|| torn.unwrap_or(data_len), |(offset, _)| *offset)
}

fn header_profile(item: &Value) -> String {
    unwrap_header(item)
        .ok()
        .and_then(|header| map_get(header, "prof").and_then(Value::as_text))
        .unwrap_or("generic")
        .to_string()
}

fn header_stored_id(item: &Value) -> Option<Vec<u8>> {
    unwrap_header(item).ok().and_then(|header| {
        if let Some(Value::Bytes(id)) = map_get(header, "id") {
            Some(id.clone())
        } else {
            None
        }
    })
}

fn header_computed_id(item: &Value) -> Option<Vec<u8>> {
    unwrap_header(item).ok().map(|header| header_id(header))
}

fn collect_frames(
    items: &[(usize, Value)],
    torn: Option<usize>,
    data_len: usize,
    start: usize,
    end: usize,
) -> Vec<FrameInventory> {
    let mut frames = Vec::new();
    let mut expected_prev = header_stored_id(&items[start].1)
        .or_else(|| header_computed_id(&items[start].1))
        .unwrap_or_default();
    for item_index in (start + 1)..end {
        let item_start = items[item_index].0;
        let item_end = item_end(items, torn, data_len, item_index);
        let frame_index = item_index - start - 1;
        let Value::Map(frame) = &items[item_index].1 else {
            frames.push(FrameInventory {
                item_index: item_index as u64,
                frame_index: frame_index as u64,
                start: item_start as u64,
                end: item_end as u64,
                id: Vec::new(),
                frame_type: "<non-map>".to_string(),
                valid: false,
                prev: None,
            });
            continue;
        };
        let computed = content_id(frame);
        let stored_id = match map_get(frame, "id") {
            Some(Value::Bytes(id)) => Some(id.clone()),
            _ => None,
        };
        let id_ok = stored_id
            .as_deref()
            .is_some_and(|stored| stored == computed.as_slice());
        // Replication uses the same id/prev chain invariant as the reader, but
        // keeps scanning so callers can still identify byte ranges around bad
        // frames.
        let stored_prev = match map_get(frame, "prev") {
            Some(Value::Bytes(prev)) => Some(prev.clone()),
            _ => None,
        };
        let prev_ok = stored_prev.as_deref() == Some(expected_prev.as_slice());
        let id = stored_id.clone().unwrap_or_else(|| computed.clone());
        expected_prev = stored_id.unwrap_or(computed);
        frames.push(FrameInventory {
            item_index: item_index as u64,
            frame_index: frame_index as u64,
            start: item_start as u64,
            end: item_end as u64,
            id,
            frame_type: map_get(frame, "t")
                .and_then(Value::as_text)
                .unwrap_or("<unknown>")
                .to_string(),
            valid: id_ok && prev_ok,
            prev: stored_prev,
        });
    }
    frames
}

/// Build a replication inventory from raw GTS bytes.
pub fn inventory(data: &[u8]) -> Inventory {
    inventory_with_segments(data, read_file_segments(data))
}

/// Build a replication inventory under an explicit whole-read contract.
///
/// # Errors
/// Returns the first resource refusal without publishing a partial inventory.
pub fn inventory_with_limits(
    data: &[u8],
    limits: GtsReadLimits,
) -> Result<Inventory, GtsReadLimitError> {
    let segments = read_file_segments_with_limits(data, limits)?;
    Ok(inventory_with_segments(data, segments))
}

fn inventory_with_segments(data: &[u8], fs: crate::reader::FileSegments) -> Inventory {
    let (items, torn) = iter_items(data);
    let clean_end = torn.unwrap_or(data.len());
    if items.is_empty() || fs.fatal.is_some() {
        return Inventory {
            segments: Vec::new(),
            fatal: fs.fatal,
            torn: fs.torn,
            clean_end: clean_end as u64,
            item_count: items.len() as u64,
        };
    }

    let bounds: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, (_, item))| is_header_item(item))
        .map(|(index, _)| index)
        .collect();
    if bounds.first() != Some(&0) {
        return Inventory {
            segments: Vec::new(),
            fatal: fs.fatal,
            torn: fs.torn,
            clean_end: clean_end as u64,
            item_count: items.len() as u64,
        };
    }

    let ends: Vec<usize> = bounds
        .iter()
        .skip(1)
        .copied()
        .chain([items.len()])
        .collect();
    let segments = bounds
        .iter()
        .zip(ends.iter())
        .enumerate()
        .map(|(index, (&start_item, &end_item))| {
            let graph = &fs.segments[index];
            let start = items[start_item].0;
            let end = if end_item < items.len() {
                items[end_item].0
            } else {
                clean_end
            };
            SegmentInventory {
                index: index as u64,
                item_start: start_item as u64,
                item_end: end_item as u64,
                start: start as u64,
                end: end as u64,
                profile: graph
                    .segment_profiles
                    .first()
                    .cloned()
                    .unwrap_or_else(|| header_profile(&items[start_item].1)),
                head: graph.segment_heads.first().cloned(),
                frame_count: end_item.saturating_sub(start_item + 1) as u64,
                layout: graph
                    .segment_streamable
                    .first()
                    .cloned()
                    .unwrap_or_default(),
                diagnostics: graph.diagnostics.clone(),
                frames: collect_frames(&items, torn, data.len(), start_item, end_item),
            }
        })
        .collect();

    Inventory {
        segments,
        fatal: fs.fatal,
        torn: fs.torn,
        clean_end: clean_end as u64,
        item_count: items.len() as u64,
    }
}

/// The hash domain of the aggregate over every segment head: the first element
/// of its CBOR array.
const SEGMENT_HEADS_DOMAIN: Domain = Domain::new(b"gts-segment-heads-v1");

fn aggregate_digest(inventory: &Inventory) -> Vec<u8> {
    let heads: Vec<Value> = inventory
        .segments
        .iter()
        .filter_map(|segment| segment.head.as_ref())
        .map(|head| Value::Bytes(head.clone()))
        .collect();
    blake3_256(&canonical(&Value::Array(vec![
        SEGMENT_HEADS_DOMAIN.as_str().into(),
        Value::Array(heads),
    ])))
    .to_vec()
}

/// A report string as a whole JSON string: the workspace's one JSON escape
/// law, [`purrdf_iri::json_escape`], in its [`JsonEscapes::Controls`] spelling
/// (DEL and the C1 controls escaped too, as this writer always has).
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    push_string(&mut out, text, JsonEscapes::Controls);
    out
}

fn json_hex(bytes: &[u8]) -> String {
    format!("\"{}\"", Lower(bytes))
}

fn json_optional_hex(value: Option<&[u8]>) -> String {
    value.map_or_else(|| "null".to_string(), json_hex)
}

fn diagnostic_json(diagnostic: &Diagnostic) -> String {
    format!(
        "{{\"code\":{},\"detail\":{},\"frame_index\":{}}}",
        json_string(&diagnostic.code),
        json_string(&diagnostic.detail),
        diagnostic
            .frame_index
            .map_or_else(|| "null".to_string(), |index| index.to_string())
    )
}

pub(crate) fn diagnostics_json(diagnostics: &[Diagnostic]) -> String {
    format!(
        "[{}]",
        diagnostics
            .iter()
            .map(diagnostic_json)
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn fatal_json(fatal: Option<&Diagnostic>) -> String {
    fatal.map_or_else(|| "null".to_string(), diagnostic_json)
}

fn layout_json(layout: &StreamableInfo) -> String {
    format!(
        "{{\"claimed\":{},\"covered\":{},\"tail\":{},\"head\":{}}}",
        layout.claimed,
        layout.covered,
        layout.tail,
        json_optional_hex(layout.head.as_deref())
    )
}

fn range_json(range: &ByteRange) -> String {
    format!(
        "{{\"start\":{},\"end\":{},\"length\":{}}}",
        range.start,
        range.end,
        range.end.saturating_sub(range.start)
    )
}

/// Render the segment heads and aggregate digest as `gts-replication-heads-v1` JSON.
pub fn heads_json(inventory: &Inventory) -> String {
    let segment_heads: Vec<String> = inventory
        .segments
        .iter()
        .filter_map(|segment| segment.head.as_deref())
        .map(json_hex)
        .collect();
    let file_head = inventory
        .segments
        .last()
        .and_then(|segment| segment.head.as_deref());
    format!(
        "{{\"schema\":\"gts-replication-heads-v1\",\"clean\":{},\"segment_heads\":[{}],\
         \"aggregate\":{{\"schema\":\"gts-segment-heads-v1\",\"count\":{},\
         \"digest\":{},\"file_head\":{}}},\"torn_at\":{},\"fatal\":{}}}\n",
        !inventory.has_problems(),
        segment_heads.join(","),
        segment_heads.len(),
        json_hex(&aggregate_digest(inventory)),
        json_optional_hex(file_head),
        inventory
            .torn
            .as_ref()
            .map_or_else(|| "null".to_string(), |error| error.offset.to_string()),
        fatal_json(inventory.fatal.as_ref())
    )
}

/// Render per-segment byte/item ranges and layout as `gts-replication-segments-v1` JSON.
pub fn segments_json(inventory: &Inventory) -> String {
    let segments = inventory
        .segments
        .iter()
        .map(|segment| {
            format!(
                "{{\"index\":{},\"byte_range\":{},\"item_range\":{{\"start\":{},\"end\":{}}},\
                 \"profile\":{},\"head\":{},\"frame_count\":{},\"layout\":{},\
                 \"diagnostics\":{}}}",
                segment.index,
                range_json(&ByteRange {
                    start: segment.start,
                    end: segment.end,
                }),
                segment.item_start,
                segment.item_end,
                json_string(&segment.profile),
                json_optional_hex(segment.head.as_deref()),
                segment.frame_count,
                layout_json(&segment.layout),
                diagnostics_json(&segment.diagnostics)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"schema\":\"gts-replication-segments-v1\",\"clean\":{},\"segments\":[{}],\
         \"item_count\":{},\"torn_at\":{},\"fatal\":{}}}\n",
        !inventory.has_problems(),
        segments,
        inventory.item_count,
        inventory
            .torn
            .as_ref()
            .map_or_else(|| "null".to_string(), |error| error.offset.to_string()),
        fatal_json(inventory.fatal.as_ref())
    )
}

/// Locate the first valid frame carrying `id`, scanning segments and their
/// frames in file order.
///
/// Returns the `(segment_index, frame_index)` pair, suitable for indexing
/// back into [`Inventory::segments`] and [`SegmentInventory::frames`].
/// Invalid frames (failed id or `prev` chain checks) are skipped, matching
/// the trust rule used throughout this module: only a validated chain
/// position counts as a known head.
fn find_frame(inventory: &Inventory, id: &[u8]) -> Option<(usize, usize)> {
    for (segment_index, segment) in inventory.segments.iter().enumerate() {
        for (frame_index, frame) in segment.frames.iter().enumerate() {
            if frame.valid && frame.id.as_slice() == id {
                return Some((segment_index, frame_index));
            }
        }
    }
    None
}

/// Compute the byte ranges a peer at `from_head` is missing from this inventory.
///
/// `from_head` may name a segment head or any valid frame id; an unknown head
/// yields [`MissingStatus::Unknown`] with `scan_required` set.
pub fn missing(inventory: &Inventory, from_head: &[u8]) -> MissingResult {
    if inventory.has_problems() {
        return MissingResult {
            status: MissingStatus::Error,
            from_head: from_head.to_vec(),
            ranges: Vec::new(),
            scan_required: false,
            detail: inventory
                .problem()
                .map(|problem| ReplicationError::Inventory(Box::new(problem))),
        };
    }
    for segment in &inventory.segments {
        if segment
            .head
            .as_deref()
            .is_some_and(|head| head == from_head)
        {
            let ranges = if segment.end < inventory.clean_end {
                vec![ByteRange {
                    start: segment.end,
                    end: inventory.clean_end,
                }]
            } else {
                Vec::new()
            };
            return MissingResult {
                status: if ranges.is_empty() {
                    MissingStatus::Complete
                } else {
                    MissingStatus::Ranges
                },
                from_head: from_head.to_vec(),
                ranges,
                scan_required: false,
                detail: None,
            };
        }
    }
    if let Some((segment_index, frame_index)) = find_frame(inventory, from_head) {
        let frame = &inventory.segments[segment_index].frames[frame_index];
        let ranges = if frame.end < inventory.clean_end {
            vec![ByteRange {
                start: frame.end,
                end: inventory.clean_end,
            }]
        } else {
            Vec::new()
        };
        return MissingResult {
            status: if ranges.is_empty() {
                MissingStatus::Complete
            } else {
                MissingStatus::Ranges
            },
            from_head: from_head.to_vec(),
            ranges,
            scan_required: false,
            detail: None,
        };
    }
    MissingResult {
        status: MissingStatus::Unknown,
        from_head: from_head.to_vec(),
        ranges: Vec::new(),
        scan_required: true,
        detail: Some(ReplicationError::UnknownHead {
            head: from_head.to_vec(),
        }),
    }
}

/// Render a [`missing`] result as `gts-replication-missing-v1` JSON.
pub fn missing_json(result: &MissingResult) -> String {
    let status = match result.status {
        MissingStatus::Complete => "complete",
        MissingStatus::Ranges => "ranges",
        MissingStatus::Unknown => "unknown",
        MissingStatus::Error => "error",
    };
    let ranges = result
        .ranges
        .iter()
        .map(range_json)
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"schema\":\"gts-replication-missing-v1\",\"status\":{},\"from_head\":{},\
         \"ranges\":[{}],\"scan_required\":{},\"detail\":{}}}\n",
        json_string(status),
        json_hex(&result.from_head),
        ranges,
        result.scan_required,
        result.detail.as_ref().map_or_else(
            || "null".to_string(),
            |error| json_string(&error.to_string())
        )
    )
}

/// Return the clean byte suffix that follows the frame identified by `frame_id`.
///
/// # Errors
///
/// Returns an error when the file is torn or otherwise not clean, or when no
/// valid frame carries `frame_id`.
pub fn resume_after<'a>(data: &'a [u8], frame_id: &[u8]) -> Result<&'a [u8], ReplicationError> {
    let inventory = inventory(data);
    if inventory.has_problems() {
        return Err(ReplicationError::Inventory(Box::new(
            inventory
                .problem()
                .expect("a problematic inventory has a finding"),
        )));
    }
    for segment in &inventory.segments {
        for frame in &segment.frames {
            if frame.valid && frame.id.as_slice() == frame_id {
                let start = usize::try_from(frame.end).map_err(|_| ReplicationError::Address {
                    field: "frame end",
                    actual: frame.end,
                })?;
                let end = usize::try_from(inventory.clean_end).map_err(|_| {
                    ReplicationError::Address {
                        field: "file end",
                        actual: inventory.clean_end,
                    }
                })?;
                return data.get(start..end).ok_or(ReplicationError::BufferRange {
                    start,
                    end,
                    length: data.len(),
                });
            }
        }
    }
    Err(ReplicationError::MissingFrame {
        frame: frame_id.to_vec(),
    })
}

/// Outcome category for a two-file replication [`diff`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffStatus {
    /// Local already matches remote through their common prefix; nothing to fetch.
    Current,
    /// Remote linearly extends local; `DiffResult::fetch` names the ranges that reconstruct it.
    Fetch,
    /// Local and remote disagree on content; remote is not a linear extension of local.
    Diverged,
    /// One or both inventories are not trustworthy enough to diff.
    Error,
}

impl thin_rust_error::StructuredError for DiffStatus {
    thin_rust_error::error_visit! {
        Current => "gts-diff-current" {},
        Fetch => "gts-diff-fetch" {},
        Diverged => "gts-diff-diverged" {},
        Error => "gts-diff-error" {},
    }
}

/// One remote byte range to retrieve in order to extend local toward remote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentFetch {
    /// Index of the segment in the *remote* inventory that this range covers.
    pub remote_index: u64,
    /// Byte range within the remote file to copy.
    pub range: ByteRange,
    /// Remote segment head, when known.
    pub head: Option<Vec<u8>>,
}

/// Result of comparing a local inventory against a remote inventory.
#[derive(Clone, Debug)]
pub struct DiffResult {
    /// High-level outcome category.
    pub status: DiffStatus,
    /// Remote byte ranges to fetch, ordered by `remote_index` (file order).
    pub fetch: Vec<SegmentFetch>,
    /// Byte offset in the *local* file where the fetched suffix is appended.
    ///
    /// `None` when the result cannot be spliced (`Diverged`/`Error`).
    pub splice_offset: Option<u64>,
    /// True when the fetch (if any) forms an unbroken extension of local.
    pub continuous: bool,
    /// Original native reason, set for `Diverged` and `Error`.
    pub detail: Option<ReplicationError>,
}

/// Index of the first frame at which `local_frames` stops being a prefix of
/// `remote_frames`, comparing frame identity only.
fn frames_id_mismatch(
    local_frames: &[FrameInventory],
    remote_frames: &[FrameInventory],
) -> Option<usize> {
    local_frames
        .iter()
        .zip(remote_frames.iter())
        .position(|(local, remote)| local.id != remote.id)
}

/// Whether `inventory` is problematic enough to refuse diffing.
///
/// A wholly empty byte stream (`inventory(&[])`) reports a fatal `EmptyFile`
/// diagnostic so other callers can flag "nothing decoded here" — but for a
/// two-file diff, a genuinely empty local or remote is a valid trivial
/// starting point (the empty-local "fetch everything" case), not a defect
/// worth erroring out on. Any other fatal, torn, or per-segment diagnostic
/// still refuses the diff.
fn is_diff_problem(inventory: &Inventory) -> bool {
    let trivially_empty =
        inventory.segments.is_empty() && inventory.item_count == 0 && inventory.torn.is_none();
    !trivially_empty && inventory.has_problems()
}

/// Compare `local` against `remote` and describe how to extend local to match it.
///
/// Continuity is judged primarily by segment-head *prefix* equality: GTS
/// segments are independently rooted, so a whole-segment append's first
/// frame chains onto its own segment header, not onto local's head. Frame
/// `prev` chaining is only consulted when the trailing segment itself is
/// being extended with more frames (a mid-segment cat-append).
pub fn diff(local: &Inventory, remote: &Inventory) -> DiffResult {
    let local_problem = is_diff_problem(local);
    let remote_problem = is_diff_problem(remote);
    if local_problem || remote_problem {
        return DiffResult {
            status: DiffStatus::Error,
            fetch: Vec::new(),
            splice_offset: None,
            continuous: false,
            detail: Some(ReplicationError::Inventories {
                local: local_problem.then(|| {
                    Box::new(
                        local
                            .problem()
                            .expect("a problematic local inventory has a finding"),
                    )
                }),
                remote: remote_problem.then(|| {
                    Box::new(
                        remote
                            .problem()
                            .expect("a problematic remote inventory has a finding"),
                    )
                }),
            }),
        };
    }

    // Largest k such that local.segments[..k] and remote.segments[..k] share
    // byte-identical, byte-aligned segments (matching heads at matching offsets).
    let limit = local.segments.len().min(remote.segments.len());
    let mut k = 0usize;
    for i in 0..limit {
        let local_segment = &local.segments[i];
        let remote_segment = &remote.segments[i];
        match (&local_segment.head, &remote_segment.head) {
            (Some(local_head), Some(remote_head)) if local_head == remote_head => {
                let aligned = local_segment.start == remote_segment.start
                    && local_segment.end - local_segment.start
                        == remote_segment.end - remote_segment.start;
                if aligned {
                    k += 1;
                } else {
                    return DiffResult {
                        status: DiffStatus::Diverged,
                        fetch: Vec::new(),
                        splice_offset: None,
                        continuous: false,
                        detail: Some(ReplicationError::Alignment {
                            segment: i,
                            local: ByteRange {
                                start: local_segment.start,
                                end: local_segment.end,
                            },
                            remote: ByteRange {
                                start: remote_segment.start,
                                end: remote_segment.end,
                            },
                        }),
                    };
                }
            }
            _ => break,
        }
    }

    if k == local.segments.len() && k == remote.segments.len() {
        return DiffResult {
            status: DiffStatus::Current,
            fetch: Vec::new(),
            splice_offset: Some(local.clean_end),
            continuous: true,
            detail: None,
        };
    }

    if k == local.segments.len() {
        // remote.segments.len() > k: remote appended one or more whole segments.
        let fetch: Vec<SegmentFetch> = remote.segments[k..]
            .iter()
            .map(|segment| SegmentFetch {
                remote_index: segment.index,
                range: ByteRange {
                    start: segment.start,
                    end: segment.end,
                },
                head: segment.head.clone(),
            })
            .collect();
        return DiffResult {
            status: DiffStatus::Fetch,
            fetch,
            splice_offset: Some(local.clean_end),
            continuous: true,
            detail: None,
        };
    }

    if k == remote.segments.len() {
        // remote.segments.len() < local.segments.len(): remote is behind local.
        return DiffResult {
            status: DiffStatus::Current,
            fetch: Vec::new(),
            splice_offset: Some(local.clean_end),
            continuous: true,
            detail: None,
        };
    }

    // k < local.segments.len() && k < remote.segments.len(): the segments at
    // index k disagree. The only continuous shape is a mid-segment
    // cat-append onto local's own last (and only divergent) segment.
    if local.segments.len() != k + 1 {
        return DiffResult {
            status: DiffStatus::Diverged,
            fetch: Vec::new(),
            splice_offset: None,
            continuous: false,
            detail: Some(ReplicationError::ExtraSegments {
                common: k,
                extra: local.segments.len() - (k + 1),
            }),
        };
    }

    let local_segment = &local.segments[k];
    let remote_segment = &remote.segments[k];
    let local_frames = &local_segment.frames;
    let remote_frames = &remote_segment.frames;

    // The overlap must match by content first: if this segment's head
    // differed at index k (that's how we got here), and the overlapping
    // frame ids are equal length and identical, the only remaining
    // possibility is that identical frame content sits under a differently
    // encoded header (a re-encoded mirror) — never a genuine linear
    // extension. Checking the id prefix before the length shortcut keeps a
    // same-length fork (equal frame counts, different content) from being
    // misread as "local already ahead".
    if let Some(mismatch) = frames_id_mismatch(local_frames, remote_frames) {
        return DiffResult {
            status: DiffStatus::Diverged,
            fetch: Vec::new(),
            splice_offset: None,
            continuous: false,
            detail: Some(ReplicationError::FrameMismatch {
                segment: k,
                frame: mismatch,
                local: local_frames[mismatch].id.clone(),
                remote: remote_frames[mismatch].id.clone(),
            }),
        };
    }

    if local_frames.len() >= remote_frames.len() {
        // Local already has at least as many frames in this segment and the
        // overlapping ids agree, so remote has nothing new here.
        return DiffResult {
            status: DiffStatus::Current,
            fetch: Vec::new(),
            splice_offset: Some(local.clean_end),
            continuous: true,
            detail: None,
        };
    }

    let first_new = &remote_frames[local_frames.len()];
    let chained = match local_frames.len().checked_sub(1) {
        Some(last_local_frame) => first_new
            .prev
            .as_deref()
            .is_some_and(|prev| find_frame(local, prev) == Some((k, last_local_frame))),
        None => first_new.prev.as_deref() == local_segment.head.as_deref(),
    };

    if first_new.valid && chained {
        DiffResult {
            status: DiffStatus::Fetch,
            fetch: vec![SegmentFetch {
                remote_index: remote_segment.index,
                range: ByteRange {
                    start: local.clean_end,
                    end: remote.clean_end,
                },
                head: remote_segment.head.clone(),
            }],
            splice_offset: Some(local.clean_end),
            continuous: true,
            detail: None,
        }
    } else {
        DiffResult {
            status: DiffStatus::Diverged,
            fetch: Vec::new(),
            splice_offset: None,
            continuous: false,
            detail: Some(ReplicationError::Extension {
                segment: k,
                valid: first_new.valid,
                previous: first_new.prev.clone(),
                expected: local_frames
                    .last()
                    .map(|frame| frame.id.clone())
                    .or_else(|| local_segment.head.clone()),
            }),
        }
    }
}

/// Reconstruct bytes by applying a [`diff`] result's fetch list onto `local_bytes`.
///
/// # Errors
///
/// Returns an error when `result.status` is [`DiffStatus::Diverged`] or
/// [`DiffStatus::Error`], when a fetch range falls outside `remote_bytes`,
/// or when the spliced (or unchanged) output is not itself a clean
/// inventory.
pub fn splice(
    local_bytes: &[u8],
    remote_bytes: &[u8],
    result: &DiffResult,
) -> Result<Vec<u8>, ReplicationError> {
    if matches!(result.status, DiffStatus::Diverged | DiffStatus::Error) {
        return Err(result
            .detail
            .clone()
            .unwrap_or_else(|| ReplicationError::Unspliceable {
                status: result.status.clone(),
            }));
    }

    if result.fetch.is_empty() {
        let rebuilt = inventory(local_bytes);
        if rebuilt.has_problems() {
            return Err(ReplicationError::Inventory(Box::new(
                rebuilt
                    .problem()
                    .expect("a problematic inventory has a finding"),
            )));
        }
        return Ok(local_bytes.to_vec());
    }

    let offset = result
        .splice_offset
        .ok_or(ReplicationError::MissingSpliceOffset)?;
    if offset > local_bytes.len() as u64 {
        return Err(ReplicationError::SpliceOffset {
            offset,
            length: local_bytes.len(),
        });
    }

    let offset = usize::try_from(offset).map_err(|_| ReplicationError::Address {
        field: "splice offset",
        actual: offset,
    })?;
    let mut out = local_bytes[..offset].to_vec();
    for fetch in &result.fetch {
        let start = fetch.range.start;
        let end = fetch.range.end;
        if start > end || end > remote_bytes.len() as u64 {
            return Err(ReplicationError::FetchRange {
                start,
                end,
                length: remote_bytes.len(),
            });
        }
        let start = usize::try_from(start).map_err(|_| ReplicationError::Address {
            field: "fetch start",
            actual: start,
        })?;
        let end = usize::try_from(end).map_err(|_| ReplicationError::Address {
            field: "fetch end",
            actual: end,
        })?;
        out.extend_from_slice(&remote_bytes[start..end]);
    }

    let rebuilt = inventory(&out);
    if rebuilt.has_problems() {
        return Err(ReplicationError::Inventory(Box::new(
            rebuilt
                .problem()
                .expect("a problematic inventory has a finding"),
        )));
    }
    Ok(out)
}

/// Render a [`diff`] result as `gts-replication-diff-v1` JSON.
pub fn diff_json(result: &DiffResult) -> String {
    let status = match result.status {
        DiffStatus::Current => "current",
        DiffStatus::Fetch => "fetch",
        DiffStatus::Diverged => "diverged",
        DiffStatus::Error => "error",
    };
    let fetch = result
        .fetch
        .iter()
        .map(|f| {
            format!(
                "{{\"remote_index\":{},\"range\":{},\"head\":{}}}",
                f.remote_index,
                range_json(&f.range),
                json_optional_hex(f.head.as_deref())
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"schema\":\"gts-replication-diff-v1\",\"status\":{},\"fetch\":[{}],\
         \"splice_offset\":{},\"continuous\":{},\"detail\":{}}}\n",
        json_string(status),
        fetch,
        result
            .splice_offset
            .map_or_else(|| "null".to_string(), |offset| offset.to_string()),
        result.continuous,
        result.detail.as_ref().map_or_else(
            || "null".to_string(),
            |error| json_string(&error.to_string())
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::Writer;

    /// The per-`char` escaper this module carried before it delegated to the
    /// shared law, kept verbatim as the oracle for [`json_string`].
    fn json_string_reference(text: &str) -> String {
        use std::fmt::Write as _;
        let mut out = String::from("\"");
        for ch in text.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_control() => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    #[test]
    fn json_string_matches_reference() {
        let cases = [
            "",
            "plain ascii text 0123456789 ~!@#$%^&*()_+-=[]{};':,./<>?",
            "\"\\\n\r\t",
            "\u{0}\u{1}\u{8}\u{c}\u{1f}\u{7f}",
            "\u{80}\u{85}\u{9f}\u{a0}\u{bf}\u{c0}",
            "caf\u{e9} \u{4e2d}\u{6587} \u{1f431} \u{2028}\u{2029}",
            "a diagnostic detail longer than one sixteen-byte chunk\u{7f}\u{85}\"end",
        ];
        for case in cases {
            assert_eq!(json_string(case), json_string_reference(case), "{case:?}");
        }
    }

    #[test]
    fn missing_returns_exact_tail_range() {
        let mut first = Writer::new("generic");
        let head = first.add_blob(b"a", None, None);
        let a = first.to_bytes();
        let mut second = Writer::new("generic");
        second.add_blob(b"b", None, None);
        let b = second.to_bytes();
        let mut data = a.clone();
        data.extend_from_slice(&b);
        let inv = inventory(&data);
        let result = missing(&inv, &head);
        assert_eq!(result.status, MissingStatus::Ranges);
        assert_eq!(
            result.ranges,
            vec![ByteRange {
                start: a.len() as u64,
                end: data.len() as u64
            }]
        );
    }
}
