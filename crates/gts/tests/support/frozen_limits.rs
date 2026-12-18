// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The read limits under which the frozen vectors are judged: the default
//! limits with an unbounded labelling and cryptographic work budget.

use purrdf_gts::v2::{ReadLimits, ReadWork};

pub(crate) fn frozen_limits() -> ReadLimits {
    let mut limits = ReadLimits::default();
    limits.work = ReadWork {
        labelling_units: u64::MAX,
        cryptographic_units: u64::MAX,
    };
    limits
}
