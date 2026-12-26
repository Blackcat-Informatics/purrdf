// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The bytes a coverage relation holds once built, against the bytes the
//! planning pass counted for it before it was built.
//!
//! A limit is only a bound if the relation a request is admitted to build
//! never holds more than the count. This measures the retained bytes of the
//! built surface in every form, on the generated ontology the allocation bench
//! uses, with and without a datatype range on every property.

#[path = "../tests/support/coverage_corpus.rs"]
mod coverage_corpus;

use coverage_corpus::Corpus;
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

use crate::schema_surface::{CoverageForm, build_form};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn assert_relation_within_count(corpus: &Corpus, label: &str) {
    let fixture = corpus.fixture();
    let request = fixture.request();
    for form in [
        CoverageForm::Relation,
        CoverageForm::Sparse,
        CoverageForm::Dense,
    ] {
        let window = CurrentThreadWindow::open();
        let surface = build_form(&request, form).expect("unbounded build");
        let retained = window.close().retained_bytes;
        let required = surface.relation.required;
        assert!(
            i64::try_from(required).is_ok_and(|required| retained <= required),
            "{label} {form:?}: the built relation retains {retained} bytes, the count was {required}"
        );
        drop(surface);
    }
}

/// The count made before the build is a bound on what the build retains, in
/// every form, at each scale of the bench ontology.
#[test]
fn built_relation_retains_no_more_than_the_planned_count() {
    for divisor in [8, 4, 2] {
        assert_relation_within_count(&Corpus::scaled(divisor), &format!("1/{divisor}"));
    }
}

/// Where every property carries a datatype range, each cell's definition holds
/// a datatype set, and a non-empty set allocates a node whatever its size; the
/// count covers it.
#[test]
fn datatype_ranged_relation_retains_no_more_than_the_planned_count() {
    for divisor in [8, 4] {
        let corpus = Corpus {
            datatype_range: true,
            ..Corpus::scaled(divisor)
        };
        assert_relation_within_count(&corpus, &format!("datatype 1/{divisor}"));
    }
}
