// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A borrowed pack retains RDF query semantics and the native refusal vocabulary.

#[path = "../examples/support/snapshot_source.rs"]
mod fixture;
use capnp::message::Builder;
use purrdf_capnp::{
    Error, Limits, PackLimits, Packed, PreparedSnapshot, Snapshot, SnapshotError, Unpacked,
    snapshot_capnp::snapshot,
};
use purrdf_core::{
    CANON_CORPUS_POLICY, CanonicalizationControl, DatasetView, PackCheckpoint, PackError,
    SparqlResult, term_fixture::BudgetedView,
};
use purrdf_hash::error::ErrorValue;
use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};
use purrdf_testkit::error_capture::Capture;

#[test]
fn forward_after_query_retains_scopes_layers_and_original_bytes() {
    let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
    let source = fixture::source(2).unwrap();
    let policy = PackLimits::default();
    let sender = PreparedSnapshot::build(source.as_ref(), &mut control, policy).unwrap();
    let cached = PreparedSnapshot::cached(sender.bytes(), policy).unwrap();
    assert_eq!(cached.bytes().as_ptr(), sender.bytes().as_ptr());
    let mut builder = Builder::new_default();
    assert_eq!(cached.write(builder.init_root()), sender.bytes().len());
    let bytes = capnp::serialize::write_message_to_words(&builder);
    let frame = Unpacked::open(&bytes, Limits::default()).unwrap();
    let snapshot = frame.snapshot(policy).unwrap();
    let view = snapshot.view();
    assert_eq!(view.named_graphs().count(), 3);
    assert!(view.named_graphs().all(|g| view.has_named_graph(g)));
    let engine = NativeSparqlEngine::new();
    for (query, count) in [
        ("SELECT * WHERE { ?s ?p ?o } ORDER BY ?s", 2),
        ("SELECT ?g WHERE { GRAPH ?g {} } ORDER BY ?g", 3),
        (
            "SELECT (1 AS ?x) WHERE { GRAPH <https://example.org/reifiers> {} }",
            1,
        ),
        (
            "SELECT (1 AS ?x) WHERE { GRAPH <https://example.org/empty> {} }",
            1,
        ),
        (
            "SELECT (1 AS ?x) WHERE { GRAPH <https://example.org/p> {} }",
            0,
        ),
        ("SELECT * WHERE { GRAPH ?g { ?s ?p ?o } } ORDER BY ?p", 2),
    ] {
        let plan = engine.prepare_query(query, None).unwrap();
        let rows = |result| match result {
            SparqlResult::Solutions { rows, .. } => rows,
            _ => panic!("expected SELECT"),
        };
        let expected = rows(
            engine
                .query_prepared_view(source.as_ref(), &plan, &[], &QueryOptions::EMPTY)
                .unwrap(),
        );
        let actual = rows(
            engine
                .query_prepared_view(view, &plan, &[], &QueryOptions::EMPTY)
                .unwrap(),
        );
        assert_eq!(actual, expected, "{query}");
        assert_eq!(actual.len(), count, "{query}");
    }
    let verified = view.verify(&mut control).unwrap();
    assert_eq!(verified.exact_digest(), snapshot.exact_digest());
    let mut other = Builder::new_default();
    snapshot.forward().write(other.init_root());
    let forwarded = other
        .get_root_as_reader::<snapshot::Reader<'_>>()
        .unwrap()
        .get_pack()
        .unwrap();
    assert_eq!(forwarded, sender.bytes());
    assert_ne!(forwarded.as_ptr(), snapshot.forward().bytes().as_ptr());
    let mut forged = forwarded.to_vec();
    forged[32] ^= 1;
    let changed = Snapshot::from_data(&forged, policy).unwrap();
    assert_ne!(changed.exact_digest(), snapshot.exact_digest());
    assert!(
        matches!(changed.view().verify(&mut control), Err(PackError::RdfcDigestMismatch { expected, computed }) if expected != computed)
    );
    assert!(matches!(
        Snapshot::from_data(&forged[..forged.len() - 1], policy),
        Err(PackError::Truncated)
    ));
    forged[8] = 3;
    assert!(matches!(
        Snapshot::from_data(&forged, policy),
        Err(PackError::UnsupportedVersion(3))
    ));
    forged[8] = 2;
    *forged.last_mut().unwrap() ^= 1;
    assert!(matches!(
        Snapshot::from_data(&forged, policy),
        Err(PackError::SectionDigestMismatch { .. })
    ));
}

#[test]
fn exact_pack_boundaries_charge_repeated_terms_and_the_two_statement_layers() {
    let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
    let source = fixture::source(2).unwrap();
    let sender =
        PreparedSnapshot::build(source.as_ref(), &mut control, PackLimits::default()).unwrap();
    let data = sender.bytes();
    let open = Snapshot::from_data(data, PackLimits::default()).unwrap();
    let dict = open.view().dict();
    // Two nine-node assertions, a ten-node reifier, a four-node annotation and three names.
    let exact = PackLimits {
        bytes: data.len(),
        terms: dict.n_terms() as usize,
        text: dict.arena_len(),
        rows: 4,
        graphs: 3,
        depth: 2,
        expanded: 35,
    };
    Snapshot::from_data(data, exact).unwrap();
    assert_eq!(
        PreparedSnapshot::build(source.as_ref(), &mut control, exact)
            .unwrap()
            .bytes(),
        data
    );
    for short in [
        PackLimits {
            bytes: exact.bytes - 1,
            ..exact
        },
        PackLimits {
            terms: exact.terms - 1,
            ..exact
        },
        PackLimits {
            text: exact.text - 1,
            ..exact
        },
        PackLimits { rows: 3, ..exact },
        PackLimits { graphs: 2, ..exact },
        PackLimits { depth: 1, ..exact },
        PackLimits {
            expanded: 34,
            ..exact
        },
    ] {
        assert!(Snapshot::from_data(data, short).is_err(), "{short:?}");
        assert!(
            PreparedSnapshot::build(source.as_ref(), &mut control, short).is_err(),
            "{short:?}"
        );
    }
    let interrupted = BudgetedView::new(source, 1);
    assert!(matches!(
        PreparedSnapshot::build(&interrupted, &mut control, exact),
        Err(SnapshotError::Pack(PackError::ViewNotReady {
            checkpoint: PackCheckpoint::AfterRows,
            ..
        }))
    ));
}

#[test]
fn packed_frame_has_separate_wire_workspace_and_traversal_limits() {
    let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
    let limits = Limits::default();
    let policy = PackLimits::default();
    let mut message = Builder::new_default();
    let mut root = message.init_root::<snapshot::Builder<'_>>();
    root.set_version(2);
    assert!(matches!(
        Snapshot::from_reader(root.reborrow_as_reader(), policy),
        Err(SnapshotError::Envelope(Error::Version(2)))
    ));
    root.set_version(1);
    assert!(matches!(
        Snapshot::from_reader(root.reborrow_as_reader(), policy),
        Err(SnapshotError::Envelope(Error::Missing("pack")))
    ));
    let sender =
        PreparedSnapshot::build(fixture::source(1).unwrap().as_ref(), &mut control, policy)
            .unwrap();
    sender.write(root);
    let standard = capnp::serialize::write_message_to_words(&message);
    let mut wire = Vec::new();
    capnp::serialize_packed::write_message(&mut wire, &message).unwrap();
    let mut words = capnp::Word::allocate_zeroed_vec(standard.len() / 8);
    let exact = Limits {
        bytes: standard.len(),
        traversal_words: usize::MAX,
        ..limits
    };
    // A single segment claims u32::MAX words even on a 32-bit reader.
    let impossible = [0xf0, 0xff, 0xff, 0xff, 0xff];
    let error = Packed::open(&impossible, impossible.len(), &mut words, exact).unwrap_err();
    assert!(matches!(
        Capture::read(&error).field("kind"),
        ErrorValue::Code("message-too-large" | "buffer-not-large-enough")
    ));
    let frame = Packed::open(&wire, wire.len(), &mut words, exact).unwrap();
    assert_eq!(
        frame.snapshot(policy).unwrap().forward().bytes(),
        sender.bytes()
    );
    assert!(matches!(
        Packed::open(&wire, wire.len() - 1, &mut words, exact),
        Err(Error::Limit { .. })
    ));
    assert!(
        Packed::open(
            &wire,
            wire.len(),
            &mut words,
            Limits {
                bytes: standard.len() - 1,
                ..exact
            }
        )
        .is_err()
    );
    assert!(Packed::open(&wire[..wire.len() - 1], wire.len(), &mut words, exact).is_err());
    wire.push(0);
    assert!(matches!(
        Packed::open(&wire, wire.len(), &mut words, exact),
        Err(Error::TrailingData)
    ));
    let refusal = Unpacked::open(
        &standard,
        Limits {
            traversal_words: 1,
            ..exact
        },
    )
    .unwrap_err();
    let record = Capture::read(&refusal);
    assert!(matches!(
        record.field("kind"),
        ErrorValue::Code("message-too-large")
    ));
    assert!(
        matches!(record.field("claimed_words"),ErrorValue::Unsigned(n) if n==(standard.len()/8-1) as u128)
    );
    Unpacked::open(&standard, exact)
        .unwrap()
        .snapshot(policy)
        .unwrap();
}
