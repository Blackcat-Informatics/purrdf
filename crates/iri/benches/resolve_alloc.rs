// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Measure one scoped reference at a time with the result still live.

#[path = "support/references.rs"]
mod references;

use purrdf_iri::{BaseIri, BaseOrigin, BaseScope};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn main() {
    let base = BaseIri::parse(references::BASE).expect("valid base");
    let target = purrdf_iri::parse(references::TARGET).expect("valid target");
    let window = CurrentThreadWindow::open();
    let relative = base.relativize(&target).expect("same authority");
    let measurement = window.close();
    assert_eq!(relative, references::RELATIVE);
    println!("relativize result_bytes={} {measurement:?}", relative.len());

    let scope = BaseScope::rooted(base, BaseOrigin::Caller);
    for &(name, reference, expected) in references::CASES {
        let window = CurrentThreadWindow::open();
        let iri = scope.resolve(reference).expect("valid reference");
        let measurement = window.close();
        assert_eq!(iri.as_str(), expected);
        println!("{name} result_bytes={} {measurement:?}", iri.as_str().len());
    }
}
