// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The one named-graph refusal vocabulary every host shares.
//!
//! Turtle, N-Triples and RDF/XML have no named-graph construct, and the single-graph
//! serializers DROP every graph-scoped row rather than folding it into the default
//! graph (see [`loss`](crate::loss)'s `named-graph-dropped` contract note). Whenever a
//! host is handed a graph-carrying result and a single-graph target it must say so
//! instead of emitting a well-formed document that silently omits what was asked for.
//!
//! The CLI, the Python extension and the wasm binding all raise that refusal, each in
//! its own error type and each naming its own format spelling. Everything else about
//! the message — which graphs, in what order, how many are listed, and the sentence
//! itself — lives here exactly once, so three hosts cannot drift into three different
//! accounts of the same behaviour.

use crate::{RdfDiagnostic, TermValue};
use purrdf_lex::allocation::{Memory, Resident, StorageError};

use crate::dataset_view::DatasetView;
use crate::term_writer::write_term_value_with_memory;

/// How many graph names a refusal spells out individually before it summarises the
/// rest as a count.
///
/// A `CONSTRUCT` template can name a graph per statement — and with a graph VARIABLE
/// one template writes as many graphs as the `WHERE` has distinct bindings — so the
/// name list is unbounded in principle. Eight is enough to identify the mistake in
/// every hand-written query and short enough that the message stays a message; the
/// tail is reported as "and N more" rather than truncated silently, so the count is
/// always exact even when the list is not complete.
pub const NAMED_GRAPH_SAMPLE_LIMIT: usize = 8;

fn graph_slots<D: DatasetView>(view: &D) -> impl Iterator<Item = D::Id> + '_ {
    view.quads()
        .map(|q| q.g)
        .chain(view.reifier_quads().map(|q| q.g))
        .chain(view.annotation_quads().map(|q| q.g))
        .flatten()
}

/// Whether a frozen result has a named graph on a base statement, reifier or annotation.
#[must_use]
pub fn has_named_graphs(dataset: &crate::RdfDataset) -> bool {
    graph_slots(dataset).next().is_some()
}

/// Every distinct non-default graph term and its N-Triples spelling, in lexical
/// order. Includes graphs carried only by reifiers or annotations.
///
/// # Errors
/// Returns the original provider, term lookup or storage refusal.
pub fn distinct_graph_names<D: DatasetView<ReadError: purrdf_hash::error::StructuredError>>(
    view: &D,
) -> Result<Vec<(String, TermValue)>, RdfDiagnostic> {
    view.checked_read(|view| {
        let mut seen = crate::FastSet::default();
        let mut names = Vec::new();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        for id in graph_slots(view) {
            if seen.contains(&id) {
                continue;
            }
            seen.try_reserve(1)
                .map_err(|_| StorageError::AllocationFailed)?;
            seen.insert(id);
            let term = view.term_value_with_memory(
                id,
                &mut memory,
                |error| {
                    RdfDiagnostic::from_native_error(
                        "named-graph-lookup",
                        "the graph name could not be resolved",
                        error,
                    )
                    .unwrap_or_else(RdfDiagnostic::from)
                },
                |error, _| RdfDiagnostic::from(error),
            )?;
            let mut text = String::new();
            let mut emitted = Ok(());
            memory.append_text(&mut text, |out| {
                emitted = write_term_value_with_memory(&term, out, &mut Memory::new(&mut Resident));
            })?;
            emitted?;
            memory.push(&mut names, (text, term))?;
        }
        names.sort_unstable();
        names.dedup();
        Ok(names)
    })
    .map_err(|error| {
        RdfDiagnostic::from_native_error(
            "named-graph-read",
            "the named graphs could not be read",
            error,
        )
        .unwrap_or_else(RdfDiagnostic::from)
    })?
}

/// A single-graph syntax would omit statements. Inspection reports every
/// graph name, including those beyond the human-readable sample.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedGraphRefusal<T = TermValue> {
    names: Vec<(String, T)>,
    target: std::borrow::Cow<'static, str>,
    remedy: &'static str,
}

impl<T> NamedGraphRefusal<T> {
    /// Keep distinct sorted (N-Triples spelling, original term) pairs, the requested
    /// format and the host's advice. An empty name list needs no refusal.
    #[must_use]
    pub fn for_names(
        names: Vec<(String, T)>,
        target: impl Into<std::borrow::Cow<'static, str>>,
        remedy: &'static str,
    ) -> Option<Self> {
        (!names.is_empty()).then(|| Self {
            names,
            target: target.into(),
            remedy,
        })
    }
}

impl<T> std::fmt::Display for NamedGraphRefusal<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write_refusal(
            f,
            self.names.iter().map(|(name, _)| name.as_str()),
            &self.target,
            self.remedy,
        )
    }
}

impl<T: std::fmt::Debug> std::error::Error for NamedGraphRefusal<T> {}

impl<T: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError
    for NamedGraphRefusal<T>
{
    purrdf_hash::error_visit! {
        @record self {names,target,remedy} => "named-graph-refusal" {
            "names" => List(self.names.iter().map(|(_,term)|purrdf_hash::error::ErrorValue::Term(term))),
            "spellings"=>List(self.names.iter().map(|(name,_)|purrdf_hash::error::ErrorValue::Text(name))),
            "count" => Unsigned(self.names.len() as u128),
            "target" => Text(&self.target),
            "remedy" => Text(self.remedy),
        }
    }
}

/// The refusal sentence a host raises when a graph-carrying result meets a
/// single-graph RDF syntax: which graphs, which format, and what to use instead.
///
/// `names` holds the spellings from [`distinct_graph_names`] (or the host's equivalent over its own
/// quad model) and MUST be non-empty — a caller with no named graph has nothing to
/// refuse and must not build this message. `target` is the format spelled the way the
/// caller spelled it (`turtle`, `RdfFormat.TURTLE`, …) and `remedy` is the closing
/// imperative naming that host's quad-capable alternatives, because "re-run with
/// `--results-format`" and "re-serialize with an `RdfFormat` member" are the same
/// instruction in two different vocabularies.
///
/// # Why every host REFUSES rather than serializing what fits
///
/// The graph name is in the QUERY the caller wrote, one token at a time
/// (`CONSTRUCT { GRAPH ex:out { … } }`), so it is the single most explicit thing in the
/// request; and a mixed template makes refusal the only honest answer, because
/// emitting the default-graph half would report a partial answer as a complete one,
/// which is worse than emitting nothing. So ANY non-default graph refuses.
#[must_use]
pub fn named_graph_refusal(names: &[String], target: &str, remedy: &str) -> String {
    let mut rendered = String::new();
    write_refusal(
        &mut rendered,
        names.iter().map(String::as_str),
        target,
        remedy,
    )
    .expect("a String accepts every fragment");
    rendered
}

fn write_refusal<'a>(
    out: &mut impl std::fmt::Write,
    names: impl ExactSizeIterator<Item = &'a str>,
    target: &str,
    remedy: &str,
) -> std::fmt::Result {
    let count = names.len();
    debug_assert!(
        count > 0,
        "a refusal needs at least one named graph to name"
    );
    let (graphs, them) = if count == 1 {
        ("named graph", "it")
    } else {
        ("named graphs", "them")
    };
    write!(
        out,
        "a CONSTRUCT/DESCRIBE result carrying {count} {graphs} ("
    )?;
    for (index, name) in names.take(NAMED_GRAPH_SAMPLE_LIMIT).enumerate() {
        if index != 0 {
            out.write_str(", ")?;
        }
        out.write_str(name)?;
    }
    if count > NAMED_GRAPH_SAMPLE_LIMIT {
        write!(out, ", and {} more", count - NAMED_GRAPH_SAMPLE_LIMIT)?;
    }
    write!(
        out,
        ") cannot be \
         serialized to the single-graph RDF syntax `{target}`: {target} has no named-graph \
         construct, so every statement in {them} would be DROPPED (not folded into the \
         default graph) and the output would silently omit what the query asked for. \
         {remedy}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(count: usize) -> Vec<String> {
        (0..count)
            .map(|i| format!("<https://example.org/g{i}>"))
            .collect()
    }

    #[test]
    fn one_graph_reads_singular() {
        let message = named_graph_refusal(&names(1), "turtle", "Use nquads");
        assert!(message.contains("carrying 1 named graph (<https://example.org/g0>)"));
        assert!(message.contains("every statement in it would be DROPPED"));
        assert!(message.ends_with("Use nquads"));
    }

    #[test]
    fn several_graphs_read_plural_and_list_in_order() {
        let message = named_graph_refusal(&names(3), "ntriples", "Use trig");
        assert!(message.contains(
            "carrying 3 named graphs (<https://example.org/g0>, <https://example.org/g1>, \
             <https://example.org/g2>)"
        ));
        assert!(message.contains("every statement in them would be DROPPED"));
    }

    #[test]
    fn the_tail_beyond_the_sample_limit_is_counted_not_truncated() {
        let message =
            named_graph_refusal(&names(NAMED_GRAPH_SAMPLE_LIMIT + 2), "turtle", "Use trig");
        // The count is exact even though the list is not complete.
        assert!(message.contains(&format!(
            "carrying {} named graphs",
            NAMED_GRAPH_SAMPLE_LIMIT + 2
        )));
        assert!(message.contains("and 2 more"));
        assert!(!message.contains("<https://example.org/g8>"));
    }

    #[test]
    fn graph_names_are_written_in_term_syntax() {
        let mut b = crate::RdfDatasetBuilder::new();
        let s = b.intern_iri("https://example.org/s").unwrap();
        let iri_graph = b.intern_iri("https://example.org/g").unwrap();
        let odd_blank = b.intern_blank("a b", crate::BlankScope::DEFAULT).unwrap();
        let plain_blank = b.intern_blank("g1", crate::BlankScope::DEFAULT).unwrap();
        b.push_quad(s, s, s, Some(iri_graph)).unwrap();
        b.push_quad(s, s, s, Some(odd_blank)).unwrap();
        b.push_quad(s, s, s, Some(plain_blank)).unwrap();
        let ds = b.freeze().expect("dataset freezes");
        let names = distinct_graph_names(&ds).unwrap();
        assert_eq!(
            names
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["<https://example.org/g>", "_:g1", "_:purrdfesc_a_000020b",]
        );
        let error = NamedGraphRefusal::for_names(names, "Turtle", "use TriG").unwrap();
        let inspected = purrdf_testkit::error_capture::Capture::read(&error);
        assert!(inspected.events.iter().any(|event| matches!(
            event,
            purrdf_testkit::error_capture::Event::Value(
                None,
                purrdf_hash::error::ErrorValue::Text("_:purrdfesc_a_000020b")
            )
        )));
        let terms = inspected.records("names");
        assert_eq!(terms.len(), 3);
        assert!(matches!(
            terms[0].field("iri"),
            purrdf_hash::error::ErrorValue::Iri("https://example.org/g")
        ));
        assert!(matches!(
            terms[2].field("label"),
            purrdf_hash::error::ErrorValue::Text("a b")
        ));
    }
}
