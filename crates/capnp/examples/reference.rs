// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Read a reference-tool fixture and write a checked framed message to stdout.

use purrdf_capnp::{Document, Error, Limits, import_datasets, write_dataset};
use purrdf_core::{RdfDataset, datatype::XSD_INTEGER, ir::TermRef};

fn import(bytes: &[u8]) -> Result<RdfDataset, Error> {
    let limits = Limits::default();
    if bytes.len() > limits.bytes {
        return Err(Error::Limit {
            dimension: purrdf_capnp::Dimension::Bytes,
            used: bytes.len(),
            limit: limits.bytes,
        });
    }
    let mut cursor = std::io::Cursor::new(bytes);
    let message = capnp::serialize::read_message(&mut cursor, limits.reader_options())?;
    if cursor.position() != u64::try_from(bytes.len()).map_err(|_| Error::Overflow)? {
        return Err(Error::TrailingData);
    }
    import_datasets(
        [Document::from_reader(message.get_root()?, limits)?],
        limits,
    )
}

fn verify(dataset: &RdfDataset) {
    let subject = dataset
        .term_id_by_iri("https://example.org/subject")
        .unwrap();
    let predicate = dataset
        .term_id_by_iri("https://example.org/predicate")
        .unwrap();
    let graph = dataset.term_id_by_iri("https://example.org/graph").unwrap();
    let empty = dataset
        .term_id_by_iri("https://example.org/unoccupied")
        .unwrap();
    let object = dataset
        .term_id_by_literal("007", XSD_INTEGER, None, None)
        .unwrap();
    let target = dataset
        .term_id_by_triple(subject, predicate, object)
        .unwrap();
    let asserted = dataset.quads().next().unwrap();
    assert_eq!(
        (asserted.s, asserted.p, asserted.o, asserted.g),
        (subject, predicate, object, None)
    );
    assert_eq!(dataset.quad_count(), 1);
    let reifier = dataset.reifier_quads().next().unwrap();
    let annotation = dataset.annotation_quads().next().unwrap();
    assert!(matches!(
        dataset.resolve(reifier.s),
        TermRef::Blank {
            label: "reifier",
            ..
        }
    ));
    assert_eq!((reifier.o, reifier.g), (target, Some(graph)));
    assert_eq!(
        (annotation.s, annotation.p, annotation.o, annotation.g),
        (reifier.s, predicate, object, Some(graph))
    );
    assert_eq!(dataset.reifier_quads().count(), 1);
    assert_eq!(dataset.annotation_quads().count(), 1);
    assert_eq!(dataset.named_graphs().count(), 2);
    assert!(dataset.named_graphs().any(|id| id == empty));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dataset = if let Some(path) = std::env::args_os().nth(1) {
        import(&std::fs::read(path)?)?
    } else {
        import(include_bytes!("../schema/fixtures/reference.bin"))?
    };
    verify(&dataset);
    let mut message = capnp::message::Builder::new_default();
    write_dataset(&dataset, &mut message.init_root(), Limits::default())?;
    capnp::serialize::write_message(std::io::stdout().lock(), &message)?;
    Ok(())
}
