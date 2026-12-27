// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Allocation counts for RIF materialization over a source and one copying rule.

use purrdf_core::{RdfDatasetBuilder, TermValue};
use purrdf_entail::{Atom, RifTerm, Rule, RuleSet, materialize_rif};
use purrdf_testkit::bench::counter::{CountRows, CountWindow, run_prepared_count_rows};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const SOURCE: &str = "https://example.org/source";
const DERIVED: &str = "https://example.org/derived";

fn run(_: &str, rows: usize, measure: &CountWindow<'_>) -> (u64, String) {
    let mut builder = RdfDatasetBuilder::new();
    let p = builder.intern_iri(SOURCE).expect("source predicate");
    let o = builder
        .intern_iri("https://example.org/object")
        .expect("object");
    for index in 0..rows {
        let s = builder
            .intern_iri(&format!("https://example.org/subject/{index}"))
            .expect("subject");
        builder.push_quad(s, p, o, None).expect("source fact");
    }
    let source = builder.freeze().expect("source dataset");
    let atom = |predicate| Atom {
        s: RifTerm::Var("s".to_owned()),
        p: RifTerm::Const(TermValue::iri(predicate)),
        o: RifTerm::Var("o".to_owned()),
    };
    let mut rules = RuleSet::default();
    rules.push_rule(Rule {
        body: vec![atom(SOURCE)],
        head: vec![atom(DERIVED)],
    });
    let mut closure = None;
    let report = measure(Box::new(|| {
        let (dataset, _) = materialize_rif(&source, &rules).expect("RIF closure");
        let count = dataset.quad_count();
        assert_eq!(count, rows * 2);
        closure = Some(dataset);
        count as u64
    }));
    assert!(closure.is_some(), "the window ran materialization");
    report
}

fn main() {
    let spec = CountRows {
        bench: "rif_materialization",
        rows: &["copy_predicate"],
        size: ("PURRDF_RIF_BENCH_ROWS", 4096),
        samples: "PURRDF_RIF_BENCH_SAMPLES",
    };
    run_prepared_count_rows(&spec, &run, &|work| {
        let window = CurrentThreadWindow::open();
        let witness = work();
        (witness, window.close().to_string())
    });
}
