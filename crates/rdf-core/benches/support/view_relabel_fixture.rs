// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The delta over a large base that the view relabelling timing and allocation
//! benches share: a base of ground rows and an anchored blank-node chain, and a
//! delta that removes a base row and adds a few rows.

use std::sync::Arc;

use purrdf_core::TermValue;
use purrdf_core::term_fixture::iri;
use purrdf_core::{
    BlankScope, DatasetMut, MutableDataset, QuadValues, RdfDataset, RdfDatasetBuilder,
};

pub(super) const GROUND_ROWS: usize = 4096;
pub(super) const CHAIN_BLANKS: usize = 512;
pub(super) const DELTA_ROWS: usize = 32;

pub(super) fn base() -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("http://example.org/p").unwrap();
    let q = b.intern_iri("http://example.org/q").unwrap();
    for row in 0..GROUND_ROWS {
        let s = b.intern_iri(&format!("http://example.org/s{row}")).unwrap();
        let o = b
            .intern_iri(&format!("http://example.org/o{}", row % 97))
            .unwrap();
        b.push_quad(s, p, o, None).unwrap();
    }
    let anchor = b.intern_iri("http://example.org/anchor").unwrap();
    let mut previous = b.intern_blank("c0", BlankScope::DEFAULT).unwrap();
    b.push_quad(anchor, q, previous, None).unwrap();
    for index in 1..CHAIN_BLANKS {
        let next = b
            .intern_blank(&format!("c{index}"), BlankScope::DEFAULT)
            .unwrap();
        b.push_quad(previous, q, next, None).unwrap();
        previous = next;
    }
    b.freeze().unwrap()
}

pub(super) fn delta(base: &Arc<RdfDataset>) -> MutableDataset {
    let mut delta = MutableDataset::new(base.clone());
    assert!(delta.remove(&QuadValues::triple(iri("s0"), iri("p"), iri("o0"))));
    for row in 0..DELTA_ROWS {
        delta
            .insert(QuadValues::triple(
                iri(&format!("added{row}")),
                iri("p"),
                TermValue::Blank {
                    label: format!("d{row}"),
                    scope: BlankScope::DEFAULT,
                },
            ))
            .unwrap();
    }
    delta
}
