// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::*;
use purrdf_gts::cose::{SigningKeyRef, composite};
use purrdf_gts::v2::{
    Binding, BlobIndexes, BlobSegmentOptions, CompositeSigning, HeldKey, Line, RdfFold,
    ReadCapacity, ReadGraph, ReadLimits, ReferenceFold, Referent, ResolvedLeaf, SegmentWriter,
    SignatureInputs, SummaryLaw, Suppression, Term, ValueName, read, write_indexed_blob_segment,
};

const FORWARD: &str = "SELECT ?o ?at WHERE {
    VALUES ?s { <urn:doc> <urn:doc> UNDEF }
    ?s <urn:has> ?o . ?o <urn:bind> ?d . ?d <urn:hit> ?at
} ORDER BY ?at";
const REVERSE: &str = "SELECT ?o ?at WHERE {
    ?d <urn:hit> ?at . ?o <urn:bind> ?d . ?s <urn:has> ?o
    VALUES ?s { <urn:doc> <urn:doc> UNDEF }
} ORDER BY ?at";

fn file(prefix: Vec<u8>, body: &[u8], hidden: bool) -> Vec<u8> {
    let mut writer = SegmentWriter::new(prefix).unwrap();
    let digest = writer.add_chunked_blob(body, None).unwrap().digest;
    bind(writer, digest, hidden)
}

fn bind(mut writer: SegmentWriter<Vec<u8>>, digest: [u8; 32], hidden: bool) -> Vec<u8> {
    let mut rdf = RdfFold::default();
    let [doc, has, other] = ["urn:doc", "urn:has", "urn:other"]
        .map(|iri| rdf.intern_term(Term::Iri(iri.into())).unwrap());
    let blank = rdf
        .intern_term(Term::Blank {
            segment: 0,
            label: b"x".as_slice().into(),
        })
        .unwrap();
    let inner = rdf.intern_term(Term::Triple([blank, has, other])).unwrap();
    let triple = rdf.intern_term(Term::Triple([doc, has, inner])).unwrap();
    rdf.add_line(Line::Quad([doc, has, triple], None)).unwrap();
    let mut references = ReferenceFold::default();
    for term in [triple, other, doc] {
        references.bindings.push(Binding {
            term: ResolvedLeaf::Named(term),
            referent: Referent::Blob(digest),
        });
    }
    references
        .add_suppression(Suppression::Binding(Binding {
            term: ResolvedLeaf::Named(doc),
            referent: Referent::Blob(digest),
        }))
        .unwrap();
    if hidden {
        references
            .add_suppression(Suppression::Blob(digest))
            .unwrap();
    }
    writer.add_rdf_with_references(&rdf, &references).unwrap();
    writer.add_commit().unwrap();
    writer.into_inner()
}

fn source<'a>(bytes: &'a [u8], trust: &SignatureInputs<'_>) -> AttachmentRead<'a> {
    AttachmentRead::read(bytes, ReadLimits::default(), trust, None, b"public")
        .unwrap()
        .unwrap()
}

fn relations(indexed: bool) -> AttachmentRelations<'static> {
    AttachmentRelations {
        binding_iri: "urn:bind",
        binding: None,
        search: Some(AttachmentSearch {
            iri: "urn:hit",
            literal: b"aba",
            probe_limit: 100,
            max_bytes: 5,
            max_matches: 2,
        }),
        statements: None,
        dictionary: None,
        values: None,
        indexed,
    }
}

fn rows(result: SparqlResult) -> Vec<Vec<Option<TermValue>>> {
    let SparqlResult::Solutions { rows, .. } = result else {
        panic!("expected SELECT")
    };
    rows
}

#[test]
fn visible_fold_joins_both_ways_preserving_nested_blanks_multiplicity_and_offsets() {
    // Each predicate has a disjoint segment inventory. Intersect their
    // subject domains only after combining all visible segments.
    let mut writer = SegmentWriter::new(file(Vec::new(), b"ababa", false)).unwrap();
    let mut metadata = RdfFold::default();
    let row = ["urn:doc", "urn:type", "urn:paper"]
        .map(|iri| metadata.intern_term(Term::Iri(iri.into())).unwrap());
    metadata.add_line(Line::Quad(row, None)).unwrap();
    writer.add_rdf(&metadata).unwrap();
    writer.add_commit().unwrap();
    let input = writer.into_inner();
    let read = source(&input, &SignatureInputs::default());
    let mut expected = None;
    for indexed in [false, true] {
        let view = AttachmentView::prepare(&read, relations(indexed)).unwrap();
        assert_eq!(view.evidence().bindings, 2);
        assert_eq!(view.evidence().targets.len(), 1);
        assert_eq!(view.evidence().targets[0].matches, 2);
        let found = rows(view.query(FORWARD).unwrap());
        assert_eq!(found.len(), 6);
        for (row, offset) in found.iter().zip([0, 0, 0, 2, 2, 2]) {
            assert_eq!(row[1], Some(TermValue::integer(offset)));
        }
        assert_eq!(&found, expected.get_or_insert_with(|| found.clone()));
        assert_eq!(found, rows(view.query(REVERSE).unwrap()));
        let engine = NativeSparqlEngine::new();
        let options = view.options();
        let plan = engine
            .prepare_query_with_options(REVERSE, None, &options)
            .unwrap();
        assert_eq!(
            found,
            rows(
                engine
                    .query_prepared_view(view.dataset(), &plan, &[], &options)
                    .unwrap()
            )
        );
        let GovernedOutcome::Complete { result, .. } = engine
            .query_prepared_governed_view(
                view.dataset(),
                &plan,
                &[],
                &options,
                &QueryGovernors::METERED,
            )
            .unwrap()
        else {
            panic!("expected complete governed answer")
        };
        assert_eq!(found, rows(result));
        // The first three hits fail the residual. Slice only the
        // remaining offsets, in both join directions and index modes.
        for statement in [FORWARD, REVERSE] {
            let page = statement
                .replace(
                    "?s <urn:has> ?o",
                    "?s <urn:type> <urn:paper> . ?s <urn:has> ?o",
                )
                .replace(
                    "} ORDER BY ?at",
                    "FILTER (?at > 0) } ORDER BY ?at LIMIT 2 OFFSET 1",
                );
            let run = |cap| {
                query_gts_attachments_governed(
                    &input,
                    b"public",
                    GtsReadLimits::DEFAULT,
                    &SignatureInputs::default(),
                    relations(indexed),
                    &page,
                    &QueryGovernors::METERED.with_max_answers(cap),
                )
                .unwrap()
            };
            let answer = run(2);
            assert_eq!(answer.evidence.targets[0].matches, 2);
            assert!(
                answer
                    .result
                    .relations()
                    .witness
                    .get("urn:hit")
                    .unwrap()
                    .invocations
                    > 0
            );
            assert_eq!(rows(answer.result.into_complete().unwrap()), found[4..]);
            let tripped = run(1);
            assert!(matches!(
                tripped.result,
                GovernedOutcome::BudgetExhausted(_)
            ));
            assert_eq!(tripped.evidence.bindings, 2);
        }
    }
    for (bytes, matches, code) in [
        (4, 2, "gts-substring-scan-limit"),
        (5, 1, "gts-substring-match-limit"),
    ] {
        let mut config = relations(true);
        let search = config.search.as_mut().unwrap();
        search.max_bytes = bytes;
        search.max_matches = matches;
        assert_eq!(
            AttachmentView::prepare(&read, config).unwrap_err().code,
            code
        );
    }
}

#[test]
fn occurrence_pages_keep_physical_counts_across_rdf_set_union() {
    use core::num::NonZeroU64;
    use purrdf_gts::v2::StatementPattern;

    let mut input = file(Vec::new(), b"ababa", false);
    let operands = || {
        let mut fold = RdfFold::default();
        let ids = ["urn:other", "urn:evidence", "urn:doc"]
            .map(|iri| fold.intern_term(Term::Iri(iri.into())).unwrap());
        (fold, ids)
    };
    for count in [2, 7] {
        let (mut fold, [r, p, target]) = operands();
        let triple = fold.intern_term(Term::Triple([target, p, r])).unwrap();
        fold.add_line(Line::ReifierBinding([r, triple], None))
            .unwrap();
        fold.add_line(Line::Annotation(
            [r, p, target],
            NonZeroU64::new(count).unwrap(),
            None,
        ))
        .unwrap();
        let mut writer = SegmentWriter::new(input).unwrap();
        writer.add_rdf(&fold).unwrap();
        writer.add_commit().unwrap();
        input = writer.into_inner();
    }
    let (terms, [r, p, target]) = operands();
    let statements = StatementRelations {
        occurrence_iri: "urn:occurrence",
        count_iri: "urn:count",
        operands: &terms,
        pattern: StatementPattern {
            components: [Some(target), None, Some(r)],
            annotation_predicate: Some(p),
            annotation_object: None,
        },
        payload_limit: u64::MAX,
        location_limit: u64::MAX,
    };
    let query = "SELECT ?row ?count ?at WHERE {
        ?r <urn:evidence> <urn:doc> . ?r <urn:occurrence> ?row .
        ?row <urn:count> ?count . ?r <urn:bind> ?digest . ?digest <urn:hit> ?at
    } ORDER BY ?row ?at LIMIT 2 OFFSET 1";
    let run = |relations, rows| {
        let mut limits = GtsReadLimits::DEFAULT;
        limits.rows = rows;
        query_gts_attachments(
            &input,
            b"public",
            limits,
            &SignatureInputs::default(),
            relations,
            query,
        )
    };
    for indexed in [false, true] {
        let mut config = relations(indexed);
        config.statements = Some(statements);
        assert_eq!(run(config, 3).unwrap_err().code, "rdf-ir-gts-read-limit");
        let answer = run(config, 4).unwrap();
        let evidence = answer.evidence.statements.unwrap();
        assert_eq!(evidence.examined, 4);
        assert_eq!(
            evidence
                .rows
                .iter()
                .map(|row| (row.segment, row.annotation_count))
                .collect::<Vec<_>>(),
            [(1, None), (1, Some(2)), (2, None), (2, Some(7))]
        );
        let expected = [[1, 2, 2], [3, 7, 0]]
            .map(|row| row.map(|value| Some(TermValue::integer(value))).to_vec());
        assert_eq!(rows(answer.result), expected);
        config.statements = Some(StatementRelations {
            count_iri: "urn:hit",
            ..statements
        });
        assert_eq!(run(config, 4).unwrap_err().code, "gts-attachment-relation");
    }
}

/// A visible nested use permits both kinds of definition. A hidden use,
/// a datatype alone and a lexical alias cannot manufacture a stored value.
#[test]
fn definitions_join_only_visible_uses_without_changing_numeric_filters() {
    let mut rdf = RdfFold::default();
    let [subject, predicate, datatype] = ["urn:doc", "urn:has", purrdf_xsd::datatype::XSD_INTEGER]
        .map(|iri| rdf.intern_term(Term::Iri(iri.into())).unwrap());
    let stored = rdf.intern_literal_value(TypedValue::Integer(7)).unwrap();
    let hidden = rdf.intern_literal_value(TypedValue::Integer(8)).unwrap();
    let lexical = rdf
        .intern_term(Term::Typed {
            lexical: "07".into(),
            datatype,
        })
        .unwrap();
    let nested = rdf
        .intern_term(Term::Triple([subject, predicate, stored]))
        .unwrap();
    for term in [nested, lexical, hidden] {
        rdf.add_line(Line::Quad([subject, predicate, term], None))
            .unwrap();
    }
    let mut refs = ReferenceFold::default();
    refs.add_suppression(Suppression::Term(ResolvedLeaf::Named(hidden)))
        .unwrap();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf_with_references(&rdf, &refs).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    for indexed in [false, true] {
        let mut config = AttachmentRelations {
            dictionary: Some(("urn:def", &rdf, stored)),
            ..relations(indexed)
        };
        config.search = None;
        config.values = Some((
            "urn:value",
            [TypedValue::Integer(7), TypedValue::Integer(8)],
        ));
        let query = |config, text| {
            query_gts_attachments(
                &bytes,
                b"public",
                GtsReadLimits::DEFAULT,
                &SignatureInputs::default(),
                config,
                text,
            )
            .unwrap()
        };
        let reply = query(config, "SELECT ?n { ?n <urn:def> ?d . ?n <urn:value> ?v }");
        assert_eq!(rows(reply.result).len(), 1);
        assert_eq!(reply.evidence.values.unwrap().rows.len(), 1);
        config.dictionary = Some(("urn:def", &rdf, datatype));
        let reply = query(
            config,
            "SELECT ?n { <urn:doc> <urn:has> ?n FILTER(?n = 7) }",
        );
        assert_eq!(rows(reply.result).len(), 1);
        assert_eq!(reply.evidence.dictionary.unwrap().rows.len(), 0);
    }
}

/// A declared digest limits the attachment inventory before search and
/// preserves the independent visibility of its bindings and declaration.
#[test]
fn exact_referent_keeps_other_hidden_bodies_out_of_the_selected_search() {
    let bytes = file(file(Vec::new(), b"hidden", true), b"ababa", false);
    let trust = SignatureInputs::default();
    for indexed in [false, true] {
        let config = relations(indexed);
        let select = |binding| {
            query_gts_attachments(
                &bytes,
                b"public",
                GtsReadLimits::DEFAULT,
                &trust,
                AttachmentRelations { binding, ..config },
                REVERSE,
            )
        };
        let mut query = BindingQuery {
            digest: ValueName::of(b"hidden").digest,
            payload_limit: u64::MAX,
            location_limit: u64::MAX,
        };
        assert_eq!(select(None).unwrap_err().code, "gts-attachment-incomplete");
        assert_eq!(
            select(Some(query)).unwrap_err().code,
            "gts-attachment-incomplete"
        );
        query.digest = ValueName::of(b"ababa").digest;
        let selected = select(Some(query)).unwrap();
        assert_eq!(selected.evidence.targets.len(), 1);
        assert_eq!(selected.evidence.targets[0].digest, query.digest);
        assert_eq!(selected.evidence.bindings, 2);
        assert_eq!(rows(selected.result).len(), 6);
    }
}

#[test]
fn suppression_hides_declarations_separately_and_never_proves_absence() {
    let bytes = file(Vec::new(), b"ababa", true);
    let read = source(&bytes, &SignatureInputs::default());
    let mut config = relations(true);
    let ask = |rows, config| {
        let mut limits = GtsReadLimits::DEFAULT;
        limits.rows = rows;
        query_gts_attachments(
            &bytes,
            b"public",
            limits,
            &SignatureInputs::default(),
            config,
            "ASK { ?o <urn:bind> ?d }",
        )
    };
    assert_eq!(ask(1, config).unwrap_err().code, "rdf-ir-gts-read-limit");
    assert_eq!(
        AttachmentView::prepare(&read, config).unwrap_err().code,
        "gts-attachment-incomplete"
    );
    config.search = None;
    assert_eq!(ask(1, config).unwrap_err().code, "rdf-ir-gts-read-limit");
    assert!(matches!(
        ask(2, config).unwrap().result,
        SparqlResult::Boolean(true)
    ));
    let view = AttachmentView::prepare(&read, config).unwrap();
    assert_eq!(
        view.evidence().targets[0].status,
        AttachmentStatus::Undeclared
    );
    assert_eq!(
        rows(view.query("SELECT * { ?term <urn:bind> ?name }").unwrap()).len(),
        2
    );
    assert!(matches!(
        view.query("ASK { ?term <urn:hit> ?offset }").unwrap(),
        SparqlResult::Boolean(false)
    ));
}

/// A signed source directory must narrow only its own relations. The
/// hidden annotation stays hidden while its attachment remains searchable.
#[test]
fn signed_source_restrictions_preserve_visible_attachment_joins() {
    use purrdf_gts::v2::{SourceIndexFamily as Family, StatementPattern, StatementTest};
    use purrdf_hash::hex;

    let fixtures =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../gts/tests/fixtures/v2/P5");
    let bytes = std::fs::read(fixtures.join("source-index.all.bin")).unwrap();
    let data = purrdf_lex::json::record::read_document(
        &std::fs::read(fixtures.join("source-index.json")).unwrap(),
    )
    .unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["label"].as_str() == Some("all-families"))
        .unwrap();
    let author = &case["read"]["held_keys"][0];
    let key_id = hex::decode_32(author[0].as_str().unwrap()).unwrap();
    let public_key = hex::decode(author[2].as_str().unwrap()).unwrap();
    let trust = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: author[1].as_u64().unwrap(),
            public_key: &public_key,
        }],
    );
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("expected registry 3")
    };
    let [predicate, object] = graph
        .rdf
        .lines()
        .find_map(|line| match line {
            Line::Annotation([_, p, o], _, _) => Some([p, o]),
            _ => None,
        })
        .unwrap();
    let mut terms = RdfFold::default();
    let subject = terms.intern_term(Term::Iri("urn:s".into())).unwrap();
    let run = |indexed, query: &str| {
        let config = AttachmentRelations {
            binding: Some(BindingQuery {
                digest: ValueName::of(b"kayak").digest,
                payload_limit: u64::MAX,
                location_limit: 16,
            }),
            search: Some(AttachmentSearch {
                iri: "urn:hit",
                literal: b"aya",
                probe_limit: 100,
                max_bytes: 5,
                max_matches: 1,
            }),
            statements: Some(StatementRelations {
                occurrence_iri: "urn:occurrence",
                count_iri: "urn:count",
                operands: &graph.rdf,
                pattern: StatementPattern {
                    components: [None; 3],
                    annotation_predicate: Some(predicate),
                    annotation_object: Some(object),
                },
                payload_limit: u64::MAX,
                location_limit: 16,
            }),
            dictionary: Some(("urn:def", &terms, subject)),
            values: Some((
                "urn:value",
                [TypedValue::Integer(6), TypedValue::Integer(8)],
            )),
            binding_iri: "urn:bind",
            indexed,
        };
        query_gts_attachments(
            &bytes,
            b"example",
            GtsReadLimits::DEFAULT,
            &trust,
            config,
            query,
        )
        .unwrap()
    };
    let forward = "SELECT ?at { ?s <urn:bind> ?d . ?d <urn:hit> ?at FILTER NOT EXISTS { ?r <urn:occurrence> ?row } }";
    let reverse = "SELECT ?at { ?d <urn:hit> ?at . ?s <urn:bind> ?d FILTER NOT EXISTS { ?r <urn:occurrence> ?row } }";
    let scan = run(false, forward);
    let selected = run(true, reverse);
    let expected = rows(scan.result);
    assert_eq!(expected, vec![vec![Some(TermValue::integer(1))]]);
    assert_eq!(rows(selected.result), expected);
    assert_eq!(rows(run(false, reverse).result), expected);
    assert_eq!(rows(run(true, forward).result), expected);
    let core = scan.evidence;
    let evidence = selected.evidence;
    let binding = evidence.selection.unwrap();
    let full = core.selection.unwrap();
    assert!(binding.suppressions_examined < full.suppressions_examined);
    let statement = evidence.statements.unwrap();
    assert_eq!(statement.rows.len(), 0);
    assert!(
        statement
            .restrictions
            .iter()
            .any(|r| r.index.family == Family::Adjacency
                && r.test == StatementTest::Incoming
                && r.signer == key_id)
    );
    assert!(
        statement
            .restrictions
            .iter()
            .any(|r| r.index.family == Family::Statement && r.signer == key_id)
    );
    let dictionary = evidence.dictionary.unwrap();
    let values = evidence.values.unwrap();
    assert_eq!(dictionary.rows, core.dictionary.unwrap().rows);
    assert_eq!(values.rows, core.values.unwrap().rows);
    for (restrictions, family) in [
        (binding.restrictions, Family::Binding),
        (binding.suppression_restrictions, Family::Suppression),
        (dictionary.restrictions, Family::Dictionary),
        (values.restrictions, Family::TypedValue),
    ] {
        assert_eq!(restrictions.len(), 1);
        assert_eq!(restrictions[0].index.family, family);
        assert_eq!(restrictions[0].signer, key_id);
    }
}

#[test]
fn signed_absence_spends_no_body_credit_and_recipe_search_crosses_a_chunk_boundary() {
    let signer = composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let public_key = signer.verifying_key().to_bytes();
    let body = b"kayakayak".repeat(128);
    let prefix = write_indexed_blob_segment(
        &body,
        Vec::new(),
        BlobSegmentOptions {
            media_type: None,
            compression: None,
            indexes: BlobIndexes::AllApplicable,
            law: SummaryLaw::ExclusionAttested,
            signers: &[SigningKeyRef::Composite(&signer)],
            signing: CompositeSigning::Deterministic,
            parity: false,
        },
    )
    .unwrap();
    let ReadGraph::Second(graph) = read(&prefix, ReadCapacity::default()).unwrap() else {
        panic!("expected signed segment");
    };
    let key_id = graph.signatures[0].checks[0].key_id;
    drop(graph);
    let trust = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: 2,
            public_key: &public_key,
        }],
    );
    let bytes = file(prefix, &body, false);
    let mut config = relations(true);
    let view = AttachmentView::prepare(&source(&bytes, &trust), config).unwrap();
    let target = &view.evidence().targets[0];
    assert_eq!(target.digest, ValueName::of(&body).digest);
    assert_eq!(target.coverage, Some(SubstringCoverage::Excluded));
    assert_eq!(target.plan.unwrap().signer, Some(key_id));
    let excluded = rows(view.query(REVERSE).unwrap());
    assert_eq!(excluded, Vec::<Vec<Option<TermValue>>>::new());
    config.indexed = false;
    config.search.as_mut().unwrap().max_bytes = body.len();
    let view = AttachmentView::prepare(&source(&bytes, &trust), config).unwrap();
    assert_eq!(rows(view.query(FORWARD).unwrap()), excluded);
    assert_eq!(
        view.evidence().targets[0].coverage,
        Some(SubstringCoverage::Scanned {
            body_bytes: body.len() as u64
        })
    );

    let body = vec![b'z'; 262_145];
    let input = file(Vec::new(), &body, false);
    let search = AttachmentSearch {
        iri: "urn:hit",
        literal: &body,
        probe_limit: 10,
        max_bytes: body.len(),
        max_matches: 1,
    };
    let view = AttachmentView::prepare(
        &source(&input, &trust),
        AttachmentRelations {
            search: Some(search),
            ..relations(true)
        },
    )
    .unwrap();
    assert!(view.evidence().targets[0].plan.is_none());
    assert_eq!(view.evidence().targets[0].matches, 1);
}

// Keep only the declaration after the opener, with no following witness.
// Restore its link so that the test isolates the unit or recipe finding.
fn isolated_declaration(body: &[u8], rename: Option<[u8; 32]>) -> Vec<u8> {
    use purrdf_gts::v2::Item;
    let mut writer = SegmentWriter::new(Vec::new())
        .unwrap()
        .recording_positions();
    let predecessor = *writer.head().unwrap();
    let first = usize::try_from(writer.position()).unwrap();
    let name = writer.add_chunked_blob(body, None).unwrap();
    let last = writer.take_frame_positions().unwrap().pop().unwrap();
    let mut bytes = writer.into_inner();
    bytes.drain(first..usize::try_from(last.offset).unwrap());
    let frame = &mut bytes[first..];
    if let Some(digest) = rename {
        let at = frame
            .windows(digest.len())
            .position(|w| w == name.digest)
            .unwrap();
        frame[at..at + digest.len()].copy_from_slice(&digest);
    }
    let envelope = Item::first(frame)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let id = envelope
        .check_link(&predecessor, None, core::num::NonZeroU64::new(3).unwrap())
        .computed_identifier
        .unwrap();
    // The last field of an unsigned frame is the empty signature array.
    let end = frame.len() - 1;
    frame[end - id.len()..end].copy_from_slice(&id);
    bytes
}

#[test]
fn failed_unit_check_preserves_the_name_and_never_supplies_search_bytes() {
    let declared = ValueName::of(b"other").digest;
    let bytes = isolated_declaration(b"ababa", Some(declared));
    let trust = SignatureInputs::default();
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("expected the declaration");
    };
    assert!(matches!(
        graph.into_complete_rdf().unwrap_err().failure,
        purrdf_gts::v2::ReadFailure::BlobDigest
    ));
    assert_eq!(
        source(&bytes, &trust).status(&declared),
        AttachmentStatus::Unavailable
    );
    let bytes = file(bytes, b"other", false);
    let view = AttachmentView::prepare(&source(&bytes, &trust), relations(true)).unwrap();
    let target = &view.evidence().targets[0];
    assert_eq!(target.status, AttachmentStatus::Verified);
    assert_eq!(target.matches, 0);
}

#[test]
fn unavailable_recipe_preserves_inventory_and_accepts_a_verified_second_declaration() {
    use purrdf_gts::v2::ReadFailure;
    let body = vec![b'z'; 262_145];
    let prefix = isolated_declaration(&body, None);
    let bytes = bind(
        SegmentWriter::new(prefix).unwrap(),
        ValueName::of(&body).digest,
        false,
    );
    let trust = SignatureInputs::default();
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("expected a missing unit");
    };
    assert!(matches!(
        graph.into_complete_rdf().unwrap_err().failure,
        ReadFailure::MissingUnit(_)
    ));
    let mut config = relations(false);
    config.search.as_mut().unwrap().max_bytes = body.len();
    let inventory = source(&bytes, &trust);
    let metadata = AttachmentView::prepare(
        &inventory,
        AttachmentRelations {
            search: None,
            ..config
        },
    )
    .unwrap();
    assert_eq!(
        metadata.evidence().targets[0].status,
        AttachmentStatus::Unavailable
    );
    assert_eq!(
        AttachmentView::prepare(&inventory, config)
            .unwrap_err()
            .code,
        "gts-attachment-incomplete"
    );
    drop(inventory);
    let mut writer = SegmentWriter::new(bytes).unwrap();
    writer.add_blob(&body, None).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let result = AttachmentView::prepare(&source(&bytes, &trust), config).unwrap();
    assert_eq!(
        result.evidence().targets[0].status,
        AttachmentStatus::Verified
    );
    assert_eq!(result.evidence().targets[0].matches, 0);
}
