// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Incremental GTS generation 2 input, arrival events, and result updates.
//!
//! Feed consecutive bytes to [`Stream`]. Keep settled [`Event::Fold`] records
//! (one per segment and position; apply an [`Event::FoldReplaced`] to the held
//! record of its key without counting it)
//! and arrivals separate from temporary [`FrameFoldChange`] records. A temporary
//! record can be withdrawn when the same frame settles or when reading resumes
//! after an observed end. Use one [`ResultCursor`] per result consumer and copy
//! any callback-borrowed data that must outlive the callback.

//! # Example
//!
//! ```
//! use purrdf_gts::v2::{FileEnd, ReadCapacity, SegmentWriter};
//! use purrdf_gts::v2::forward::{BlobRecord, Event, PointChange, ResultCursor, Stream, Value};
//!
//! let mut writer = SegmentWriter::new(Vec::new())?;
//! writer.add_blob(b"example", None)?;
//! writer.add_commit()?;
//! let bytes = writer.into_inner();
//! let mut stream = Stream::new(ReadCapacity::default());
//! let mut units = 0;
//! for chunk in bytes.chunks(17) {
//!     stream.feed(chunk, |event| {
//!         if let Event::Arrival(_, Value::Blob(BlobRecord::Unit { bytes, .. })) = event {
//!             assert_eq!(bytes, b"example");
//!             units += 1;
//!         }
//!     })?;
//! }
//! let mut cursor = ResultCursor::default();
//! let end = stream.result_delta(true, &mut cursor, |_| {})?;
//! assert!(end.iter().any(|change| change == PointChange::FileEnd(FileEnd::AtValidCommit)));
//! assert_eq!(units, 1);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub use crate::v2::parity::forward::UnprotectedTail;
pub use crate::v2::read::ForwardSegmentReport;
pub use crate::v2::read::blob::forward::{RecipeEntries, RecipeReplayError, Record as BlobRecord};
pub use crate::v2::references::{Leaf, LeafNode};

pub use arrival::{Arrival, ArrivalFinality, ArrivalKind, ArrivalStatus, OpenKind};
pub use blob_archive::{BlobArchiveError, read_committed_blob};
pub use content::{ContentChecks, Value};
pub use dictionary::{ResolvedTerm, TermValue};
pub use frame_at::{FrameAtError, FrameDictionary, FrameRead, read_frame_at, read_frame_at_with};
pub use index::{Claim, PrefixClaim};
pub use opener::{OpenerState, SegmentOpener};
pub use payload::DirectOnlyRefusal;
pub use result::{
    ContentFinding, FrameChecks, FrameFindings, FrameFold, FrameFoldChange, FrameFoldResult,
    ItemFinding, ItemFindingChange, OpaqueReason, OpenerChange, PayloadVerdict, PointChange,
    PointChanges, RecoveryFinding, ResultCursor, SegmentProgress, SegmentProgressChange,
    SegmentRecoveryRefusal, UncommittedFrameTail,
};
pub use rows::{EncodedRow, RowValue, TypedRow};
pub use secure::{ForwardObservation, ForwardReadResult, SecureStream};
pub use session::{Event, Resynchronization, Stream, Tail};
pub use storage::Finding as StorageFinding;
pub use walk::{
    ClosingKind, ClosingSpan, FrameSpan, SegmentSpan, Verification, WalkEnd, WalkError,
    walk_structure,
};

/// Numbered profile checks available in a forward read.
pub const PROFILE_CAPABILITIES: &[crate::v2::ProfileCapability] =
    &[crate::v2::profile::STREAM_CAPABILITY];

mod arrival;
mod blob_archive;
mod chain;
mod content;
mod dictionary;
mod frame_at;
pub(super) mod index;
mod offsets;
mod opener;
mod payload;
mod prefix;
mod recovery;
mod result;
mod rows;
mod sealing;
pub use sealing::{SealFinding, SealNotice};
mod secure;
pub(super) mod selection;
mod session;
mod storage;
mod walk;
mod wire;
mod work;
