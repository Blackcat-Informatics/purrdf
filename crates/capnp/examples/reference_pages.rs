// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Reproduce the independent SparqlData framing comparison.

use std::collections::BTreeMap;
use std::io::{self, BufReader, Write as _};
use std::path::Path;

#[path = "support/generated/sparrow_results_capnp.rs"]
#[allow(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::expl_impl_clone_on_copy,
    clippy::needless_pass_by_ref_mut,
    clippy::semicolon_if_nothing_returned,
    clippy::unnecessary_struct_initialization,
    clippy::use_self,
    clippy::used_underscore_binding,
    reason = "These are generated bindings for the independent reference schema."
)]
mod sparrow_results_capnp;

use sparrow_results_capnp as wire;

fn values(row: usize, distinct: bool) -> [String; 3] {
    let subject = format!("https://example.org/sensor/{row:02}");
    let predicate = if distinct {
        format!("https://example.org/observedStatus/{row:02}")
    } else {
        "https://example.org/observedStatus".to_owned()
    };
    let suffix = if distinct { row } else { row % 4 };
    let object = format!("https://example.org/status/{suffix:02}");
    [subject, predicate, object]
}

fn emit(count: usize, distinct: bool, shared: bool) -> io::Result<()> {
    let mut terms = Vec::new();
    let mut lookup = BTreeMap::new();
    let mut rows = Vec::new();
    for row in 0..count {
        rows.push(values(row, distinct).map(|value| {
            if shared && let Some(ordinal) = lookup.get(&value) {
                return *ordinal;
            }
            let ordinal = terms.len();
            if shared {
                lookup.insert(value.clone(), ordinal);
            }
            terms.push(value);
            ordinal
        }));
    }
    let mut out = io::stdout().lock();
    writeln!(out, "(form = graph, variables = [], terms = [")?;
    for (index, iri) in terms.iter().enumerate() {
        let delimiter = if index + 1 == terms.len() { "" } else { "," };
        writeln!(out, "  (iri = {iri:?}){delimiter}")?;
    }
    writeln!(out, "], items = [")?;
    for (index, [s, p, o]) in rows.into_iter().enumerate() {
        let delimiter = if index + 1 == count { "" } else { "," };
        writeln!(
            out,
            "  (graph = (auxiliary = false, quad = (subject = {s}, predicate = {p}, object = {o}))){delimiter}"
        )?;
    }
    writeln!(out, "])")
}

fn check(path: &Path, count: usize, distinct: bool) -> Result<usize, Box<dyn std::error::Error>> {
    let mut frame = BufReader::new(std::fs::File::open(path)?);
    let options = capnp::message::ReaderOptions {
        traversal_limit_in_words: Some(4096),
        nesting_limit: 16,
    };
    let frame = capnp::serialize::read_message(&mut frame, options)?;
    let root = frame.get_root::<wire::sparql_data::Reader<'_>>()?;
    let length = u32::try_from(count)?;
    assert_eq!(root.get_form()?, wire::SparqlForm::Graph);
    assert!(root.get_variables()?.is_empty());
    let terms = root.get_terms()?;
    let items = root.get_items()?;
    assert_eq!(items.len(), length);
    for (at, item) in items.into_iter().enumerate() {
        let wire::sparql_item::Which::Graph(item) = item.which()? else {
            return Err(io::Error::other("reference result is not a graph item").into());
        };
        let item = item?;
        assert!(!item.get_auxiliary());
        let wire::sparql_graph_item::Which::Quad(quad) = item.which()? else {
            return Err(io::Error::other("reference item is not an asserted quad").into());
        };
        let quad = quad?;
        assert!(matches!(
            quad.get_graph()?.which()?,
            wire::optional_rdf_term::Which::Unbound(())
        ));
        let refs = [quad.get_subject(), quad.get_predicate(), quad.get_object()];
        for (id, expected) in refs.into_iter().zip(values(at, distinct)) {
            let term = terms
                .try_get(id)
                .ok_or_else(|| io::Error::other("reference term is outside the table"))?;
            let wire::rdf_term_node::Which::Iri(iri) = term.which()? else {
                return Err(io::Error::other("reference fixture expected an IRI").into());
            };
            assert_eq!(iri?.to_str()?, expected);
        }
    }
    Ok(terms.len() as usize)
}

fn compare(
    count: usize,
    distinct: bool,
    occurrence: &Path,
    shared: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let occurrence_entries = check(occurrence, count, distinct)?;
    let shared_entries = check(shared, count, distinct)?;
    let occurrence_bytes = occurrence.metadata()?.len();
    let shared_bytes = shared.metadata()?.len();
    let expected = match (count, distinct) {
        (1, false) => Some((3, 3, 272, 272)),
        (32, false) => Some((96, 37, 6720, 3640)),
        (32, true) => Some((96, 96, 6720, 6720)),
        _ => None,
    };
    if let Some(expected) = expected {
        assert_eq!(
            (
                occurrence_entries,
                shared_entries,
                occurrence_bytes,
                shared_bytes
            ),
            expected
        );
    }
    writeln!(
        io::stdout().lock(),
        "{count},{distinct},{occurrence_entries},{shared_entries},{occurrence_bytes},{shared_bytes}"
    )?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [command, count, distinct, layout] if command == "emit" => {
            let shared = match layout.as_str() {
                "occurrence" => false,
                "shared" => true,
                _ => return Err(io::Error::other("choose occurrence or shared").into()),
            };
            emit(count.parse()?, distinct.parse()?, shared)?;
        }
        [command, count, distinct, occurrence, shared] if command == "compare" => {
            compare(
                count.parse()?,
                distinct.parse()?,
                Path::new(occurrence),
                Path::new(shared),
            )?;
        }
        _ => {
            return Err(io::Error::other(
                "use emit COUNT DISTINCT LAYOUT or compare COUNT DISTINCT OCCURRENCE SHARED",
            )
            .into());
        }
    }
    Ok(())
}
