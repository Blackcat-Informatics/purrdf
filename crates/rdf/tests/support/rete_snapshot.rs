// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::snapshot_fidelity;
use purrdf_gts::v2::snapshot::{ProjectionVariant, SnapshotProjection};

/// Select a visible registry 3 projection and its source file digest by corpus path suffix.
pub(super) fn published(file: &str) -> (SnapshotProjection, [u8; 32]) {
    let cases = snapshot_fidelity::cases("cases.json");
    let case = cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["input_file"].as_str().unwrap().ends_with(file))
        .unwrap();
    snapshot_fidelity::project(case, ProjectionVariant::Visible)
}
