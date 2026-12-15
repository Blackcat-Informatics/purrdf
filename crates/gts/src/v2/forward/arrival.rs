// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::v2::FrameType;

/// An arrival item category in GTS registry order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum ArrivalKind {
    /// Local dictionary definition.
    Term = 1,
    /// Written RDF row.
    Row = 2,
    /// Transport-reference binding.
    Binding = 3,
    /// Suppression entry.
    Suppression = 4,
    /// Blob, recipe, external or value declaration.
    Declaration = 5,
    /// Verified chunk or blob unit.
    Unit = 6,
    /// An index claim deferred by forward access.
    IndexClaim = 7,
    /// Effective identifier of an ordinary frame.
    Frame = 8,
}

/// The status of the item when delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum ArrivalStatus {
    /// Admitted by the frame and its preceding state.
    Folded = 1,
    /// Held because a referenced term was unavailable.
    Held = 2,
    /// Excluded by a position or dependency rule.
    Dropped = 3,
    /// An unreadable dictionary definition.
    Unreadable = 4,
    /// An admitted item that refers to a declared value.
    ByReference = 5,
    /// An index claim without a forward comparison.
    Unverified = 6,
}

/// A later change that may affect an earlier arrival's interpretation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum OpenKind {
    /// An unnamed foreign blank pair may acquire a name.
    Name = 1,
    /// A reference may acquire its target.
    Referent = 2,
    /// A suppression entry may hide this item.
    Hiding = 3,
    /// A matching annotation may increase this row's count.
    Count = 4,
    /// A later row may use this graph.
    EmptyGraph = 5,
    /// A later declaration may extend this blob entry.
    BlobEntry = 6,
}

/// The future changes allowed for an item that has already been delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ArrivalFinality {
    /// The item is settled at this position.
    Settled,
    /// These later changes remain possible, in registry order.
    Open(&'static [OpenKind]),
}

/// Position and admission state of an immutable forward arrival.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Arrival {
    /// Item category.
    pub kind: ArrivalKind,
    /// Segment ordinal, counted from the first segment the stream reads; see
    /// [`Stream::starting_at`](crate::v2::forward::Stream::starting_at).
    pub segment: u64,
    /// Item position within the segment.
    pub position: u64,
    /// Zero-based index within the frame or the code of an index claim.
    pub index: u64,
    /// Admission state of the value.
    pub status: ArrivalStatus,
    /// Changes still possible after delivery.
    pub finality: ArrivalFinality,
}

pub(super) const fn finality(
    kind: ArrivalKind,
    status: ArrivalStatus,
    source: FrameType,
    foreign_blank: bool,
) -> ArrivalFinality {
    use ArrivalFinality::{Open, Settled};
    use OpenKind::{BlobEntry, Count, EmptyGraph, Hiding, Name, Referent};

    if !matches!(status, ArrivalStatus::Folded | ArrivalStatus::ByReference) {
        return Settled;
    }
    match kind {
        ArrivalKind::Row => match source {
            FrameType::Annotations => Open(&[Hiding, Count]),
            FrameType::EmptyGraphs => Open(&[Hiding, EmptyGraph]),
            _ => Open(&[Hiding]),
        },
        ArrivalKind::Binding if foreign_blank => Open(&[Name, Referent, Hiding]),
        ArrivalKind::Binding => Open(&[Referent, Hiding]),
        ArrivalKind::Suppression if foreign_blank => Open(&[Name]),
        ArrivalKind::Declaration
            if matches!(
                source,
                FrameType::Blob | FrameType::External | FrameType::Recipe
            ) =>
        {
            Open(&[Hiding, BlobEntry])
        }
        _ => Settled,
    }
}
