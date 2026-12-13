// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The profile the integration tests share.

use purrdf_org::{Limits, Profile};

/// A profile over an example namespace with three task words and roomy limits.
pub(crate) fn profile() -> Profile<'static> {
    let limits = Limits {
        bytes: 65536,
        nodes: 4096,
        depth: 512,
    };
    Profile::new(
        "https://example.org/org#",
        &["TODO", "NEXT", "DONE"],
        limits,
    )
    .expect("profile")
}
