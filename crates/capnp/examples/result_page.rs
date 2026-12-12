// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A native SELECT result outlives its sources only as an unpacked page.

use capnp::message::Builder;
use purrdf_capnp::{
    Limits, OwnedPagePayload, PageCompletion, Unpacked, write_retained_select_page,
};
use purrdf_core::ir::{RdfDatasetBuilder, TermValue};
use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let limits = Limits::default();
    let frame = {
        let engine = NativeSparqlEngine::new();
        let dataset = RdfDatasetBuilder::new().freeze()?;
        let query = engine.prepare_query(
            "SELECT ?value ?absent WHERE { VALUES (?value ?absent) { (<https://example.org/value> UNDEF) } }",
            None,
        )?;
        let source = engine.query_prepared_fallible_view(
            dataset.as_ref(),
            &query,
            &[],
            &QueryOptions::EMPTY,
        )?;
        let mut message = Builder::new_default();
        write_retained_select_page(
            &source.result,
            0..1,
            None,
            0,
            PageCompletion::Complete,
            &mut message.init_root(),
            limits,
        )?;
        capnp::serialize::write_message_to_words(&message)
    };
    let recovered = {
        let reader = Unpacked::open(&frame, limits)?;
        reader.page()?.materialize(limits)?
    };
    let OwnedPagePayload::Select(result) = recovered.payload() else {
        return Err(std::io::Error::other("expected SELECT").into());
    };
    assert_eq!(result.variables(), ["value", "absent"]);
    let mut rows = result.rows();
    let row = rows.next().expect("one solution");
    let expected = TermValue::Iri("https://example.org/value".into());
    assert_eq!(
        recovered.terms().term_value(row[0].expect("bound cell")),
        expected
    );
    assert!(row[1].is_none() && rows.next().is_none());
    assert_eq!(recovered.completion(), PageCompletion::Complete);
    if let Some(path) = std::env::args_os().nth(1) {
        std::fs::write(path, frame)?;
    }
    Ok(())
}
