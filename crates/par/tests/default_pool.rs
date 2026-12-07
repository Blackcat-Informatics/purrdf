// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The default pool is process-wide, so its configuration is tested in a binary of its own:
//! it can be configured once, and a second configuration is refused without disturbing the
//! first.

#![cfg(not(target_arch = "wasm32"))]

use purrdf_par::{Pool, PoolError};

#[test]
fn the_default_pool_is_configured_once_and_a_second_configuration_is_refused() {
    // Valid: the first configuration is accepted and is the one parallel work then uses.
    Pool::builder()
        .threads(3)
        .build_default()
        .expect("the default pool is not started yet");
    assert_eq!(purrdf_par::current_num_threads(), 3);
    let doubled = purrdf_par::map(&[1_u32, 2, 3, 4], |&x| x * 2);
    assert_eq!(doubled, vec![2, 4, 6, 8]);

    // Invalid: a second configuration is refused, and the first stays in force.
    let refused = Pool::builder().threads(5).build_default();
    assert!(
        matches!(refused, Err(PoolError::DefaultAlreadyStarted)),
        "a second build_default must be refused, got {refused:?}"
    );
    assert_eq!(purrdf_par::current_num_threads(), 3);
}
