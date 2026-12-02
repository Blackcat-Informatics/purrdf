// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native snapshot frames and bounded publication discovery.

mod catalog;
pub(in crate::v2) use catalog::{LOCATOR_POSITION, ObservedClose, linked_payload};
mod object;
pub use object::{DeclaredSnapshot, SnapshotMember, SnapshotOccurrence, SnapshotStorage};
pub use transport::SnapshotRangeInput;
pub(super) mod transport;
mod writer;
pub use catalog::{
    BootstrapRead, ProjectionVariant, SnapshotBinding, SnapshotCatalog, SnapshotSelection,
    SnapshotSelector,
};
pub use transport::{
    SnapshotBlock, SnapshotBounds, SnapshotError, SnapshotLocation, SnapshotReader, SnapshotRole,
    SnapshotTraffic,
};
pub use writer::{SnapshotOffer, SnapshotWriter};
