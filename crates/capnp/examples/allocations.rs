// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Allocation evidence for each ownership boundary on the same fixtures.

use std::hint::black_box;
use std::io::Write as _;

use purrdf_capnp::{
    Limits, Payload, Unpacked, import_datasets, import_term, write_dataset, write_term,
};
use purrdf_core::RdfLiteral;
use purrdf_core::ir::{RdfDataset, RdfDatasetBuilder, TermId};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow, Measurement};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn one_iri() -> (impl AsRef<RdfDataset>, Option<TermId>) {
    let mut builder = RdfDatasetBuilder::default();
    let iri = builder.intern_iri("https://example.org/one").unwrap();
    (builder.freeze().unwrap(), Some(iri))
}

fn repeated(depth: usize) -> (impl AsRef<RdfDataset>, Option<TermId>) {
    let mut builder = RdfDatasetBuilder::default();
    let predicate = builder.intern_iri("https://example.org/repeated").unwrap();
    let subject = builder.intern_iri("https://example.org/shared").unwrap();
    let mut object = builder
        .intern_literal(RdfLiteral::simple("the shared value"))
        .unwrap();
    for _ in 0..depth {
        object = builder.intern_triple(subject, predicate, object).unwrap();
    }
    for index in 0..32 {
        let subject = builder
            .intern_iri(&format!("https://example.org/item/{index}"))
            .unwrap();
        builder.push_quad(subject, predicate, object, None).unwrap();
    }
    (builder.freeze().unwrap(), None)
}

fn emit(
    dataset: &RdfDataset,
    root: Option<TermId>,
    mut target: purrdf_capnp::rdf_capnp::message::Builder<'_>,
) -> Result<(), purrdf_capnp::WriteError> {
    if let Some(root) = root {
        write_term(dataset, root, &mut target, Limits::default())?;
    } else {
        write_dataset(dataset, &mut target, Limits::default())?;
    }
    Ok(())
}

fn report(fixture: &str, phase: &str, bytes: usize, measured: Measurement) -> std::io::Result<()> {
    writeln!(
        std::io::stdout().lock(),
        "{fixture},{phase},{bytes},{},{},{},{}",
        measured.allocations,
        measured.requested_bytes,
        measured.peak_working_bytes,
        measured.retained_bytes,
    )
}

fn measure(
    fixture: &str,
    dataset: &RdfDataset,
    root: Option<TermId>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut message = capnp::message::Builder::new(
        capnp::message::HeapAllocator::new().first_segment_words(16_384),
    );
    let target = message.init_root();
    let window = CurrentThreadWindow::open();
    emit(dataset, root, target)?;
    let writing = window.close();
    let bytes = capnp::serialize::write_message_to_words(&message);
    let incoming = Unpacked::open(&bytes, Limits::default())?;
    let document = incoming.document()?;
    let table = document.terms();
    let window = CurrentThreadWindow::open();
    for raw in 1..=table.len() {
        let id = purrdf_capnp::WireRef::new(raw).unwrap();
        black_box(table.term(id)?);
    }
    let borrowed = window.close();
    let window = CurrentThreadWindow::open();
    let owned = match document.payload() {
        Payload::Term(_) => {
            let value = import_term(document, Limits::default())?;
            let result = window.close();
            black_box(&value);
            result
        }
        Payload::Dataset => {
            let value = import_datasets([document], Limits::default())?;
            let result = window.close();
            black_box(&value);
            result
        }
    };
    report(fixture, "borrowed", bytes.len(), borrowed)?;
    report(fixture, "owned", bytes.len(), owned)?;
    report(fixture, "direct", bytes.len(), writing)?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    writeln!(
        std::io::stdout().lock(),
        "fixture,phase,frame_bytes,allocations,requested_bytes,peak_working_bytes,retained_bytes"
    )?;
    let (single, root) = one_iri();
    measure("inline-iri", single.as_ref(), root)?;
    let (flat, root) = repeated(0);
    measure("repeated", flat.as_ref(), root)?;
    let (nested, root) = repeated(5);
    measure("nested-triples", nested.as_ref(), root)?;
    Ok(())
}
