// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native SELECT, ASK and graph pages preserve result semantics and failures.

use std::cell::Cell;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use capnp::message::Builder;
use purrdf_capnp::{
    AuxiliaryGraph, CursorPageError, Dimension, Error, GraphKind, Limits, Membership,
    OwnedPagePayload, Page, PageCompletion, PagePayload, Unpacked, VERSION, WriteError,
    graph_items, results_capnp, write_ask_page, write_fallible_select_cursor_page,
    write_graph_page, write_retained_select_page, write_select_cursor_page,
};
use purrdf_core::ir::{QuadIds, RdfDataset, RdfDatasetBuilder, TermId, TermValue};
use purrdf_core::{
    BlankScope, DatasetView, GraphMatch, PageFault, PageGeneration, PageId, PageMaterialization,
    PageProvider, PagedDataset, PagedQueryError, PagedQueryLimits, RdfStoreCapabilities,
    ResourceDimension, TrippedGovernor, vocab::rdf,
};
use purrdf_hash::error::ErrorValue;
use purrdf_sparql_eval::eval::SelectCompletion;
use purrdf_sparql_eval::{
    ExtensionEnv, FallibleSparqlError, NativeSparqlEngine, QueryGovernors, QueryOptions,
};
use purrdf_testkit::error_capture::Capture;

type Message = Builder<capnp::message::HeapAllocator>;

const P: &str = "https://example.org/p";
const S: &str = "https://example.org/subject";
const O: &str = "https://example.org/object";

fn open(message: &Message) -> Page<'_> {
    Page::from_reader(message.get_root_as_reader().unwrap(), Limits::default()).unwrap()
}

fn graph(subject: &str) -> RdfDataset {
    let mut data = RdfDatasetBuilder::new();
    let s = data.intern_iri(subject).unwrap();
    let p = data.intern_iri(P).unwrap();
    let o = data.intern_iri(O).unwrap();
    data.push_quad(s, p, o, None).unwrap();
    Arc::try_unwrap(data.freeze().unwrap()).unwrap()
}

#[test]
fn graph_layers_and_scopes_survive_an_independent_frame() {
    let frame = {
        let mut data = RdfDatasetBuilder::new();
        let p = data.intern_iri(P).unwrap();
        let o = data.intern_iri(O).unwrap();
        let b1 = data.intern_blank("same", BlankScope(1)).unwrap();
        let b2 = data.intern_blank("same", BlankScope(2)).unwrap();
        let graph = data.intern_iri("https://example.org/empty").unwrap();
        let inner = data.intern_triple(b2, p, o).unwrap();
        let triple = data.intern_triple(b1, p, inner).unwrap();
        data.push_quad(b1, p, triple, None).unwrap();
        data.push_reifier_in_graph(b2, triple, None).unwrap();
        data.push_annotation_in_graph(b2, p, inner, None).unwrap();
        data.declare_named_graph(graph).unwrap();
        let dataset = data.freeze().unwrap();
        let mut records: Vec<_> = graph_items(dataset.as_ref(), Membership::Primary).collect();
        records[2].membership = Membership::Auxiliary;
        let mut message = Message::new_default();
        let receipt = write_graph_page(
            dataset.as_ref(),
            records,
            8,
            PageCompletion::Complete,
            &mut message.init_root(),
            Limits::default(),
        )
        .unwrap();
        assert_eq!(receipt.records, 4);
        assert_eq!(receipt.terms, 7);
        capnp::serialize::write_message_to_words(&message)
    };
    let opened = Unpacked::open(&frame, Limits::default()).unwrap();
    let page = opened.page().unwrap();
    assert_eq!(page.ordinal(), 8);
    assert_eq!(page.completion(), PageCompletion::Complete);
    let owned = page.materialize(Limits::default()).unwrap();
    let OwnedPagePayload::Graph(records) = owned.payload() else {
        panic!("graph")
    };
    let GraphKind::Asserted(quad) = records[0].kind else {
        panic!("assertion")
    };
    let GraphKind::Reifier {
        resource, target, ..
    } = records[1].kind
    else {
        panic!("reifier")
    };
    let GraphKind::Annotation(annotation) = records[2].kind else {
        panic!("annotation")
    };
    assert_eq!(records[2].membership, Membership::Auxiliary);
    assert!(matches!(records[3].kind, GraphKind::NamedGraph(_)));
    assert_eq!(quad.o, target);
    assert_eq!(resource, annotation.s);
    assert_ne!(quad.s, resource);
    assert!(
        matches!(owned.terms().term_value(quad.s), TermValue::Blank { label, .. } if label == "same")
    );
    let TermValue::Triple { o, .. } = owned.terms().term_value(target) else {
        panic!("triple")
    };
    assert_eq!(*o, owned.terms().term_value(annotation.o));
    let low = Limits {
        expanded_nodes: 20,
        ..Limits::default()
    };
    assert!(matches!(
        page.materialize(low),
        Err(Error::Limit {
            dimension: Dimension::ExpandedNodes,
            ..
        })
    ));
}

#[test]
fn only_one_complete_primary_page_can_stand_for_a_dataset() {
    let data = graph(S);
    let limits = Limits::default();
    for (membership, ordinal, completion) in [
        (Membership::Primary, 0, PageCompletion::Complete),
        (Membership::Primary, 1, PageCompletion::Complete),
        (Membership::Primary, 0, PageCompletion::Continued),
        (Membership::Auxiliary, 0, PageCompletion::Complete),
    ] {
        let mut target = Message::new_default();
        write_graph_page(
            &data,
            graph_items(&data, membership),
            ordinal,
            completion,
            &mut target.init_root(),
            limits,
        )
        .unwrap();
        let result = open(&target).import_graph(limits);
        if ordinal == 0
            && membership == Membership::Primary
            && completion == PageCompletion::Complete
        {
            let imported = result.unwrap();
            let row = imported.quads().next().unwrap();
            assert_eq!(imported.term_value(row.s), TermValue::Iri(S.into()));
        } else {
            assert!(matches!(result, Err(Error::ResultShape(_))));
        }
    }
}

#[test]
fn independent_graphs_with_overlapping_local_ids_read_independently() {
    let first = graph(S);
    let second = graph("https://example.org/second");
    assert_eq!(
        first.quads().next().unwrap().s,
        second.quads().next().unwrap().s
    );
    for (dataset, subject) in [(&first, S), (&second, "https://example.org/second")] {
        let mut target = Message::new_default();
        write_graph_page(
            dataset,
            graph_items(dataset, Membership::Primary),
            0,
            PageCompletion::Complete,
            &mut target.init_root(),
            Limits::default(),
        )
        .unwrap();
        let owned = open(&target).materialize(Limits::default()).unwrap();
        let OwnedPagePayload::Graph(rows) = owned.payload() else {
            panic!("graph")
        };
        let GraphKind::Asserted(quad) = rows[0].kind else {
            panic!("assertion")
        };
        assert_eq!(
            owned.terms().term_value(quad.s),
            TermValue::Iri(subject.into())
        );
    }
}

#[test]
fn ask_false_is_an_answer_and_complete_ask_requires_an_answer() {
    let mut target = Message::new_default();
    let mut builder = target.init_root();
    assert!(matches!(
        write_ask_page(
            None,
            0,
            PageCompletion::Complete,
            &mut builder,
            Limits::default()
        ),
        Err(WriteError::Preflight(Error::Missing(_)))
    ));
    write_ask_page(
        Some(false),
        0,
        PageCompletion::Complete,
        &mut builder,
        Limits::default(),
    )
    .unwrap();
    assert!(matches!(
        open(&target).payload(),
        PagePayload::Ask(Some(false))
    ));
    let mut absent = Message::new_default();
    write_ask_page(
        None,
        0,
        PageCompletion::Continued,
        &mut absent.init_root(),
        Limits::default(),
    )
    .unwrap();
    let absent = open(&absent);
    assert_eq!(absent.completion(), PageCompletion::Continued);
    assert!(matches!(absent.payload(), PagePayload::Ask(None)));
}

#[test]
fn a_full_select_page_retains_duplicate_rows_and_leaves_settlement_to_eof() {
    let engine = NativeSparqlEngine::new();
    let dataset = graph(S);
    let prepared = engine.prepare_query(
        "SELECT ?b ?a WHERE { VALUES (?a ?b) { (<https://example.org/object> UNDEF) (<https://example.org/object> UNDEF) } }", None
    ).unwrap();
    let mut cursor = engine
        .open_select_cursor(&dataset, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    for ordinal in 0..=2 {
        let mut target = Message::new_default();
        write_select_cursor_page(
            &mut cursor,
            NonZeroUsize::MIN,
            ordinal,
            &mut target.init_root(),
            Limits::default(),
        )
        .unwrap();
        let page = open(&target);
        let PagePayload::Select(select) = page.payload() else {
            panic!("select")
        };
        assert_eq!(
            select.variables().collect::<Result<Vec<_>, _>>().unwrap(),
            ["b", "a"]
        );
        if ordinal < 2 {
            assert_eq!(page.completion(), PageCompletion::Continued);
            let result = page.materialize(Limits::default()).unwrap();
            let OwnedPagePayload::Select(select) = result.payload() else {
                panic!("select")
            };
            let mut rows = select.rows();
            let row = rows.next().unwrap();
            assert_eq!(row[0], None);
            assert_eq!(
                result.terms().term_value(row[1].unwrap()),
                TermValue::Iri(O.into())
            );
            assert!(rows.next().is_none());
        } else {
            assert!(select.is_empty());
            assert_eq!(page.completion(), PageCompletion::Complete);
        }
    }
}

#[test]
fn complete_empty_select_preserves_its_schema() {
    let dataset = graph(S);
    let engine = NativeSparqlEngine::new();
    let prepared = engine
        .prepare_query(
            "SELECT ?s WHERE { ?s <https://example.org/absent> ?o }",
            None,
        )
        .unwrap();
    let mut cursor = engine
        .open_select_cursor(&dataset, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let mut message = Message::new_default();
    write_select_cursor_page(
        &mut cursor,
        NonZeroUsize::MIN,
        0,
        &mut message.init_root(),
        Limits::default(),
    )
    .unwrap();
    let owned = open(&message).materialize(Limits::default()).unwrap();
    assert_eq!(owned.completion(), PageCompletion::Complete);
    let OwnedPagePayload::Select(select) = owned.payload() else {
        panic!("expected SELECT")
    };
    assert_eq!(select.variables(), ["s"]);
    assert!(select.rows().next().is_none());
}

#[test]
fn truncated_native_cursor_preserves_its_typed_governor_and_bound() {
    let engine = NativeSparqlEngine::new();
    let dataset = graph(S);
    let prepared = engine.prepare_query(
        "SELECT ?s WHERE { VALUES ?s { <https://example.org/one> <https://example.org/two> <https://example.org/three> } }", None
    ).unwrap();
    let mut cursor = engine
        .open_select_cursor_governed_view(
            &dataset,
            &prepared,
            &[],
            &QueryOptions::EMPTY,
            &QueryGovernors::UNBOUNDED.with_max_answers(2),
        )
        .unwrap();
    let mut message = Message::new_default();
    write_select_cursor_page(
        &mut cursor,
        NonZeroUsize::new(4).unwrap(),
        2,
        &mut message.init_root(),
        Limits::default(),
    )
    .unwrap();
    let original = cursor.settle().unwrap();
    assert!(matches!(
        original.completion,
        SelectCompletion::Truncated {
            tripped: TrippedGovernor::Budget {
                dimension: ResourceDimension::AnswerRows,
                limit: 2,
                ..
            },
            ..
        }
    ));
    assert_eq!(
        open(&message).completion(),
        PageCompletion::from(&original.completion)
    );
}

struct FaultingPage {
    data: Arc<RdfDataset>,
    unavailable: AtomicBool,
}

impl PageProvider for FaultingPage {
    fn page_count(&self) -> u64 {
        1
    }

    fn generation(&self) -> PageGeneration {
        PageGeneration(1)
    }

    fn materialize(&self, page: PageId) -> Result<PageMaterialization, PageFault> {
        if page != PageId(0) || self.unavailable.load(Ordering::Relaxed) {
            return Err(PageFault::provider(page, "backing page disappeared"));
        }
        Ok(PageMaterialization::new(
            self.data.clone(),
            self.generation(),
            8,
        ))
    }
}

#[test]
fn fallible_select_preserves_the_provider_fault_instead_of_certifying_eof() {
    let provider = Arc::new(FaultingPage {
        data: Arc::new(graph(S)),
        unavailable: AtomicBool::new(false),
    });
    let paged = PagedDataset::from_provider(provider.clone()).unwrap();
    provider.unavailable.store(true, Ordering::Relaxed);
    let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
    let engine = NativeSparqlEngine::new();
    let prepared = engine
        .prepare_query("SELECT ?s WHERE { ?s ?p ?o }", None)
        .unwrap();
    let mut cursor = engine
        .open_select_cursor_fallible_view(&view, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let mut message = Message::new_default();
    let mut output = message.init_root::<results_capnp::page::Builder<'_>>();
    let failure = write_fallible_select_cursor_page(
        &mut cursor,
        NonZeroUsize::MIN,
        0,
        &mut output,
        Limits::default(),
    )
    .expect_err("the provider fault must not complete a page");
    let page = Capture::read(&failure);
    assert_eq!(page.code, "capnp-cursor-source");
    let operational = page.child("cause");
    assert_eq!(operational.code, "sparql-fallible-operational");
    let provider = operational.child("cause");
    assert_eq!(provider.code, "paged-query-provider");
    assert!(matches!(provider.field("page"), ErrorValue::Unsigned(0)));
    assert!(matches!(
        provider.field("message"),
        ErrorValue::Message("backing page disappeared")
    ));
    let CursorPageError::Source(FallibleSparqlError::Operational { error, evidence }) = failure
    else {
        panic!("expected the provider fault, not a completed page");
    };
    assert_eq!(
        error,
        PagedQueryError::Provider {
            page: PageId(0),
            message: "backing page disappeared".into(),
        }
    );
    assert_eq!(evidence.requested_pages, [PageId(0)]);
    assert_eq!(evidence.consumed_pages, 0);
    assert_ne!(output.get_version(), VERSION);
    assert!(!cursor.is_complete());
}

#[test]
fn retained_select_and_auxiliary_window_share_generated_blank_identity() {
    let mut data = RdfDatasetBuilder::new();
    let head = data.intern_iri(S).unwrap();
    let member = data.intern_iri(O).unwrap();
    let first = data.intern_iri(rdf::FIRST).unwrap();
    let rest = data.intern_iri(rdf::REST).unwrap();
    let nil = data.intern_iri(rdf::NIL).unwrap();
    data.push_quad(head, first, member, None).unwrap();
    data.push_quad(head, rest, nil, None).unwrap();
    let data = data.freeze().unwrap();
    let mut parser = ExtensionEnv::empty().parser_options().clone();
    parser
        .extension_fn_namespaces
        .push("https://example.org/ext/".to_owned());
    let env = ExtensionEnv::over_options(parser).unwrap();
    let options = QueryOptions::EMPTY.with_env(&env);
    let engine = NativeSparqlEngine::new();
    let prepared = engine
        .prepare_query_with_options(
            "SELECT ?slice WHERE { VALUES ?head { <https://example.org/subject> } BIND(<https://example.org/ext/listSlice>(?head, 0, 1) AS ?slice) }",
            None,
            &options,
        )
        .unwrap();
    let retained = engine
        .query_prepared_fallible_view(data.as_ref(), &prepared, &[], &options)
        .unwrap();
    let result = retained.result;
    let view = result.auxiliary_graph().unwrap();
    let mut message = Message::new_default();
    write_retained_select_page(
        &result,
        0..1,
        Some(AuxiliaryGraph {
            view,
            items: &mut graph_items(view, Membership::Auxiliary),
        }),
        0,
        PageCompletion::Complete,
        &mut message.init_root(),
        Limits::default(),
    )
    .unwrap();
    let owned = open(&message).materialize(Limits::default()).unwrap();
    let OwnedPagePayload::Select(select) = owned.payload() else {
        panic!("expected SELECT with an auxiliary list")
    };
    let blank = select.rows().next().unwrap()[0].unwrap();
    assert!(matches!(
        owned.terms().term_value(blank),
        TermValue::Blank { .. }
    ));
    assert!(select.auxiliary().iter().any(|record| {
        record.membership == Membership::Auxiliary
            && matches!(record.kind, GraphKind::Asserted(quad)
                if quad.s == blank && owned.terms().term_value(quad.o) == TermValue::Iri(O.into()))
    }));
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReadFailure;

impl std::fmt::Display for ReadFailure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("backing page disappeared")
    }
}

impl std::error::Error for ReadFailure {}

struct FaultView {
    dataset: RdfDataset,
    scans: Cell<usize>,
    reads: Cell<usize>,
    after: usize,
}

impl DatasetView for FaultView {
    type Id = TermId;
    type ReadError = ReadFailure;
    type TermGuard<'a> = <RdfDataset as DatasetView>::TermGuard<'a>;
    type ProbePlan = ();

    fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.scans.set(self.scans.get() + 1);
        self.dataset.quads()
    }

    fn read_error(&self) -> Option<Self::ReadError> {
        (self.reads.get() > self.after).then_some(ReadFailure)
    }

    fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        self.reads.set(self.reads.get() + 1);
        if let Some(error) = self.read_error() {
            return Err(error);
        }
        Ok(DatasetView::resolve(&self.dataset, id).unwrap())
    }

    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        Ok(self.dataset.term_id_by_value(value))
    }

    fn capabilities(&self) -> RdfStoreCapabilities {
        self.dataset.capabilities()
    }

    fn probe_plan(&self, _: bool, _: bool, _: bool, _: GraphMatch) {}

    fn quads_for_pattern_with_plan(
        &self,
        (): &(),
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        graph: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        self.dataset.quads_for_pattern(s, p, o, graph)
    }

    fn term_count(&self) -> u64 {
        DatasetView::term_count(&self.dataset)
    }
}

#[test]
fn late_graph_read_failure_keeps_its_type_and_never_seals_a_page() {
    for after in [3, usize::MAX] {
        let view = FaultView {
            dataset: graph(S),
            scans: Cell::new(0),
            reads: Cell::new(0),
            after,
        };
        let mut message = Message::new_default();
        let mut output = message.init_root::<results_capnp::page::Builder<'_>>();
        output.set_version(17);
        let row = graph_items(&view, Membership::Primary).next().unwrap();
        assert_eq!(
            view.scans.get(),
            1,
            "an assertion window does not enumerate graphs"
        );
        let result = write_graph_page(
            &view,
            std::iter::repeat_n(row, 32),
            0,
            PageCompletion::Complete,
            &mut output,
            Limits::default(),
        );
        if after == 3 {
            assert!(matches!(
                result,
                Err(WriteError::Emission(Error::View(ReadFailure)))
            ));
            assert_eq!(output.get_version(), 0);
        } else {
            let receipt = result.unwrap();
            assert_eq!(receipt.records, 32);
            assert_eq!(receipt.terms, 3);
            assert!(view.reads.get() <= 2 * receipt.terms);
            assert_eq!(output.get_version(), VERSION);
        }
    }
}
