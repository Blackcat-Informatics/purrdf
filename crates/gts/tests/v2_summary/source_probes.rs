// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native selection from verified source occurrence indexes.

use core::num::NonZeroUsize;

use purrdf_gts::v2::forward::{Event, FrameFoldChange, ResultCursor, Stream};
use purrdf_gts::v2::{
    FrameField, FrameRecordFinding, FrameType, Item, PostingGroup, ReadCapacity, ReadGraph,
    ReadLimits, SegmentWriter, SourceIndex, SourceIndexFamily, SummaryClaim, SummaryLaw, TermKey,
    TermKeyForm, read,
};
use purrdf_lex::cbor::{self, Value, head};
use purrdf_lex::json;

use super::{
    SOURCE_ALL, SOURCE_INDEX, SOURCE_OMITTED, STRING_INDEX, fixture_frame, offset_of_nth_frame,
    source_claims_forward, substring_fixture, writer,
};

/// The frozen family one term probe proves all three plan decisions.
#[test]
fn binding_source_plans_require_complete_and_authorized_evidence() {
    use purrdf_gts::v2::{
        BindingSourceProbe, BindingSourceRead, HeldKey, Referent, SignatureInputs, SourceDecision,
        ValueName,
    };
    use purrdf_hash::hex::{decode, decode_32};

    let data = json::read(include_str!("../fixtures/v2/P5/source-index.json")).unwrap();
    let cases = data["cases"].as_array().unwrap();
    let named = |label| {
        cases
            .iter()
            .find(|case| case["label"].as_str() == Some(label))
            .unwrap()
    };
    let clear = named("all-families");
    let author = &clear["read"]["held_keys"][0];
    let key_id = decode_32(author[0].as_str().unwrap()).unwrap();
    let public_key = decode(author[2].as_str().unwrap()).unwrap();
    let trust = |trusted| {
        SignatureInputs::new(
            trusted,
            vec![HeldKey {
                key_id,
                algorithm: author[1].as_u64().unwrap(),
                public_key: &public_key,
            }],
        )
    };
    let limits = ReadLimits::default();
    let audience = b"example";
    let test = BindingSourceProbe::TermIri("urn:s");
    let term_case = &clear["result"]["plans"][0];
    let expected = &term_case["plan"];
    assert_eq!(
        TermKey::Iri("urn:s").digest(),
        decode_32(term_case["test"][1].as_str().unwrap()).unwrap()
    );
    let trusted =
        BindingSourceRead::read(SOURCE_ALL, limits, &trust(vec![key_id]), None, audience).unwrap();
    let untrusted =
        BindingSourceRead::read(SOURCE_ALL, limits, &trust(vec![]), None, audience).unwrap();
    let index = trusted.indexes(audience).next().unwrap();
    assert_eq!(index.position + 1, term_case["item"].as_u64().unwrap());
    let payload_bytes = fixture_frame(SOURCE_ALL, FrameType::SourceIndex)
        .payload
        .len() as u64;
    let restrict = trusted
        .select(index, audience, test, payload_bytes, 2)
        .unwrap();
    let order = untrusted
        .select(index, audience, test, u64::MAX, 2)
        .unwrap();
    let identifier = decode_32(expected[4][1].as_str().unwrap()).unwrap();
    assert_eq!(restrict.decision, SourceDecision::Restrict);
    assert_eq!(order.decision, SourceDecision::Order);
    assert_eq!(restrict.signer, Some(key_id));
    assert_eq!(order.signer, None);
    for plan in [&restrict, &order] {
        assert_eq!(plan.index_id, Some(identifier));
        assert_eq!(plan.first_frame, expected[1].as_u64().unwrap());
        assert_eq!(plan.frame_count, expected[2].as_u64().unwrap());
        assert!(
            plan.locations.iter().copied().eq(expected[3]
                .as_array()
                .unwrap()
                .iter()
                .map(|location| [location[0].as_u64().unwrap(), location[1].as_u64().unwrap()]))
        );
    }

    let unrelated = trusted
        .select(
            index,
            audience,
            BindingSourceProbe::TermIri("urn:unrelated"),
            payload_bytes,
            1,
        )
        .unwrap();
    assert_eq!(unrelated.decision, SourceDecision::Restrict);
    assert_eq!(unrelated.locations, [[5, 1]]);

    // Both source bindings name the blob. The unresolved second binding
    // remains a candidate even when the same digest is tested under a different tag.
    let digest = ValueName::of(b"kayak").digest;
    check_binding_selection(&trust(vec![key_id]), digest);
    let referent_cases: &[(Referent, &[[u64; 2]])] = &[
        (Referent::Blob(digest), &[[5, 0], [5, 1]]),
        (Referent::Frame(digest), &[[5, 1]]),
        (Referent::State(digest), &[[5, 1]]),
    ];
    for (referent, locations) in referent_cases {
        let plan = trusted
            .select(
                index,
                audience,
                BindingSourceProbe::Referent(referent),
                payload_bytes,
                locations.len() as u64,
            )
            .unwrap();
        assert_eq!(plan.decision, SourceDecision::Restrict);
        assert_eq!(plan.locations.as_slice(), *locations);
        assert_eq!(plan.index_id, Some(identifier));
        assert_eq!(plan.signer, Some(key_id));
    }

    let sealed_case = named("sealed-prefix");
    assert_eq!(sealed_case["result"]["plan"][0].as_str(), Some("scan"));
    assert_eq!(
        TermKey::Iri("urn:s").digest(),
        decode_32(sealed_case["test"][1].as_str().unwrap()).unwrap()
    );
    let sealed = BindingSourceRead::read(
        include_bytes!("../fixtures/v2/P5/source-index.sealed.bin"),
        limits,
        &SignatureInputs::default(),
        None,
        audience,
    )
    .unwrap();
    let sealed_position = sealed_case["result"]["item"].as_u64().unwrap() - 1;
    let sealed_index = sealed
        .indexes(audience)
        .find(|entry| entry.position == sealed_position)
        .unwrap();
    for scan in [
        sealed
            .select(sealed_index, audience, test, u64::MAX, u64::MAX)
            .unwrap(),
        trusted.select(index, audience, test, u64::MAX, 1).unwrap(),
        trusted
            .select(index, audience, test, payload_bytes - 1, u64::MAX)
            .unwrap(),
        trusted
            .select(index, b"other", test, u64::MAX, u64::MAX)
            .unwrap(),
    ] {
        assert_eq!(scan.decision, SourceDecision::Scan);
        assert_eq!((scan.first_frame, scan.frame_count), (0, 0));
        assert_eq!(scan.locations, [] as [[u64; 2]; 0]);
        assert_eq!((scan.index_id, scan.signer), (None, None));
    }

    let forward = |file, limits, signatures| {
        BindingSourceRead::read_forward(file, NonZeroUsize::MIN, limits, signatures, None, audience)
            .unwrap()
    };
    let held = forward(SOURCE_ALL, limits, trust(vec![key_id]));
    assert_eq!(held.indexes(audience).next(), Some(index));
    assert_eq!(
        held.select(index, audience, test, payload_bytes, 2)
            .unwrap(),
        restrict
    );
    assert_eq!(
        held.select(
            index,
            audience,
            BindingSourceProbe::TermIri("urn:unrelated"),
            payload_bytes,
            1,
        )
        .unwrap(),
        unrelated
    );
    for inputs in [trust(Vec::new()), SignatureInputs::default()] {
        assert_eq!(
            forward(SOURCE_ALL, limits, inputs)
                .select(index, audience, test, payload_bytes, 2)
                .unwrap(),
            order
        );
    }
    let scan = held
        .select(index, b"other", test, payload_bytes, 2)
        .unwrap();
    assert_eq!(scan.decision, SourceDecision::Scan);
    assert_eq!(held.indexes(b"other").count(), 0);
    assert_eq!(
        held.select(index, audience, test, payload_bytes - 1, 2)
            .unwrap(),
        scan
    );
    assert_eq!(
        held.select(index, audience, test, payload_bytes, 1)
            .unwrap(),
        scan
    );

    // The final signature covers the postings. Replacing only its last
    // byte preserves the compared interval, but removes exclusion authority.
    let mut changed = SOURCE_ALL.to_vec();
    *changed.last_mut().unwrap() ^= 1;
    for (file, authentic) in [(&changed[..], false), (SOURCE_OMITTED, true)] {
        let keys = trust(vec![key_id]);
        let ReadGraph::Second(graph) =
            purrdf_gts::v2::read_with_limits_and_signature_inputs(file, limits, &keys).unwrap()
        else {
            panic!("generation 2")
        };
        graph.require_current_registry().unwrap();
        let signature = graph.signatures.last().unwrap().checks.last().unwrap();
        assert_eq!(signature.authenticated, authentic);
        if !authentic {
            assert!(matches!(
                signature.status,
                purrdf_gts::v2::SignatureStatus::Invalid(_)
            ));
        }
        let whole = BindingSourceRead::read(file, limits, &keys, None, audience).unwrap();
        let fragmented = forward(file, limits, keys);
        for source in [&whole, &fragmented] {
            let entry = source.indexes(audience).next().unwrap();
            let result = source
                .select(entry, audience, test, payload_bytes, 2)
                .unwrap();
            if authentic {
                assert_eq!(entry.comparison, SummaryClaim::Contradicted);
                assert_eq!(result, scan);
            } else {
                assert_eq!(entry, index);
                assert_eq!(result, order);
            }
        }
    }
    let torn = forward(
        &SOURCE_ALL[..SOURCE_ALL.len() - 1],
        limits,
        trust(vec![key_id]),
    );
    assert_eq!(torn.indexes(audience).count(), 0);
    assert_eq!(
        torn.select(index, audience, test, payload_bytes, 2)
            .unwrap(),
        scan
    );

    // The complete prefix ends at the selected index, before the next family.
    let end = offset_of_nth_frame(SOURCE_ALL, SOURCE_INDEX, 1);
    let mut total = 0;
    let mut items = &SOURCE_ALL[..end];
    while let Some(item) = Item::first(items).unwrap() {
        if let Some(frame) = item.frame().unwrap() {
            total +=
                head::read_argument(&mut frame.field(FrameField::DecodedLength), head::UNSIGNED)
                    .unwrap();
        }
        items = &items[item.bytes().len()..];
    }
    let mut bounded = limits;
    bounded.second_generation.payload.decoded_bytes_per_read = total;
    let prefix = forward(&SOURCE_ALL[..end], bounded, trust(vec![key_id]));
    assert_eq!(
        prefix
            .select(index, audience, test, payload_bytes, 2)
            .unwrap(),
        order
    );
    assert_eq!(
        forward(SOURCE_ALL, bounded, trust(vec![key_id]))
            .indexes(audience)
            .count(),
        0
    );
}

/// A caller depth cap refuses the enclosing frame before it can supply
/// selection evidence. The format bound still ends the read with an empty
/// directory, and first-generation dispatch ignores the v2 ceiling.
#[test]
fn forward_selection_honors_the_caller_item_depth() {
    use purrdf_gts::v2::{BindingSourceRead, ReadFailure, SignatureInputs};

    let limits = |depth| {
        let mut limits = ReadLimits::default();
        limits.second_generation_nesting_depth = depth;
        limits
    };
    let read = |file, depth, fragment| {
        BindingSourceRead::read_forward(
            file,
            fragment,
            limits(depth),
            SignatureInputs::default(),
            None,
            b"example",
        )
    };
    let signatures = SignatureInputs::default();
    let exact_whole =
        BindingSourceRead::read(SOURCE_ALL, limits(5), &signatures, None, b"example").unwrap();
    assert_eq!(exact_whole.indexes(b"example").count(), 1);
    for limit in [4, 0] {
        let refusal =
            BindingSourceRead::read(SOURCE_ALL, limits(limit), &signatures, None, b"example")
                .unwrap_err();
        assert!(matches!(
            refusal.failure,
            ReadFailure::ItemDepth { required, limit: admitted, .. }
                if admitted == limit && required == limit + 1
        ));
    }
    for fragment in [
        NonZeroUsize::MIN,
        NonZeroUsize::new(SOURCE_ALL.len()).unwrap(),
    ] {
        // The terms frame's envelope reaches depth five.
        let exact = read(SOURCE_ALL, 5, fragment).unwrap();
        assert!(
            exact
                .indexes(b"example")
                .eq(exact_whole.indexes(b"example"))
        );
        for (limit, offset) in [(4, 11..166), (0, 0..1)] {
            assert!(matches!(
                read(SOURCE_ALL, limit, fragment),
                Err(ReadFailure::ItemDepth { required, limit: admitted, cause })
                    if admitted == limit && required == limit + 1 && offset.contains(&cause.offset())
            ));
        }
    }

    let mut beyond_wire_depth = SOURCE_ALL.to_vec();
    let wire_depth = ReadLimits::default().second_generation_nesting_depth;
    beyond_wire_depth.extend(std::iter::repeat_n(0x81, wire_depth));
    beyond_wire_depth.push(0);
    assert_eq!(
        read(&beyond_wire_depth, wire_depth, NonZeroUsize::MIN)
            .unwrap()
            .indexes(b"example")
            .count(),
        0
    );

    // The first map announces generation one and uses separate admission.
    let legacy = [0xa1, 0x61, b'v', 1];
    assert_eq!(
        read(&legacy, 0, NonZeroUsize::MIN)
            .unwrap()
            .indexes(b"example")
            .count(),
        0
    );
}

/// Family one keeps repeated source occurrences independent of resolution,
/// duplicate reduction and suppression in the file fold.
#[test]
fn binding_source_plans_keep_repeated_bindings_and_suppressed_declarations() {
    use purrdf_gts::v2::{
        Binding, BindingSourceProbe, BindingSourceRead, PackMember, PayloadReuse, RdfFold,
        ReferenceFold, Referent, ResolvedLeaf, ResolvedReferent, SignatureInputs, SourceDecision,
        Suppression, Term, ValueName, binding_referent_key, binding_term_key, blob_declaration_key,
    };

    let bytes = b"bound blob";
    let name = ValueName::of(bytes);
    let referent = Referent::Blob(name.digest);
    let iri = "bound name";
    let mut rdf = RdfFold::default();
    let term = rdf.intern_term(Term::Iri(iri.into())).unwrap();
    let binding = Binding {
        term: ResolvedLeaf::Named(term),
        referent,
    };
    let mut references = ReferenceFold::default();
    references.bindings.push(binding);
    let mut writer = SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(0, 0)).unwrap();
    writer.add_external_blob(name, None).unwrap();
    writer
        .add_pack(
            &[
                PackMember::Chunk(b"the preceding member"),
                PackMember::Blob {
                    bytes,
                    media_type: None,
                },
            ],
            NonZeroUsize::new(64).unwrap(),
        )
        .unwrap();
    writer.add_rdf_with_references(&rdf, &references).unwrap();
    references
        .add_suppression(Suppression::Blob(name.digest))
        .unwrap();
    writer.add_rdf_with_references(&rdf, &references).unwrap();

    let declaration_key = blob_declaration_key(&name.digest);
    let term_key = binding_term_key(&TermKey::Iri(iri).digest());
    let referent_key = binding_referent_key(&referent);
    let mut postings = [
        (declaration_key, 0, 0),
        (declaration_key, 1, 1),
        (term_key, 3, 0),
        (term_key, 5, 0),
        (referent_key, 3, 0),
        (referent_key, 5, 0),
    ];
    postings.sort_unstable();
    writer
        .add_source_index(&SourceIndex {
            family: SourceIndexFamily::Binding,
            law: SummaryLaw::Candidate,
            first_frame: 0,
            frame_count: 7,
            groups: postings
                .into_iter()
                .map(|(key, position, ordinal)| PostingGroup {
                    key: key.to_vec(),
                    position,
                    ordinals: vec![ordinal],
                })
                .collect(),
        })
        .unwrap();
    writer.add_commit().unwrap();
    let file = writer.into_inner();
    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("a generation two file")
    };
    assert_eq!(graph.references.bindings, references.bindings);
    assert_eq!(
        graph.references.referents.get(&referent),
        Some(&ResolvedReferent::Blob(name))
    );
    assert!(graph.references.visible.hides_blob(&name.digest));

    let audience = b"example";
    let mut limits = ReadLimits::default();
    limits.second_generation.formed_bytes = 0;
    let sources =
        BindingSourceRead::read(&file, limits, &SignatureInputs::default(), None, audience)
            .unwrap();
    let index = sources.indexes(audience).next().unwrap();
    let forward = BindingSourceRead::read_forward(
        &file,
        NonZeroUsize::MIN,
        ReadLimits::default(),
        SignatureInputs::default(),
        None,
        audience,
    )
    .unwrap();
    assert!(sources.indexes(audience).eq(forward.indexes(audience)));
    for (probe, expected) in [
        (BindingSourceProbe::TermIri(iri), [[3, 0], [5, 0]]),
        (BindingSourceProbe::Referent(&referent), [[3, 0], [5, 0]]),
        (
            BindingSourceProbe::Declaration(&name.digest),
            [[0, 0], [1, 1]],
        ),
    ] {
        let plan = sources.select(index, audience, probe, u64::MAX, 2).unwrap();
        assert_eq!(
            forward.select(index, audience, probe, u64::MAX, 2).unwrap(),
            plan
        );
        assert_eq!(plan.decision, SourceDecision::Order);
        assert_eq!(plan.locations, expected);
        let scan = sources.select(index, audience, probe, u64::MAX, 1).unwrap();
        assert_eq!(
            forward.select(index, audience, probe, u64::MAX, 1).unwrap(),
            scan
        );
        assert_eq!(scan.decision, SourceDecision::Scan);
        assert_eq!((scan.first_frame, scan.frame_count), (0, 0));
        assert_eq!(scan.locations, [] as [[u64; 2]; 0]);
        assert_eq!((scan.index_id, scan.signer), (None, None));
    }
}

/// A residual in a signed binding interval stays eligible. A later
/// segment outside the index can still supply the requested referent
/// and its suppression even without a declaration.
fn check_binding_selection(signatures: &purrdf_gts::v2::SignatureInputs<'_>, original: [u8; 32]) {
    use purrdf_gts::v2::{
        AttachmentRead, Binding, BindingQuery, RdfFold, ReferenceFold, Referent, ResolvedLeaf,
        SourceRestriction, Term, ValueName,
    };
    let mut rdf = RdfFold::default();
    let term = rdf.intern_term(Term::Iri("urn:later".into())).unwrap();
    let mut references = ReferenceFold::default();
    let digest = ValueName::of(b"later").digest;
    references.bindings.push(Binding {
        term: ResolvedLeaf::Named(term),
        referent: Referent::Blob(digest),
    });
    references
        .add_suppression(purrdf_gts::v2::Suppression::Blob(digest))
        .unwrap();
    let mut writer = SegmentWriter::new(SOURCE_ALL.to_vec()).unwrap();
    writer.add_rdf_with_references(&rdf, &references).unwrap();
    writer.add_commit().unwrap();
    let image = writer.into_inner();
    let read =
        AttachmentRead::read_indexed(&image, ReadLimits::default(), signatures, None, b"example")
            .unwrap()
            .unwrap();
    for (name, hits, examined) in [(digest, 1, 2), (original, 2, 3)] {
        let probe = |payload_limit| {
            read.select_bindings(BindingQuery {
                digest: name,
                payload_limit,
                location_limit: 2,
            })
            .unwrap()
        };
        let selected = probe(u64::MAX);
        let scan = probe(0);
        assert_eq!(selected.terms, scan.terms);
        assert_eq!(selected.terms.len(), hits);
        assert_eq!(selected.coverage.examined, examined);
        assert_eq!(selected.coverage.restrictions.len(), 1);
        let restriction = &selected.coverage.restrictions[0];
        assert_eq!(restriction.index.segment, 0);
        let fields = purrdf_testkit::error_capture::Capture::read(restriction);
        assert!(
            matches!(fields.field("revision"),purrdf_hash::error::ErrorValue::Unsigned(n) if n==u128::from(restriction.index.revision))
        );
        assert_eq!(fields.child("law").code, "gts-summary-exclusion-attested");
        assert_eq!(fields.child("comparison").code, "gts-summary-verified");
        assert_eq!(scan.coverage.restrictions, [] as [SourceRestriction; 0]);
        assert_eq!(scan.coverage.examined, 3);
        assert_eq!(
            selected.coverage.suppression_offset,
            scan.coverage.suppression_offset
        );
        assert_eq!(
            selected.coverage.suppression_offset.is_some(),
            name == digest
        );
        assert_eq!(selected.coverage.suppressions_examined, 1);
        assert_eq!(selected.coverage.suppression_restrictions.len(), 1);
        assert_eq!(selected.coverage.suppression_restrictions[0].locations, 0);
        assert_eq!(scan.coverage.suppressions_examined, 2);
        assert_eq!(
            scan.coverage.suppression_restrictions,
            [] as [SourceRestriction; 0]
        );
    }
}

/// Equal blank labels in byte-identical segments still name different terms.
#[test]
fn binding_source_blank_probes_require_the_original_segment() {
    use purrdf_gts::v2::{
        Binding, BindingSourceProbe, BindingSourceRead, PayloadReuse, RdfFold, ReferenceFold,
        Referent, ResolvedLeaf, SignatureInputs, SourceDecision, Term, binding_referent_key,
        binding_term_key,
    };

    // The writer assigns the first blank the arrival label for local term zero.
    let label = 0_u64.to_be_bytes();
    let mut rdf = RdfFold::default();
    let term = rdf
        .intern_term(Term::Blank {
            segment: 0,
            label: label.as_slice().into(),
        })
        .unwrap();
    let referent = Referent::Frame([0x47; 32]);
    let mut refs = ReferenceFold::default();
    refs.bindings.push(Binding {
        term: ResolvedLeaf::Named(term),
        referent,
    });
    let mut writer = SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(0, 0)).unwrap();
    writer.add_rdf_with_references(&rdf, &refs).unwrap();
    let mut posting_keys = [
        binding_term_key(&TermKey::Blank(&label).digest()),
        binding_referent_key(&referent),
    ];
    posting_keys.sort_unstable();
    writer
        .add_source_index(&SourceIndex {
            family: SourceIndexFamily::Binding,
            law: SummaryLaw::Candidate,
            first_frame: 0,
            frame_count: 2,
            groups: posting_keys
                .into_iter()
                .map(|key| PostingGroup {
                    key: key.to_vec(),
                    position: 1,
                    ordinals: vec![0],
                })
                .collect(),
        })
        .unwrap();
    writer.add_commit().unwrap();
    let segment = writer.into_inner();
    let file = [segment.as_slice(), segment.as_slice()].concat();
    let mut limits = ReadLimits::default();
    limits.second_generation.payload.decoded_bytes_per_frame = 128;
    let audience = b"example";
    let sources =
        BindingSourceRead::read(&file, limits, &SignatureInputs::default(), None, audience)
            .unwrap();
    let indexes: Vec<_> = sources.indexes(audience).collect();
    let [first, second] = indexes.as_slice() else {
        panic!("one index in each occurrence of the segment");
    };
    assert_eq!((first.segment, second.segment), (0, 1));
    for (index, segment) in [(*first, 0), (*second, 1)] {
        let matching = sources
            .select(
                index,
                audience,
                BindingSourceProbe::TermBlank {
                    segment,
                    label: &label,
                },
                u64::MAX,
                1,
            )
            .unwrap();
        assert_eq!(matching.decision, SourceDecision::Order);
        assert_eq!(matching.locations, [[1, 0]]);
    }
    let probe = |segment, label| {
        sources
            .select(
                *first,
                audience,
                BindingSourceProbe::TermBlank { segment, label },
                u64::MAX,
                1,
            )
            .unwrap()
    };
    assert_eq!(probe(1, &label).decision, SourceDecision::Scan);
    // The two-byte byte-string head makes these 128 and 129 encoded bytes.
    let absent = probe(0, &[0; 84]);
    assert_eq!(absent.decision, SourceDecision::Order);
    assert_eq!(absent.locations, [] as [[u64; 2]; 0]);
    let refused = probe(0, &[0; 85]);
    assert_eq!(refused.decision, SourceDecision::Scan);
    assert_eq!((refused.index_id, refused.signer), (None, None));
}

/// Binding probes use byte-exact literal identities and admit shared triple
/// components just once. A nested blank still belongs to its original segment.
#[test]
fn binding_source_probes_admit_literal_and_triple_definitions() {
    use purrdf_gts::v2::{
        Binding, BindingSourceProbe, BindingSourceRead, LiteralDirection, PayloadReuse, RdfFold,
        ReferenceFold, Referent, ResolvedLeaf, SignatureInputs, SourceDecision, Term,
        binding_referent_key, binding_term_key,
    };

    let iri = "urn:p";
    let lexical = "a";
    let language = "EN";
    let literal_key = TermKey::Literal {
        lexical,
        form: TermKeyForm::LanguageLtr,
        annotation: language,
    }
    .digest();
    let iri_key = TermKey::Iri(iri).digest();
    let referent = Referent::Frame([0x47; 32]);
    let mut fold = RdfFold::default();
    let predicate = fold.intern_term(Term::Iri(iri.into())).unwrap();
    let literal = fold
        .intern_term(Term::Language {
            lexical: lexical.into(),
            language: language.into(),
            direction: Some(LiteralDirection::LeftToRight),
        })
        .unwrap();
    let triple = fold
        .intern_term(Term::Triple([predicate, predicate, literal]))
        .unwrap();
    let typed = fold
        .intern_term(Term::Typed {
            lexical: lexical.into(),
            datatype: predicate,
        })
        .unwrap();
    let mut references = ReferenceFold::default();
    for term in [literal, triple, typed] {
        references.bindings.push(Binding {
            term: ResolvedLeaf::Named(term),
            referent,
        });
    }
    let mut writer = SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(0, 0))
        .unwrap()
        .recording_positions();
    writer.add_rdf_with_references(&fold, &references).unwrap();
    let frames = writer.take_frame_positions().unwrap();
    let frame_count = frames.len() as u64;
    let position = frames
        .iter()
        .position(|frame| frame.frame_type == FrameType::Bindings)
        .unwrap() as u64;
    let typed_key = TermKey::Literal {
        lexical,
        form: TermKeyForm::Typed,
        annotation: iri,
    }
    .digest();
    let triple_key = TermKey::Triple([iri_key, iri_key, literal_key]).digest();
    let mut postings = [
        (binding_term_key(&literal_key), vec![0]),
        (binding_term_key(&triple_key), vec![1]),
        (binding_term_key(&typed_key), vec![2]),
        (binding_referent_key(&referent), vec![0, 1, 2]),
    ];
    postings.sort_unstable_by_key(|(key, _)| *key);
    writer
        .add_source_index(&SourceIndex {
            family: SourceIndexFamily::Binding,
            law: SummaryLaw::Candidate,
            first_frame: 0,
            frame_count,
            groups: postings
                .into_iter()
                .map(|(key, ordinals)| PostingGroup {
                    key: key.to_vec(),
                    position,
                    ordinals,
                })
                .collect(),
        })
        .unwrap();
    writer.add_commit().unwrap();
    let file = writer.into_inner();
    let audience = b"example";
    let source = |ceiling, nesting| {
        let mut limits = ReadLimits::default();
        limits.second_generation.payload.decoded_bytes_per_frame = ceiling;
        limits.second_generation.formed_bytes = 0;
        limits.second_generation_nesting_depth = nesting;
        BindingSourceRead::read(&file, limits, &SignatureInputs::default(), None, audience).unwrap()
    };
    // 40 bytes for the tuple, 104 for the triple, 8 for the shared IRI
    // and 39 for the literal. The annotation digest is already in the 39.
    let sources = source(191, 20);
    let shorter = source(190, 20);
    let plan = |sources: &BindingSourceRead<'_>, fold: &RdfFold, term| {
        sources
            .select(
                sources.indexes(audience).next().unwrap(),
                audience,
                BindingSourceProbe::Term { fold, term },
                u64::MAX,
                1,
            )
            .unwrap()
    };
    for (term, ordinal) in [(literal, 0), (triple, 1), (typed, 2)] {
        let selected = plan(&sources, &fold, term);
        assert_eq!(selected.decision, SourceDecision::Order);
        assert_eq!(selected.locations, [[position, ordinal]]);
    }
    let shared_datatype = fold
        .intern_term(Term::Triple([predicate, predicate, typed]))
        .unwrap();
    let absent = plan(&sources, &fold, shared_datatype);
    assert_eq!(absent.decision, SourceDecision::Order);
    assert_eq!(absent.locations, [] as [[u64; 2]; 0]);
    // The 40-byte tuple and 39-byte literal leave 112 bytes for the
    // datatype IRI definition whose two headers and tag take four bytes.
    for (len, expected) in [(108, SourceDecision::Order), (109, SourceDecision::Scan)] {
        let text = format!("urn:{}", "x".repeat(len - 4));
        let datatype = fold.intern_term(Term::Iri(text.into())).unwrap();
        let typed = fold
            .intern_term(Term::Typed {
                lexical: lexical.into(),
                datatype,
            })
            .unwrap();
        let selected = plan(&sources, &fold, typed);
        assert_eq!(selected.decision, expected);
        assert_eq!(selected.locations, [] as [[u64; 2]; 0]);
    }
    assert_eq!(plan(&shorter, &fold, triple).decision, SourceDecision::Scan);
    assert_eq!(plan(&shorter, &fold, literal).locations, [[position, 0]]);
    assert_eq!(
        plan(&sources, &RdfFold::default(), literal).decision,
        SourceDecision::Scan
    );

    for (language, direction) in [
        ("en", Some(LiteralDirection::LeftToRight)),
        ("EN", Some(LiteralDirection::RightToLeft)),
    ] {
        let other = fold
            .intern_term(Term::Language {
                lexical: lexical.into(),
                language: language.into(),
                direction,
            })
            .unwrap();
        let absent = plan(&sources, &fold, other);
        assert_eq!(absent.decision, SourceDecision::Order);
        assert_eq!(absent.locations, [] as [[u64; 2]; 0]);
    }
    let ample = source(4096, 20);
    for (segment, expected) in [(0, SourceDecision::Order), (1, SourceDecision::Scan)] {
        let blank = fold
            .intern_term(Term::Blank {
                segment,
                label: b"x".as_slice().into(),
            })
            .unwrap();
        let nested = fold
            .intern_term(Term::Triple([blank, predicate, triple]))
            .unwrap();
        let absent = plan(&ample, &fold, nested);
        assert_eq!(absent.decision, expected);
        assert_eq!(absent.locations, [] as [[u64; 2]; 0]);
    }
    let mut deep = literal;
    for _ in 0..18 {
        deep = fold
            .intern_term(Term::Triple([predicate, predicate, deep]))
            .unwrap();
    }
    assert_eq!(plan(&ample, &fold, deep).decision, SourceDecision::Order);
    let too_deep = fold
        .intern_term(Term::Triple([predicate, predicate, deep]))
        .unwrap();
    assert_eq!(plan(&ample, &fold, too_deep).decision, SourceDecision::Scan);
}

fn assert_frozen_source_plan(plan: &purrdf_gts::v2::SourcePlan, expected: &json::Value) {
    use purrdf_hash::hex::decode_32;

    let digest = |tagged: &json::Value| {
        assert_eq!(tagged[0].as_u64(), Some(2));
        Some(decode_32(tagged[1].as_str().unwrap()).unwrap())
    };
    assert_eq!(Some(plan.decision.label()), expected[0].as_str());
    assert_eq!(Some(plan.first_frame), expected[1].as_u64());
    assert_eq!(Some(plan.frame_count), expected[2].as_u64());
    assert!(
        plan.locations.iter().copied().eq(expected[3]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| [pair[0].as_u64().unwrap(), pair[1].as_u64().unwrap()]))
    );
    assert_eq!(plan.index_id, digest(&expected[4]));
    assert_eq!(plan.signer, digest(&expected[5]));
}

fn frozen_source_term_digest(
    fold: &purrdf_gts::v2::RdfFold,
    id: purrdf_gts::v2::TermId,
) -> [u8; 32] {
    use purrdf_gts::v2::Term;

    let key = match fold.term(id).unwrap() {
        Term::Iri(iri) => TermKey::Iri(iri),
        Term::Blank { label, .. } => TermKey::Blank(label),
        Term::Typed { lexical, datatype } => {
            let Some(Term::Iri(iri)) = fold.term(*datatype) else {
                panic!("the fixture's literal has a datatype IRI");
            };
            TermKey::Literal {
                lexical,
                form: TermKeyForm::Typed,
                annotation: iri,
            }
        }
        Term::Triple(components) => {
            TermKey::Triple(components.map(|term| frozen_source_term_digest(fold, term)))
        }
        _ => panic!("the fixture's source terms are IRIs, blanks, typed literals or triples"),
    };
    key.digest()
}

/// The frozen statement index selects the nested target at its immediate slot,
/// along with reifier, exact target, component and annotation occurrences.
#[test]
fn statement_source_probes_select_the_frozen_occurrences() {
    use purrdf_gts::v2::{
        HeldKey, Line, SignatureInputs, SourceDecision, SourceIndexRequest, SourceSelectionProbe,
        StatementComponent, StatementSourceProbe, StatementSourceRead, Term, select_source_index,
    };
    use purrdf_hash::hex::{decode, decode_32};

    let ReadGraph::Second(graph) = read(SOURCE_ALL, ReadCapacity::default()).unwrap() else {
        panic!("the fixture is a generation two file");
    };
    let mut fold = graph.rdf;
    let (reifier, target, binding_graph) = fold
        .lines()
        .find_map(|line| match line {
            Line::ReifierBinding([reifier, target], graph) => Some((reifier, target, graph)),
            _ => None,
        })
        .unwrap();
    let (annotated, predicate, object, annotation_graph) = fold
        .lines()
        .find_map(|line| match line {
            Line::Annotation([reifier, predicate, object], _, graph) => {
                Some((reifier, predicate, object, graph))
            }
            _ => None,
        })
        .unwrap();
    let Some(Term::Triple(components)) = fold.term(target) else {
        panic!("the reifier binds a quoted triple");
    };
    let [subject, relation, nested] = *components;
    assert!(matches!(fold.term(nested), Some(Term::Triple(_))));
    let unrelated = fold.intern_term(Term::Iri("urn:unrelated".into())).unwrap();

    let audience = b"example";
    let limits = ReadLimits::default();
    let signatures = SignatureInputs::default();
    let sources =
        StatementSourceRead::read(SOURCE_ALL, limits, &signatures, None, audience).unwrap();
    let index = sources.indexes(audience).next().unwrap();
    let forward = StatementSourceRead::read_forward(
        SOURCE_ALL,
        NonZeroUsize::MIN,
        limits,
        SignatureInputs::default(),
        None,
        audience,
    )
    .unwrap();
    assert!(sources.indexes(audience).eq(forward.indexes(audience)));
    assert_eq!(
        (index.family, index.revision, index.position + 1),
        (SourceIndexFamily::Statement, 1, 10)
    );
    let data = json::read(include_str!("../fixtures/v2/P5/source-index.json")).unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("all-families"))
        .unwrap();
    let frozen = case["result"]["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plan| plan["item"].as_u64() == Some(10))
        .unwrap();
    assert_eq!(
        index.identifier,
        decode_32(frozen["plan"][4][1].as_str().unwrap()).unwrap()
    );
    assert_eq!(index.first_frame, frozen["plan"][1].as_u64().unwrap());
    assert_eq!(index.frame_count, frozen["plan"][2].as_u64().unwrap());

    let component = |slot, term| StatementSourceProbe::Component { slot, term };
    let author = &case["read"]["held_keys"][0];
    let key_id = decode_32(author[0].as_str().unwrap()).unwrap();
    let public_key = decode(author[2].as_str().unwrap()).unwrap();
    let inputs = || {
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: author[1].as_u64().unwrap(),
                public_key: &public_key,
            }],
        )
    };
    let trusted_whole =
        StatementSourceRead::read(SOURCE_ALL, limits, &inputs(), None, audience).unwrap();
    let trusted_forward = StatementSourceRead::read_forward(
        SOURCE_ALL,
        NonZeroUsize::MIN,
        limits,
        inputs(),
        None,
        audience,
    )
    .unwrap();
    let signed_plans = case["result"]["plans"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|plan| plan["item"].as_u64() == Some(10));
    assert_eq!(signed_plans.clone().count(), 2);
    for frozen in signed_plans {
        let test = &frozen["test"];
        assert_eq!(test[0].as_str(), Some("part"));
        let (slot, term) = match test[1].as_u64() {
            Some(0) => (StatementComponent::Subject, predicate),
            Some(2) => (StatementComponent::Object, nested),
            _ => panic!("the fixture queries subject and object slots"),
        };
        assert_eq!(
            frozen_source_term_digest(&fold, term),
            decode_32(test[2].as_str().unwrap()).unwrap()
        );
        let probe = component(slot, term);
        let location_limit = frozen["plan"][3].as_array().unwrap().len() as u64;
        let trusted = trusted_whole
            .select(index, audience, &fold, probe, u64::MAX, location_limit)
            .unwrap();
        assert_frozen_source_plan(&trusted, &frozen["plan"]);
        let request = SourceIndexRequest {
            segment: index.segment,
            position: index.position,
            probe: SourceSelectionProbe::Statement(&fold, probe),
            payload_limit: u64::MAX,
            location_limit,
        };
        let selected =
            select_source_index(SOURCE_ALL, limits, &inputs(), None, audience, request).unwrap();
        assert_eq!(selected.plan, trusted);
        let unbound = SourceIndexRequest {
            probe: SourceSelectionProbe::Unbound(SourceIndexFamily::Statement),
            ..request
        };
        let scan =
            select_source_index(SOURCE_ALL, limits, &inputs(), None, audience, unbound).unwrap();
        assert_eq!(scan.plan.decision, SourceDecision::Scan);
        assert_eq!(
            trusted_forward
                .select(index, audience, &fold, probe, u64::MAX, location_limit)
                .unwrap(),
            trusted
        );
    }
    let reifier_rows: &[[u64; 2]] = if (reifier, binding_graph) == (annotated, annotation_graph) {
        &[[2, 0], [3, 0]]
    } else {
        &[[2, 0]]
    };
    let tests: &[(StatementSourceProbe, &[[u64; 2]])] = &[
        (
            StatementSourceProbe::Reifier {
                reifier,
                graph: binding_graph,
            },
            reifier_rows,
        ),
        (
            StatementSourceProbe::Reifier {
                reifier,
                graph: Some(unrelated),
            },
            &[],
        ),
        (StatementSourceProbe::Target(target), &[[2, 0]]),
        (component(StatementComponent::Subject, subject), &[[2, 0]]),
        (component(StatementComponent::Subject, unrelated), &[]),
        (
            component(StatementComponent::Predicate, relation),
            &[[2, 0]],
        ),
        (component(StatementComponent::Object, nested), &[[2, 0]]),
        (
            StatementSourceProbe::AnnotationPredicate(predicate),
            &[[3, 0]],
        ),
        (StatementSourceProbe::AnnotationObject(object), &[[3, 0]]),
    ];
    for (probe, expected) in tests {
        let plan = sources
            .select(
                index,
                audience,
                &fold,
                *probe,
                u64::MAX,
                expected.len() as u64,
            )
            .unwrap();
        assert_eq!(plan.decision, SourceDecision::Order);
        assert_eq!(plan.locations, *expected);
        assert_eq!(
            forward
                .select(
                    index,
                    audience,
                    &fold,
                    *probe,
                    u64::MAX,
                    expected.len() as u64
                )
                .unwrap(),
            plan
        );
        assert_eq!(plan.index_id, Some(index.identifier));
    }
    let nested = component(StatementComponent::Object, nested);
    for (probe, payload, locations) in [
        (nested, 0, 1),
        (nested, u64::MAX, 0),
        (StatementSourceProbe::Target(relation), u64::MAX, 1),
        (component(StatementComponent::Subject, target), u64::MAX, 1),
    ] {
        let scan = sources
            .select(index, audience, &fold, probe, payload, locations)
            .unwrap();
        assert_eq!(scan.decision, SourceDecision::Scan);
        assert_eq!(scan.locations, [] as [[u64; 2]; 0]);
    }
    let rejected =
        StatementSourceRead::read(SOURCE_OMITTED, limits, &signatures, None, audience).unwrap();
    let contradicted = rejected.indexes(audience).next().unwrap();
    let scan = rejected
        .select(contradicted, audience, &fold, nested, u64::MAX, 1)
        .unwrap();
    assert_eq!(scan.decision, SourceDecision::Scan);
}

/// Compare signed component intersection and reifier joins with the full fold.
#[test]
fn statement_selection_retains_the_hidden_count_and_nested_target() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::v2::sealing::{SealingInputs, SegmentInput, SegmentKey};
    use purrdf_gts::v2::snapshot::ProjectionVariant;
    use purrdf_gts::v2::{
        Audience, HeldKey, Line, RdfFold, ReadFailure, RecipientWriter, SignatureInputs,
        SourceDecision, StatementPattern, StatementQuery, StatementQueryRead, StatementSourceProbe,
        StatementSourceRead, Term, TripleComponent,
    };
    use purrdf_hash::hex::{decode, decode_32};

    let data = json::read(include_str!("../fixtures/v2/P5/source-index.json")).unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("all-families"))
        .unwrap();
    let author = &case["read"]["held_keys"][0];
    let key_id = decode_32(author[0].as_str().unwrap()).unwrap();
    let public_key = decode(author[2].as_str().unwrap()).unwrap();
    let signatures = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: author[1].as_u64().unwrap(),
            public_key: &public_key,
        }],
    );
    let ReadGraph::Second(graph) = read(SOURCE_ALL, ReadCapacity::default()).unwrap() else {
        panic!("the fixture is a generation two file");
    };
    let statements: Vec<_> = graph
        .rdf
        .lines()
        .filter(|line| matches!(line, Line::ReifierBinding(..) | Line::Annotation(..)))
        .collect();
    let [
        Line::ReifierBinding([reifier, target], _),
        Line::Annotation([annotated, predicate, object], occurrences, _),
    ] = statements.as_slice()
    else {
        panic!("the fixture holds a binding and an annotation");
    };
    assert_eq!(reifier, annotated);
    assert_eq!(
        Some(occurrences.get()),
        case["result"]["annotation_count"].as_u64()
    );
    let Some(Term::Triple([s, p, o])) = graph.rdf.term(*target) else {
        panic!("the target is a triple term");
    };
    let pattern = StatementPattern {
        components: [Some(*s), Some(*p), Some(*o)],
        annotation_predicate: Some(*predicate),
        annotation_object: Some(*object),
    };
    let query = StatementQuery {
        operands: &graph.rdf,
        pattern,
        include_hidden: true,
        payload_limit: u64::MAX,
        location_limit: 16,
    };
    let prepare = |image| {
        StatementQueryRead::read(image, ReadLimits::default(), &signatures, None, b"example")
            .unwrap()
            .unwrap()
    };
    let source = prepare(SOURCE_ALL);
    let contradicted = prepare(SOURCE_OMITTED);
    let expected = source.select(query).unwrap();
    assert!(
        expected
            .rows()
            .iter()
            .map(|row| row.line)
            .eq(statements.iter().copied())
    );
    assert_eq!(
        expected
            .rows()
            .iter()
            .map(|row| (row.location, row.hidden))
            .collect::<Vec<_>>(),
        [([2, 0], false), ([3, 0], true)]
    );
    for mask in 0..8 {
        let components =
            core::array::from_fn(|slot| (mask & (1 << slot) != 0).then_some([*s, *p, *o][slot]));
        let partial = StatementQuery {
            pattern: StatementPattern {
                components,
                ..pattern
            },
            ..query
        };
        let indexed = source.select(partial).unwrap();
        let exhaustive = source
            .select(StatementQuery {
                payload_limit: 0,
                ..partial
            })
            .unwrap();
        assert_eq!(
            indexed.rows(),
            exhaustive.rows(),
            "component mask {mask:03b}"
        );
        assert_eq!(indexed.rows(), expected.rows(), "component mask {mask:03b}");
    }
    for fallback in [
        source
            .select(StatementQuery {
                payload_limit: 0,
                ..query
            })
            .unwrap(),
        source
            .select(StatementQuery {
                location_limit: 0,
                ..query
            })
            .unwrap(),
        contradicted.select(query).unwrap(),
    ] {
        assert_eq!(fallback.rows(), expected.rows());
    }
    let wrong_slot = StatementPattern {
        components: [Some(*predicate), Some(*p), Some(*o)],
        ..pattern
    };
    let wrong_slot = StatementQuery {
        pattern: wrong_slot,
        ..query
    };
    let pruned = source.select(wrong_slot).unwrap();
    let exhaustive = source
        .select(StatementQuery {
            payload_limit: 0,
            ..wrong_slot
        })
        .unwrap();
    assert_eq!(pruned.rows(), exhaustive.rows());
    assert_eq!(pruned.rows(), []);
    assert_eq!((pruned.examined_rows(), exhaustive.examined_rows()), (1, 2));
    assert_eq!(exhaustive.restrictions(), []);
    assert!(pruned.restrictions().iter().any(|entry| {
        entry.test == purrdf_gts::v2::StatementTest::Component(TripleComponent::Subject)
            && entry.signer == key_id
            && entry.locations == 0
    }));

    let visible = StatementQuery {
        include_hidden: false,
        ..query
    };
    assert_eq!(source.select(visible).unwrap().rows(), []);
    let without_annotation = StatementPattern {
        annotation_predicate: None,
        annotation_object: None,
        ..pattern
    };
    // A mixed directory must never apply another family's signed absence
    // to a statement, or expose a hidden annotation to the visible join.
    let combined = purrdf_gts::v2::AttachmentRead::read_indexed(
        SOURCE_ALL,
        ReadLimits::default(),
        &signatures,
        None,
        b"example",
    )
    .unwrap()
    .unwrap();
    let directory = combined.source_indexes().unwrap();
    assert_eq!(directory.indexes(b"example").count(), 6);
    assert_eq!(directory.indexes(b"foreign").count(), 0);
    let edge = directory
        .indexes(b"example")
        .find(|entry| entry.family == SourceIndexFamily::Adjacency)
        .unwrap();
    for test in [pattern, without_annotation, wrong_slot.pattern] {
        let actual = combined
            .select_statements(&graph.rdf, test, u64::MAX, 16)
            .unwrap();
        let single = source
            .select(StatementQuery {
                pattern: test,
                ..visible
            })
            .unwrap();
        assert_eq!(actual.rows(), single.rows());
        assert_eq!(actual.examined_rows(), single.examined_rows());
        let adjacency = actual
            .restrictions()
            .iter()
            .find(|probe| probe.index == edge);
        if test.annotation_object.is_some() {
            let probe = adjacency.unwrap();
            assert_eq!(probe.signer, key_id);
            assert_eq!(probe.test, purrdf_gts::v2::StatementTest::Incoming);
            assert!(probe.locations > 0);
        } else {
            assert!(adjacency.is_none());
        }
    }
    assert_eq!(
        source
            .select(StatementQuery {
                pattern: without_annotation,
                ..visible
            })
            .unwrap()
            .rows(),
        &expected.rows()[..1]
    );

    let mut appended_fold = RdfFold::default();
    let Some(Term::Iri(annotation_iri)) = graph.rdf.term(*predicate) else {
        panic!("the annotation predicate is an IRI");
    };
    let appended_subject = appended_fold
        .intern_term(Term::Iri(annotation_iri.as_ref().into()))
        .unwrap();
    let appended_reifier = appended_fold
        .intern_term(Term::Iri("urn:appended".into()))
        .unwrap();
    let appended_target = appended_fold
        .intern_term(Term::Triple([appended_subject; 3]))
        .unwrap();
    appended_fold
        .add_line(Line::ReifierBinding(
            [appended_reifier, appended_target],
            None,
        ))
        .unwrap();
    let mut writer = SegmentWriter::new(SOURCE_ALL.to_vec()).unwrap();
    writer.add_rdf(&appended_fold).unwrap();
    // Refusing an unreferenced value rebuild withholds acceleration only.
    writer.add_value(&[b'x'; 4096]).unwrap();
    writer.add_commit().unwrap();
    let image = writer.into_inner();
    let fresh =
        StatementQueryRead::read(&image, ReadLimits::default(), &signatures, None, b"example")
            .unwrap()
            .unwrap();
    let appended_query = StatementQuery {
        pattern: StatementPattern {
            components: [Some(*predicate), None, None],
            ..StatementPattern::default()
        },
        ..visible
    };
    let admitted = fresh.select(appended_query).unwrap();
    let fallback = fresh
        .select(StatementQuery {
            payload_limit: 0,
            ..appended_query
        })
        .unwrap();
    assert_eq!(admitted.rows(), fallback.rows());
    let [appended_row] = admitted.rows() else {
        panic!("the signed empty posting cannot exclude a row in the appended segment");
    };
    assert_eq!(appended_row.segment, 1);
    assert!(
        admitted
            .restrictions()
            .iter()
            .all(|probe| probe.index.segment == 0)
    );
    assert!(admitted.examined_rows() < fallback.examined_rows());
    let mut limited = ReadLimits::default();
    limited.second_generation.rebuilt_bytes = 4095;
    let unindexed = purrdf_gts::v2::AttachmentRead::read_indexed(
        &image,
        limited,
        &signatures,
        None,
        b"example",
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        unindexed
            .source_indexes()
            .unwrap()
            .indexes(b"example")
            .count(),
        0
    );
    let scanned = unindexed
        .select_statements(&graph.rdf, appended_query.pattern, u64::MAX, 16)
        .unwrap();
    assert_eq!(scanned.rows(), fallback.rows());
    assert_eq!(scanned.examined_rows(), fallback.examined_rows());

    let raw = [0x29; 32];
    let key = SegmentKey::from_bytes(raw);
    let id = [0x52; 32];
    let mut writer = RecipientWriter::new(SOURCE_ALL.to_vec()).unwrap();
    writer
        .add_audience(Audience {
            id,
            context: b"statement test",
            key: &key,
            recipients: &[],
        })
        .unwrap();
    let mut uses = 0;
    writer
        .add_private_rdf(&id, &appended_fold, || {
            let used = uses;
            uses += 1;
            Ok(used)
        })
        .unwrap();
    let mixed = writer.into_inner();
    let limits = ReadLimits::default();
    let denied =
        StatementQueryRead::read(&mixed, limits, &signatures, None, b"example").unwrap_err();
    assert!(matches!(denied.failure, ReadFailure::OmittedContent));
    assert!(denied.offset > SOURCE_ALL.len());
    let keys = SealingInputs::new(&[SegmentInput { id, key: &raw }], &[]).unwrap();
    let opened = StatementQueryRead::read(&mixed, limits, &signatures, Some(&keys), b"example")
        .unwrap()
        .unwrap();
    let sealed = opened.select(appended_query).unwrap();
    let [sealed_row] = sealed.rows() else {
        panic!("the opened statement remains eligible outside the signed interval");
    };
    assert!(sealed_row.sealed);
    assert_eq!(
        (sealed_row.segment, sealed_row.line),
        (appended_row.segment, appended_row.line)
    );

    let repeated = [SOURCE_ALL, SOURCE_ALL].concat();
    let postings =
        StatementSourceRead::read(&repeated, limits, &signatures, None, b"example").unwrap();
    let indexes: Vec<_> = postings.indexes(b"example").collect();
    assert_eq!(indexes.len(), 2);
    for index in indexes {
        let selected = postings
            .select(
                index,
                b"example",
                &graph.rdf,
                StatementSourceProbe::Component {
                    slot: TripleComponent::Object,
                    term: *o,
                },
                u64::MAX,
                1,
            )
            .unwrap();
        assert_eq!(selected.decision, SourceDecision::Restrict);
        assert_eq!(selected.locations, [[2, 0]]);
    }
    let duplicate_source =
        StatementQueryRead::read(&repeated, limits, &signatures, None, b"example")
            .unwrap()
            .unwrap();
    let duplicate_query = StatementQuery {
        pattern: StatementPattern {
            components: [None, None, Some(*o)],
            ..StatementPattern::default()
        },
        ..query
    };
    let duplicates = duplicate_source.select(duplicate_query).unwrap();
    let exhaustive = duplicate_source
        .select(StatementQuery {
            payload_limit: 0,
            ..duplicate_query
        })
        .unwrap();
    assert_eq!(duplicates.rows(), exhaustive.rows());
    let bindings: Vec<_> = duplicates
        .rows()
        .iter()
        .filter(|row| matches!(row.line, Line::ReifierBinding(..)))
        .collect();
    let [first, second] = bindings.as_slice() else {
        panic!("the signed postings retain both physical reifier occurrences");
    };
    assert_eq!(first.line, second.line);
    assert_eq!((first.segment, first.location), (0, [2, 0]));
    assert_eq!((second.segment, second.location), (1, [2, 0]));

    let state = decode_32(case["result"]["commits"][1].as_str().unwrap()).unwrap();
    let projected = graph
        .snapshot_projection(
            state,
            ProjectionVariant::Visible,
            Limit::new(1 << 24),
            &mut LabellingCapacity::new(1 << 24, 1 << 26),
        )
        .unwrap();
    assert_eq!(
        Some(projected.loss().annotation_lines as u64),
        case["result"]["visible_annotations"].as_u64()
    );
    let import = projected.import();
    let target_parts = import
        .lines()
        .find_map(|line| {
            let Line::Quad([_, predicate, target], _) = line else {
                return None;
            };
            let Some(Term::Iri(iri)) = import.term(predicate) else {
                return None;
            };
            if iri != purrdf_iri::vocab::rdf::REIFIES {
                return None;
            }
            match import.term(target) {
                Some(Term::Triple(parts)) => Some(*parts),
                _ => None,
            }
        })
        .unwrap();
    let asserts_target = |fold: &RdfFold, target| {
        fold.lines()
            .any(|line| matches!(line, Line::Quad(parts, _) if parts == target))
    };
    assert_eq!(
        asserts_target(import, target_parts),
        asserts_target(&graph.rdf, [*s, *p, *o])
    );
    assert_eq!(
        Some(
            graph
                .rdf
                .lines()
                .filter(|line| matches!(line, Line::Quad(..)))
                .count() as u64
        ),
        case["result"]["folded_quad_count"].as_u64()
    );
}

/// An IRI reifier can join duplicate bindings across frames. Each component
/// conjunction must still be satisfied on one physical reifier binding.
#[test]
fn statement_selection_intersects_one_row_and_preserves_duplicate_occurrences() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::v2::snapshot::ProjectionVariant;
    use purrdf_gts::v2::{
        Line, RdfFold, SignatureInputs, StatementPattern, StatementQuery, StatementQueryRead, Term,
    };

    let mut operands = RdfFold::default();
    let [subject, predicate, object, reifier, other] =
        ["urn:s", "urn:p", "urn:o", "urn:r", "urn:other"]
            .map(|iri| operands.intern_term(Term::Iri(iri.into())).unwrap());
    let target = operands
        .intern_term(Term::Triple([subject, predicate, object]))
        .unwrap();
    let other_target = operands
        .intern_term(Term::Triple([other, predicate, other]))
        .unwrap();
    operands
        .add_line(Line::ReifierBinding([reifier, target], None))
        .unwrap();
    operands
        .add_line(Line::ReifierBinding([reifier, other_target], None))
        .unwrap();
    operands
        .add_line(Line::Annotation(
            [reifier, predicate, object],
            core::num::NonZeroU64::MIN,
            Some(other),
        ))
        .unwrap();

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&operands).unwrap();
    writer.add_rdf(&operands).unwrap();
    let state = writer.add_commit().unwrap();
    let image = writer.into_inner();
    let source = StatementQueryRead::read(
        &image,
        ReadLimits::default(),
        &SignatureInputs::default(),
        None,
        b"example",
    )
    .unwrap()
    .unwrap();
    let select = |components, annotation_predicate, annotation_object| {
        source
            .select(StatementQuery {
                operands: &operands,
                pattern: StatementPattern {
                    components,
                    annotation_predicate: Some(annotation_predicate),
                    annotation_object: Some(annotation_object),
                },
                include_hidden: false,
                payload_limit: u64::MAX,
                location_limit: u64::MAX,
            })
            .unwrap()
    };
    let components = [Some(subject), Some(predicate), Some(object)];
    let selected = select(components, predicate, object);
    let [first, annotation, duplicate, repeated_annotation] = selected.rows() else {
        panic!("two physical copies each of the matching binding and joined annotation");
    };
    assert_eq!(first.line, duplicate.line);
    assert_eq!(annotation.line, repeated_annotation.line);
    assert_ne!(first.location, duplicate.location);
    assert_ne!(annotation.location, repeated_annotation.location);
    assert_eq!(
        select(
            [Some(subject), Some(predicate), Some(other)],
            predicate,
            object
        )
        .rows(),
        []
    );
    assert_eq!(select(components, other, object).rows(), []);
    assert_eq!(select(components, predicate, other).rows(), []);
    let ReadGraph::Second(graph) = read(&image, ReadCapacity::default()).unwrap() else {
        panic!("the writer emits a generation two file");
    };
    let projected = graph
        .snapshot_projection(
            state,
            ProjectionVariant::Whole,
            Limit::new(1 << 24),
            &mut LabellingCapacity::new(1 << 24, 1 << 26),
        )
        .unwrap();
    // Two reifier bindings and one annotation project once each. Neither
    // quoted target contributes a quad of its own.
    assert_eq!(projected.quad_count(), 3);
    assert_eq!(projected.loss().annotation_multiplicity, 2);
}

/// External operands apply count and text admission before UTF-8 validation.
#[test]
fn statement_source_operands_admit_exact_capacity_and_keep_handles_after_refusal() {
    use purrdf_gts::reader::GtsReadLimits;
    use purrdf_gts::v2::{SourceQueryTerms, SourceTermProbe, SourceTermsError, Term};

    let mut terms = SourceQueryTerms::new(GtsReadLimits {
        terms: 2,
        total_decoded_bytes: 5,
        ..GtsReadLimits::default()
    });
    assert!(matches!(
        terms.add_iri(&[0xff; 6]),
        Err(SourceTermsError::Capacity(_))
    ));
    assert!(matches!(
        terms.add_iri(&[0xff; 5]),
        Err(SourceTermsError::Utf8(_))
    ));
    let error = SourceTermProbe::Binding(u64::MAX)
        .resolve(&terms)
        .unwrap_err();
    let probe = purrdf_testkit::error_capture::Capture::read(&error);
    assert_eq!(probe.child("family").code, "gts-source-binding");
    assert!(
        matches!(probe.child("cause").field("handle"),purrdf_hash::error::ErrorValue::Unsigned(number) if number == u128::from(u64::MAX))
    );
    let first = terms.add_iri(b"urn:s").unwrap();
    assert!(
        matches!(SourceTermProbe::Binding(first).resolve(&terms),Ok(SourceTermProbe::Binding(term)) if term==terms.handle(first).unwrap())
    );
    assert!(matches!(
        terms.add_blank(7, b"x"),
        Err(SourceTermsError::Capacity(_))
    ));
    let second = terms.add_blank(7, b"").unwrap();
    assert!(matches!(
        terms.add_blank(8, b""),
        Err(SourceTermsError::Capacity(_))
    ));
    assert!(matches!(
        terms.fold().term(terms.handle(first).unwrap()),
        Some(Term::Iri(text)) if text == "urn:s"
    ));
    assert!(matches!(
        terms.fold().term(terms.handle(second).unwrap()),
        Some(Term::Blank { segment: 7, label }) if label.is_empty()
    ));
}

/// A hidden annotation still occurs in the frozen suppression index.
/// Lookup keeps its physical ordinal and accepts each legal selector kind.
#[test]
fn suppression_source_probes_select_the_frozen_entries() {
    use purrdf_gts::v2::{
        Binding, HeldKey, Line, Referent, SignatureInputs, SourceDecision, Suppression,
        SuppressionSourceRead, Term, ValueName,
    };
    use purrdf_hash::hex::{decode, decode_32};

    let ReadGraph::Second(graph) = read(SOURCE_ALL, ReadCapacity::default()).unwrap() else {
        panic!("the fixture is a generation two file");
    };
    let mut fold = graph.rdf;
    let (annotation, graph) = fold
        .lines()
        .find_map(|line| match line {
            Line::Annotation(terms, _, graph) => Some((terms, graph)),
            _ => None,
        })
        .unwrap();
    let (reification, reifier_graph) = fold
        .lines()
        .find_map(|line| match line {
            Line::ReifierBinding(terms, graph) => Some((terms, graph)),
            _ => None,
        })
        .unwrap();
    let (quad, quad_graph) = fold
        .lines()
        .find_map(|line| match line {
            Line::Quad(terms, graph) => Some((terms, graph)),
            _ => None,
        })
        .unwrap();
    let [_, predicate, object] = annotation;
    let urn_s = fold.intern_term(Term::Iri("urn:s".into())).unwrap();
    let other_graph = fold
        .intern_term(Term::Iri("urn:other-graph".into()))
        .unwrap();
    let blob = ValueName::of(b"kayak").digest;
    let audience = b"example";
    let limits = ReadLimits::default();
    let signatures = SignatureInputs::default();
    let sources =
        SuppressionSourceRead::read(SOURCE_ALL, limits, &signatures, None, audience).unwrap();
    let index = sources.indexes(audience).next().unwrap();
    let forward = SuppressionSourceRead::read_forward(
        SOURCE_ALL,
        NonZeroUsize::MIN,
        limits,
        SignatureInputs::default(),
        None,
        audience,
    )
    .unwrap();
    assert!(sources.indexes(audience).eq(forward.indexes(audience)));
    assert_eq!(
        (index.family, index.revision, index.position + 1),
        (SourceIndexFamily::Suppression, 1, 11)
    );
    let data = json::read(include_str!("../fixtures/v2/P5/source-index.json")).unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("all-families"))
        .unwrap();
    let frozen = case["result"]["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plan| plan["item"].as_u64() == Some(11))
        .unwrap();
    assert_eq!(
        index.identifier,
        decode_32(frozen["plan"][4][1].as_str().unwrap()).unwrap()
    );
    assert_eq!(index.first_frame, frozen["plan"][1].as_u64().unwrap());
    assert_eq!(index.frame_count, frozen["plan"][2].as_u64().unwrap());

    let exact = Suppression::Annotation(annotation, graph);
    let author = &case["read"]["held_keys"][0];
    let key_id = decode_32(author[0].as_str().unwrap()).unwrap();
    let public_key = decode(author[2].as_str().unwrap()).unwrap();
    let inputs = || {
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: author[1].as_u64().unwrap(),
                public_key: &public_key,
            }],
        )
    };
    let trusted_whole =
        SuppressionSourceRead::read(SOURCE_ALL, limits, &inputs(), None, audience).unwrap();
    let trusted_forward = SuppressionSourceRead::read_forward(
        SOURCE_ALL,
        NonZeroUsize::MIN,
        limits,
        inputs(),
        None,
        audience,
    )
    .unwrap();
    check_suppression_append(&inputs());
    let signed_plans = case["result"]["plans"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|plan| plan["item"].as_u64() == Some(11));
    assert_eq!(signed_plans.clone().count(), 2);
    for frozen in signed_plans {
        let test = &frozen["test"];
        assert_eq!(test[0].as_str(), Some("hide"));
        let selector = &test[1];
        let probe = match selector[0].as_u64() {
            Some(3) => {
                assert_eq!(
                    frozen_source_term_digest(&fold, urn_s),
                    decode_32(selector[1].as_str().unwrap()).unwrap()
                );
                Suppression::Reifier(urn_s)
            }
            Some(7) => {
                for (term, expected) in annotation.into_iter().zip(selector[1].as_array().unwrap())
                {
                    assert_eq!(
                        frozen_source_term_digest(&fold, term),
                        decode_32(expected.as_str().unwrap()).unwrap()
                    );
                }
                assert_eq!(graph, None);
                assert_eq!(selector[1][3][0].as_u64(), Some(1));
                exact
            }
            _ => panic!("the fixture queries reifier and annotation suppression"),
        };
        let location_limit = frozen["plan"][3].as_array().unwrap().len() as u64;
        let trusted = trusted_whole
            .select(index, audience, &fold, probe, u64::MAX, location_limit)
            .unwrap();
        assert_frozen_source_plan(&trusted, &frozen["plan"]);
        assert_eq!(
            trusted_forward
                .select(index, audience, &fold, probe, u64::MAX, location_limit)
                .unwrap(),
            trusted
        );
    }
    let tests: &[(Suppression<_>, &[[u64; 2]])] = &[
        (Suppression::Term(object), &[]),
        (Suppression::Quad(quad, quad_graph), &[]),
        (Suppression::Reifier(urn_s), &[]),
        (Suppression::Graph(other_graph), &[]),
        (Suppression::Blob(blob), &[]),
        (Suppression::ReifierBinding(reification, reifier_graph), &[]),
        (exact, &[[6, 0]]),
        (Suppression::Annotation(annotation, Some(other_graph)), &[]),
        (
            Suppression::Binding(Binding {
                term: urn_s,
                referent: Referent::Blob(blob),
            }),
            &[],
        ),
    ];
    for (probe, expected) in tests {
        let plan = sources
            .select(
                index,
                audience,
                &fold,
                *probe,
                u64::MAX,
                expected.len() as u64,
            )
            .unwrap();
        assert_eq!(plan.decision, SourceDecision::Order);
        assert_eq!(plan.locations, *expected);
        assert_eq!(
            forward
                .select(
                    index,
                    audience,
                    &fold,
                    *probe,
                    u64::MAX,
                    expected.len() as u64
                )
                .unwrap(),
            plan
        );
        assert_eq!(plan.index_id, Some(index.identifier));
    }
    for (scope, expected) in [
        (index.segment, SourceDecision::Order),
        (index.segment + 1, SourceDecision::Scan),
    ] {
        let blank = fold
            .intern_term(Term::Blank {
                segment: scope,
                label: b"unmatched".as_slice().into(),
            })
            .unwrap();
        let triple = fold
            .intern_term(Term::Triple([blank, predicate, object]))
            .unwrap();
        let probe = Suppression::Term(triple);
        let plan = sources
            .select(index, audience, &fold, probe, u64::MAX, 0)
            .unwrap();
        assert_eq!(plan.decision, expected);
        assert_eq!(plan.locations, [] as [[u64; 2]; 0]);
    }
    for (audience, payload, locations) in [
        (audience.as_slice(), 0, 1),
        (audience.as_slice(), u64::MAX, 0),
        (b"other".as_slice(), u64::MAX, 1),
    ] {
        let plan = sources
            .select(index, audience, &fold, exact, payload, locations)
            .unwrap();
        assert_eq!(plan.decision, SourceDecision::Scan);
        assert_eq!(plan.locations, [] as [[u64; 2]; 0]);
    }
    let rejected =
        SuppressionSourceRead::read(SOURCE_OMITTED, limits, &signatures, None, audience).unwrap();
    let contradicted = rejected.indexes(audience).next().unwrap();
    let scan = rejected
        .select(contradicted, audience, &fold, exact, u64::MAX, 1)
        .unwrap();
    assert_eq!(scan.decision, SourceDecision::Scan);
}

/// A signed miss applies only to the old interval. Appended claims can hide
/// its rows, and an unmatched claim can start hiding a later declaration.
fn check_suppression_append(keys: &purrdf_gts::v2::SignatureInputs<'_>) {
    use core::num::NonZeroU64;
    use purrdf_gts::v2::{
        Line, RdfFold, ReferenceFold, ResolvedLeaf, SourceDecision, StatementPattern,
        StatementQuery, StatementQueryRead, Suppression, SuppressionKind, SuppressionSourceRead,
        Term, ValueName, Visibility, read_with_limits_and_signature_inputs,
    };

    let mut fold = RdfFold::default();
    let [s, p, o, gone, empty] = ["urn:s", "urn:appended", "urn:o", "urn:gone", "urn:empty"]
        .map(|iri| fold.intern_term(Term::Iri(iri.into())).unwrap());
    let triple = [s, p, o];
    let target = fold.intern_term(Term::Triple(triple)).unwrap();
    for line in [
        Line::Quad(triple, None),
        Line::ReifierBinding([s, target], None),
        Line::Annotation(triple, NonZeroU64::MIN, None),
        Line::Quad(triple, Some(gone)),
        Line::EmptyGraph(empty),
    ] {
        fold.add_line(line).unwrap();
    }
    let bytes = b"declared after suppression";
    let name = ValueName::of(bytes);
    let mut early = ReferenceFold::default();
    early
        .add_suppression(Suppression::Blob(name.digest))
        .unwrap();
    let mut writer = SegmentWriter::new(SOURCE_ALL.to_vec()).unwrap();
    writer.add_rdf_with_references(&fold, &early).unwrap();
    writer.add_commit().unwrap();
    let before = writer.into_inner();

    let mut late = ReferenceFold::default();
    late.add_suppression(Suppression::Reifier(ResolvedLeaf::Named(s)))
        .unwrap();
    late.add_suppression(Suppression::Graph(ResolvedLeaf::Named(gone)))
        .unwrap();
    let mut writer = SegmentWriter::new(before.clone()).unwrap();
    writer.add_blob(bytes, None).unwrap();
    writer.add_rdf_with_references(&fold, &late).unwrap();
    writer.add_commit().unwrap();
    let after = writer.into_inner();

    let mut limits = ReadLimits::default();
    limits.labelling = Some(purrdf_gts::v2::ReadLabellingLimits::default());
    let audience = b"example";
    for (image, appended) in [(&before, false), (&after, true)] {
        let source = SuppressionSourceRead::read(image, limits, keys, None, audience).unwrap();
        let index = source.indexes(audience).next().unwrap();
        let miss = source
            .select(index, audience, &fold, Suppression::Reifier(s), u64::MAX, 0)
            .unwrap();
        assert_eq!(miss.decision, SourceDecision::Restrict);
        assert_eq!(miss.locations, [] as [[u64; 2]; 0]);
        assert_eq!(
            (index.segment, miss.first_frame, miss.frame_count),
            (0, 0, 7)
        );
        assert_eq!(source.indexes(b"another audience").count(), 0);

        let statements = StatementQueryRead::read(image, limits, keys, None, audience)
            .unwrap()
            .unwrap();
        let query = StatementQuery {
            operands: &fold,
            pattern: StatementPattern {
                annotation_predicate: Some(p),
                ..StatementPattern::default()
            },
            include_hidden: false,
            payload_limit: u64::MAX,
            location_limit: 16,
        };
        let indexed = statements.select(query).unwrap();
        let exhaustive = statements
            .select(StatementQuery {
                payload_limit: 0,
                ..query
            })
            .unwrap();
        assert_eq!(indexed.rows(), exhaustive.rows());
        assert_eq!(indexed.rows().len(), if appended { 0 } else { 2 });

        let ReadGraph::Second(graph) =
            read_with_limits_and_signature_inputs(image, limits, keys).unwrap()
        else {
            panic!("expected a generation 2 file");
        };
        graph.require_current_registry().unwrap();
        let content = graph.ordered_content().unwrap().unwrap();
        assert_eq!(
            content.visibility(),
            Visibility::Complete {
                unauthenticated_suppress: if appended { 2 } else { 1 }
            }
        );
        let unmatched = &graph.references.visible.unmatched;
        if appended {
            assert_eq!(unmatched.as_slice(), []);
            assert!(content.blobs().iter().any(|blob| blob.name == name));
            assert!(!content.visible_blobs().any(|blob| blob.name == name));
        } else {
            assert_eq!(unmatched.len(), 1);
            assert_eq!(unmatched[0].kind, SuppressionKind::Blob);
        }
        let named =
            |id, iri: &str| matches!(content.term(id), Some(Term::Iri(text)) if text == iri);
        let carried = |iri| {
            content
                .visible_graphs()
                .iter()
                .flatten()
                .any(|&id| named(id, iri))
        };
        assert_eq!(carried("urn:gone"), !appended);
        assert!(carried("urn:empty"));
        let Some(annotation @ Line::Annotation(terms, count, None)) = content.lines().iter().copied().find(|line| {
            matches!(line, Line::Annotation([_, p, _], _, None) if named(*p, "urn:appended"))
        }) else {
            panic!("the appended annotation stays in the fold");
        };
        assert_eq!(count.get(), if appended { 2 } else { 1 });
        assert_eq!(
            content.visible_lines().any(|line| line == annotation),
            !appended
        );
        assert!(
            content
                .visible_lines()
                .any(|line| line == Line::Quad(terms, None))
        );
    }
}

/// Every use of a shared external subtree fits the probe nesting limit.
#[test]
fn suppression_probes_admit_shared_terms_at_each_depth() {
    use purrdf_gts::v2::{
        RdfFold, SignatureInputs, SourceDecision, Suppression, SuppressionSourceRead, Term,
    };

    let mut fold = RdfFold::default();
    let iri = fold.intern_term(Term::Iri("urn:term".into())).unwrap();
    let shared = fold.intern_term(Term::Triple([iri, iri, iri])).unwrap();
    let mut nested = shared;
    let mut limits = ReadLimits::default();
    limits.second_generation_nesting_depth = 20;
    // The shared triple, its leaf and the leaf's fields occupy three levels.
    for _ in 0..(limits.second_generation_nesting_depth - 3) {
        nested = fold.intern_term(Term::Triple([iri, iri, nested])).unwrap();
    }
    let too_deep = fold.intern_term(Term::Triple([iri, iri, nested])).unwrap();

    let audience = b"example";
    let sources = SuppressionSourceRead::read(
        SOURCE_ALL,
        limits,
        &SignatureInputs::default(),
        None,
        audience,
    )
    .unwrap();
    let index = sources.indexes(audience).next().unwrap();
    for (subject, expected) in [
        (nested, SourceDecision::Order),
        (too_deep, SourceDecision::Scan),
    ] {
        let probe = Suppression::Quad([subject, iri, shared], None);
        let plan = sources
            .select(index, audience, &fold, probe, u64::MAX, 0)
            .unwrap();
        assert_eq!(plan.decision, expected);
    }
}

/// The frozen typed value index restricts an authenticated signed range.
#[test]
fn typed_value_source_probes_select_the_frozen_range() {
    use TypedValue::{Integer, Time, Unsigned};
    use purrdf_gts::v2::{
        DefinitionQuery, HeldKey, SignatureInputs, SourceDecision, TypedValue, TypedValueSourceRead,
    };
    use purrdf_hash::hex::{decode, decode_32};

    let data = json::read(include_str!("../fixtures/v2/P5/source-index.json")).unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("all-families"))
        .unwrap();
    let author = &case["read"]["held_keys"][0];
    let key_id = decode_32(author[0].as_str().unwrap()).unwrap();
    let public_key = decode(author[2].as_str().unwrap()).unwrap();
    let signatures = || {
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: author[1].as_u64().unwrap(),
                public_key: &public_key,
            }],
        )
    };
    let audience = b"example";
    let attachments = purrdf_gts::v2::AttachmentRead::read_indexed(
        SOURCE_ALL,
        ReadLimits::default(),
        &signatures(),
        None,
        audience,
    )
    .unwrap()
    .unwrap();
    let mut operands = purrdf_gts::v2::RdfFold::default();
    let term = operands
        .intern_term(purrdf_gts::v2::Term::Iri("urn:s".into()))
        .unwrap();
    for (test, locations) in [
        (
            DefinitionQuery::Term(&operands, term),
            &[(0, 0), (0, 4)][..],
        ),
        (
            DefinitionQuery::Values([Integer(6), Integer(8)]),
            &[(0, 5)][..],
        ),
    ] {
        let exact = attachments.select_definitions(test, u64::MAX, 2).unwrap();
        let scan = attachments.select_definitions(test, 0, 2).unwrap();
        assert_eq!(exact.rows, scan.rows);
        assert!(
            exact
                .rows
                .iter()
                .map(|row| (row.position, row.ordinal))
                .eq(locations.iter().copied())
        );
        assert!(exact.rows.iter().all(|row| row.term == exact.rows[0].term));
        assert_eq!(
            scan.restrictions,
            [] as [purrdf_gts::v2::SourceRestriction; 0]
        );
        assert_eq!(exact.restrictions.len(), 1);
        assert_eq!(exact.restrictions[0].signer, key_id);
    }
    let sources = TypedValueSourceRead::read(
        SOURCE_ALL,
        ReadLimits::default(),
        &signatures(),
        None,
        audience,
    )
    .unwrap();
    let index = sources.indexes(audience).next().unwrap();
    let forward = TypedValueSourceRead::read_forward(
        SOURCE_ALL,
        NonZeroUsize::MIN,
        ReadLimits::default(),
        signatures(),
        None,
        audience,
    )
    .unwrap();
    assert!(sources.indexes(audience).eq(forward.indexes(audience)));
    assert_eq!(index.position + 1, 14);
    let frozen_plans = case["result"]["plans"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|plan| plan["item"].as_u64() == Some(index.position + 1));
    assert_eq!(frozen_plans.clone().count(), 2);
    for frozen in frozen_plans {
        let expected = &frozen["plan"];
        let range = [0, 1].map(|i| {
            let endpoint = &frozen["test"][i];
            assert_eq!(endpoint[0].as_u64(), Some(3));
            Integer(i128::from(endpoint[1].as_i64().unwrap()))
        });
        let plan = sources.select(index, audience, range, u64::MAX, 1).unwrap();
        assert_eq!(
            forward.select(index, audience, range, u64::MAX, 1).unwrap(),
            plan
        );
        assert_eq!(plan.decision, SourceDecision::Restrict);
        assert_eq!(plan.signer, Some(key_id));
        assert_eq!(
            plan.index_id,
            Some(decode_32(expected[4][1].as_str().unwrap()).unwrap())
        );
        assert_eq!(plan.first_frame, expected[1].as_u64().unwrap());
        assert_eq!(plan.frame_count, expected[2].as_u64().unwrap());
        assert!(
            plan.locations.iter().copied().eq(expected[3]
                .as_array()
                .unwrap()
                .iter()
                .map(|pair| [pair[0].as_u64().unwrap(), pair[1].as_u64().unwrap()]))
        );
    }

    let plan = |range, locations| {
        sources
            .select(index, audience, range, u64::MAX, locations)
            .unwrap()
    };
    assert_eq!(plan([Integer(7); 2], 1).locations, [[0, 5]]);
    assert_eq!(plan([Integer(8); 2], 1).locations, [] as [[u64; 2]; 0]);
    assert_eq!(plan([Integer(7); 2], 0).decision, SourceDecision::Scan);
    let max_integer = i128::from(u64::MAX);
    let last_time = Time {
        seconds: 253_402_300_799,
        nanoseconds: 999_999_999,
    };
    for valid in [[Integer(max_integer); 2], [last_time; 2]] {
        assert_eq!(plan(valid, 1).decision, SourceDecision::Restrict);
        assert_eq!(
            attachments
                .select_definitions(DefinitionQuery::Values(valid), 0, 1)
                .unwrap()
                .rows,
            [] as [purrdf_gts::v2::DefinitionOccurrence; 0]
        );
    }
    for invalid in [
        [Integer(8), Integer(7)],
        [Integer(7), Unsigned(7)],
        [Integer(7), Integer(max_integer + 1)],
        [TypedValue::Octets(b"a"), TypedValue::Octets(b"b")],
        [Time {
            seconds: 253_402_300_800,
            nanoseconds: 999_999_999,
        }; 2],
        [Time {
            seconds: 253_402_300_799,
            nanoseconds: 1_000_000_000,
        }; 2],
    ] {
        assert_eq!(plan(invalid, 1).decision, SourceDecision::Scan);
        // P7 declines the probe. An invalid relation must never return
        // a row from an unbounded residual comparison.
        for payload in [0, u64::MAX] {
            let error = attachments
                .select_definitions(DefinitionQuery::Values(invalid), payload, 1)
                .unwrap_err();
            assert!(matches!(
                error.failure,
                purrdf_gts::v2::ReadFailure::InvalidValueRange
            ));
        }
    }
}

/// Equal inline octet values retain every physical definition in the postings.
#[test]
fn typed_value_sources_keep_all_inline_octet_aliases() {
    use purrdf_gts::v2::{
        LiveTerm, SignatureInputs, TermTableBound, TypedValue, TypedValueSourceRead,
    };

    let mut writer = writer(0)
        .with_term_table(TermTableBound::new(
            NonZeroUsize::MIN,
            NonZeroUsize::new(1024).unwrap(),
        ))
        .unwrap();
    let value = TypedValue::Octets(b"abc");
    let first = writer.intern_term(&LiveTerm::Value(value)).unwrap();
    writer.flush_terms().unwrap();
    writer.intern_term(&LiveTerm::Iri("urn:between")).unwrap();
    writer.flush_terms().unwrap();
    let second = writer.intern_term(&LiveTerm::Value(value)).unwrap();
    writer.flush_terms().unwrap();
    assert_ne!(first, second);

    let key = purrdf_hash::hex::decode("05ba7816bf8f01cfea414140de5dae2223").unwrap();
    writer
        .add_source_index(&SourceIndex {
            family: SourceIndexFamily::TypedValue,
            law: SummaryLaw::Candidate,
            first_frame: 0,
            frame_count: 3,
            groups: [0, 2]
                .into_iter()
                .map(|position| PostingGroup {
                    key: key.clone(),
                    position,
                    ordinals: vec![0],
                })
                .collect(),
        })
        .unwrap();
    let file = writer.into_inner();
    assert_eq!(
        source_claims_forward(&file, file.len()),
        [(4, Some(SummaryClaim::Verified))]
    );

    let audience = b"example";
    let read = TypedValueSourceRead::read(
        &file,
        ReadLimits::default(),
        &SignatureInputs::default(),
        None,
        audience,
    )
    .unwrap();
    let index = read.indexes(audience).next().unwrap();
    let plan = read
        .select(index, audience, [value; 2], u64::MAX, 2)
        .unwrap();
    assert_eq!(plan.locations, [[0, 0], [2, 0]]);
}

/// The frozen adjacency index preserves the four dense ordinals and indexes
/// projected reifier bindings and annotations along with ordinary quads.
#[test]
fn adjacency_source_probes_select_the_frozen_edges() {
    use purrdf_gts::v2::{
        AdjacencySourceProbe, AdjacencySourceRead, HeldKey, Line, RdfFold, SignatureInputs,
        SourceDecision, Term,
    };
    use purrdf_hash::hex::{decode, decode_32};
    use purrdf_iri::vocab::rdf;

    let data = json::read(include_str!("../fixtures/v2/P5/source-index.json")).unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("all-families"))
        .unwrap();
    let author = &case["read"]["held_keys"][0];
    let key_id = decode_32(author[0].as_str().unwrap()).unwrap();
    let public_key = decode(author[2].as_str().unwrap()).unwrap();
    let signatures = || {
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: author[1].as_u64().unwrap(),
                public_key: &public_key,
            }],
        )
    };
    let frozen = case["result"]["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plan| plan["item"].as_u64() == Some(12))
        .unwrap();
    let dense: Vec<_> = frozen["plan"][3]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| [pair[0].as_u64().unwrap(), pair[1].as_u64().unwrap()])
        .collect();
    assert_eq!(dense, [[1, 0], [1, 1], [1, 2], [1, 3]]);
    let predicate_digest = decode_32(frozen["test"][2].as_str().unwrap()).unwrap();
    let subject_digest = decode_32(frozen["test"][3].as_str().unwrap()).unwrap();

    let ReadGraph::Second(graph) = read(SOURCE_ALL, ReadCapacity::default()).unwrap() else {
        panic!("the fixture is a generation two file");
    };
    let mut fold = graph.rdf;
    let (subject, predicate) = fold
        .lines()
        .find_map(|line| match line {
            Line::Quad([subject, predicate, _], None) => {
                let (Some(Term::Iri(s)), Some(Term::Iri(p))) =
                    (fold.term(subject), fold.term(predicate))
                else {
                    return None;
                };
                (TermKey::Iri(s).digest() == subject_digest
                    && TermKey::Iri(p).digest() == predicate_digest)
                    .then_some((subject, predicate))
            }
            _ => None,
        })
        .unwrap();
    let (reifier, target, reifier_graph) = fold
        .lines()
        .find_map(|line| match line {
            Line::ReifierBinding([reifier, target], graph) => Some((reifier, target, graph)),
            _ => None,
        })
        .unwrap();
    let (annotated, annotation_predicate, annotation_graph) = fold
        .lines()
        .find_map(|line| match line {
            Line::Annotation([annotated, predicate, _], _, graph) => {
                Some((annotated, predicate, graph))
            }
            _ => None,
        })
        .unwrap();
    let reifies = fold.intern_term(Term::Iri(rdf::REIFIES.into())).unwrap();
    let unrelated = fold
        .intern_term(Term::Iri("urn:unrelated-graph".into()))
        .unwrap();
    let audience = b"example";
    let limits = ReadLimits::default();
    let sources =
        AdjacencySourceRead::read(SOURCE_ALL, limits, &signatures(), None, audience).unwrap();
    let index = sources.indexes(audience).next().unwrap();
    let forward = AdjacencySourceRead::read_forward(
        SOURCE_ALL,
        NonZeroUsize::MIN,
        limits,
        signatures(),
        None,
        audience,
    )
    .unwrap();
    assert!(sources.indexes(audience).eq(forward.indexes(audience)));
    assert_eq!(
        (index.family, index.revision, index.position + 1),
        (SourceIndexFamily::Adjacency, 1, 12)
    );
    assert_eq!(
        index.identifier,
        decode_32(frozen["plan"][4][1].as_str().unwrap()).unwrap()
    );
    assert_eq!(index.first_frame, frozen["plan"][1].as_u64().unwrap());
    assert_eq!(index.frame_count, frozen["plan"][2].as_u64().unwrap());

    let outgoing = AdjacencySourceProbe::Outgoing {
        graph: None,
        predicate,
        subject,
    };
    let tests: &[(AdjacencySourceProbe, &[[u64; 2]])] = &[
        (outgoing, &dense),
        (
            AdjacencySourceProbe::Incoming {
                graph: None,
                predicate,
                object: subject,
            },
            &[],
        ),
        (
            AdjacencySourceProbe::Predicate {
                graph: None,
                predicate,
            },
            &dense,
        ),
        (
            AdjacencySourceProbe::Outgoing {
                graph: Some(unrelated),
                predicate,
                subject,
            },
            &[],
        ),
        (
            AdjacencySourceProbe::Outgoing {
                graph: reifier_graph,
                predicate: reifies,
                subject: reifier,
            },
            &[[2, 0]],
        ),
        (
            AdjacencySourceProbe::Incoming {
                graph: reifier_graph,
                predicate: reifies,
                object: target,
            },
            &[[2, 0]],
        ),
        (
            AdjacencySourceProbe::Outgoing {
                graph: annotation_graph,
                predicate: annotation_predicate,
                subject: annotated,
            },
            &[[3, 0]],
        ),
    ];
    for (probe, expected) in tests {
        let plan = sources
            .select(
                index,
                audience,
                &fold,
                *probe,
                u64::MAX,
                expected.len() as u64,
            )
            .unwrap();
        assert_eq!(plan.decision, SourceDecision::Restrict);
        assert_eq!(plan.locations, *expected);
        assert_eq!(
            forward
                .select(
                    index,
                    audience,
                    &fold,
                    *probe,
                    u64::MAX,
                    expected.len() as u64
                )
                .unwrap(),
            plan
        );
        assert_eq!(plan.signer, Some(key_id));
    }

    for (audience, probe, payload, locations) in [
        (audience.as_slice(), outgoing, 0, 4),
        (audience.as_slice(), outgoing, u64::MAX, 3),
        (b"other".as_slice(), outgoing, u64::MAX, 4),
        (
            audience.as_slice(),
            AdjacencySourceProbe::Predicate {
                graph: None,
                predicate: target,
            },
            u64::MAX,
            4,
        ),
    ] {
        let plan = sources
            .select(index, audience, &fold, probe, payload, locations)
            .unwrap();
        assert_eq!(plan.decision, SourceDecision::Scan);
        assert_eq!(plan.locations, [] as [[u64; 2]; 0]);
    }
    let unbound = sources
        .select(index, audience, &RdfFold::default(), outgoing, u64::MAX, 4)
        .unwrap();
    assert_eq!(unbound.decision, SourceDecision::Scan);
    let rejected =
        AdjacencySourceRead::read(SOURCE_OMITTED, limits, &signatures(), None, audience).unwrap();
    let contradicted = rejected.indexes(audience).next().unwrap();
    let scan = rejected
        .select(contradicted, audience, &fold, outgoing, u64::MAX, 4)
        .unwrap();
    assert_eq!(scan.decision, SourceDecision::Scan);
}

/// Empty-graph lookup charges exactly one named graph and its key tuple.
/// A blank label from another segment leaves the entire interval eligible.
#[test]
fn adjacency_source_probes_admit_explicit_empty_graphs() {
    use purrdf_gts::v2::{
        AdjacencySourceProbe, AdjacencySourceRead, Line, PayloadReuse, RdfFold, SignatureInputs,
        SourceDecision, Term,
    };
    use purrdf_hash::sha2::Sha256;

    let name = format!("urn:{}", "g".repeat(51));
    let mut fold = RdfFold::default();
    let graph = fold.intern_term(Term::Iri(name.as_str().into())).unwrap();
    fold.add_line(Line::EmptyGraph(graph)).unwrap();
    let mut writer = SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(0, 0)).unwrap();
    writer.add_rdf(&fold).unwrap();
    let digest = TermKey::Iri(&name).digest();
    let tuple = cbor::encode(&Value::Array(vec![
        Value::from("empty"),
        Value::Bytes(digest.to_vec()),
    ]));
    writer
        .add_source_index(&SourceIndex {
            family: SourceIndexFamily::Adjacency,
            law: SummaryLaw::Candidate,
            first_frame: 0,
            frame_count: 2,
            groups: vec![PostingGroup {
                key: Sha256::digest(&tuple).to_vec(),
                position: 1,
                ordinals: vec![0],
            }],
        })
        .unwrap();
    writer.add_commit().unwrap();
    let file = writer.into_inner();
    let audience = b"example";
    let signatures = SignatureInputs::default();
    let source = |decoded_bytes_per_frame| {
        let mut limits = ReadLimits::default();
        limits.second_generation.payload.decoded_bytes_per_frame = decoded_bytes_per_frame;
        AdjacencySourceRead::read(&file, limits, &signatures, None, audience).unwrap()
    };
    // The 59-byte IRI definition and 41-byte tuple fit exactly.
    let exact = source(100);
    let short = source(99);
    let select = |source: &AdjacencySourceRead<'_>, fold: &RdfFold, term| {
        source
            .select(
                source.indexes(audience).next().unwrap(),
                audience,
                fold,
                AdjacencySourceProbe::EmptyGraph(term),
                u64::MAX,
                1,
            )
            .unwrap()
    };
    let matched = select(&exact, &fold, graph);
    assert_eq!(matched.decision, SourceDecision::Order);
    assert_eq!(matched.locations, [[1, 0]]);
    assert_eq!(select(&short, &fold, graph).decision, SourceDecision::Scan);

    for (segment, expected) in [(0, SourceDecision::Order), (1, SourceDecision::Scan)] {
        let blank = fold
            .intern_term(Term::Blank {
                segment,
                label: b"graph".as_slice().into(),
            })
            .unwrap();
        let plan = select(&exact, &fold, blank);
        assert_eq!(plan.decision, expected);
        assert_eq!(plan.locations, [] as [[u64; 2]; 0]);
    }
}

/// Frozen item thirteen keeps both physical aliases and locates the immediate
/// parent of a nested triple through the definition index.
#[test]
fn dictionary_source_probes_preserve_aliases_and_select_immediate_parents() {
    use purrdf_gts::v2::{
        BindingSourceProbe, DictionarySourceProbe, DictionarySourceRead, HeldKey, Line, RdfFold,
        SignatureInputs, SourceDecision, SourceIndexRead, SourceIndexRequest, SourceSelectionProbe,
        Term, TripleComponent,
    };
    use purrdf_hash::hex::{decode, decode_32};

    let data = json::read(include_str!("../fixtures/v2/P5/source-index.json")).unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("all-families"))
        .unwrap();
    let author = &case["read"]["held_keys"][0];
    let key_id = decode_32(author[0].as_str().unwrap()).unwrap();
    let public_key = decode(author[2].as_str().unwrap()).unwrap();
    let signatures = || {
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: author[1].as_u64().unwrap(),
                public_key: &public_key,
            }],
        )
    };
    let frozen = case["result"]["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plan| plan["item"].as_u64() == Some(13))
        .unwrap();
    let aliases: Vec<_> = frozen["plan"][3]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| [pair[0].as_u64().unwrap(), pair[1].as_u64().unwrap()])
        .collect();
    assert_eq!(aliases, [[0, 0], [0, 4]]);

    let ReadGraph::Second(graph) = read(SOURCE_ALL, ReadCapacity::default()).unwrap() else {
        panic!("the fixture is a generation two file");
    };
    let mut fold = graph.rdf;
    let target = fold
        .lines()
        .find_map(|line| match line {
            Line::ReifierBinding([_, target], _) => Some(target),
            _ => None,
        })
        .unwrap();
    let Some(Term::Triple([_, _, nested])) = fold.term(target) else {
        panic!("the reifier has a triple target");
    };
    let nested = *nested;
    let Some(Term::Triple([_, _, leaf])) = fold.term(nested) else {
        panic!("the target contains a nested triple");
    };
    let Some(Term::Typed { lexical, datatype }) = fold.term(*leaf) else {
        panic!("the inner triple has a typed literal object");
    };
    let Some(Term::Iri(datatype)) = fold.term(*datatype) else {
        panic!("the literal has a datatype IRI");
    };
    let mut ancestor_terms = RdfFold::default();
    let datatype = ancestor_terms
        .intern_term(Term::Iri(datatype.as_ref().into()))
        .unwrap();
    let leaf = ancestor_terms
        .intern_term(Term::Typed {
            lexical: lexical.as_ref().into(),
            datatype,
        })
        .unwrap();
    let alternate = ancestor_terms
        .intern_term(Term::Typed {
            lexical: format!("0{lexical}").into(),
            datatype,
        })
        .unwrap();
    let subject = fold.intern_term(Term::Iri("urn:s".into())).unwrap();
    assert_eq!(
        TermKey::Iri("urn:s").digest(),
        decode_32(frozen["test"][1].as_str().unwrap()).unwrap()
    );
    let absent = fold.intern_term(Term::Iri("urn:unrelated".into())).unwrap();
    let audience = b"example";
    let limits = ReadLimits::default();
    let sources =
        DictionarySourceRead::read(SOURCE_ALL, limits, &signatures(), None, audience).unwrap();
    let index = sources.indexes(audience).next().unwrap();
    let forward = DictionarySourceRead::read_forward(
        SOURCE_ALL,
        NonZeroUsize::MIN,
        limits,
        signatures(),
        None,
        audience,
    )
    .unwrap();
    assert!(sources.indexes(audience).eq(forward.indexes(audience)));
    assert_eq!(
        (index.family, index.revision, index.position + 1),
        (SourceIndexFamily::Dictionary, 1, 13)
    );
    assert_eq!(
        index.identifier,
        decode_32(frozen["plan"][4][1].as_str().unwrap()).unwrap()
    );
    assert_eq!(index.first_frame, frozen["plan"][1].as_u64().unwrap());
    assert_eq!(index.frame_count, frozen["plan"][2].as_u64().unwrap());

    let parent = |slot, term| DictionarySourceProbe::ParentComponent { slot, term };
    let term = DictionarySourceProbe::Definition;
    let select = |fold: &RdfFold, probe, limit| {
        sources
            .select(index, audience, fold, probe, u64::MAX, limit)
            .unwrap()
    };
    let probes: &[(DictionarySourceProbe, &[[u64; 2]])] = &[
        (term(subject), &aliases),
        (term(absent), &[]),
        (term(nested), &[[0, 6]]),
        (term(target), &[[0, 7]]),
        (parent(TripleComponent::Subject, subject), &[[0, 6], [0, 7]]),
        (parent(TripleComponent::Object, nested), &[[0, 7]]),
        (parent(TripleComponent::Object, target), &[]),
    ];
    for (probe, expected) in probes {
        let plan = select(&fold, *probe, expected.len() as u64);
        assert_eq!(
            forward
                .select(
                    index,
                    audience,
                    &fold,
                    *probe,
                    u64::MAX,
                    expected.len() as u64
                )
                .unwrap(),
            plan
        );
        assert_eq!(plan.decision, SourceDecision::Restrict);
        assert_eq!(plan.locations, *expected);
        assert_eq!(plan.signer, Some(key_id));
    }
    for plan in [
        select(&fold, term(subject), 1),
        select(&fold, parent(TripleComponent::Predicate, nested), 2),
        select(&RdfFold::default(), term(subject), 2),
        sources
            .select(index, b"other", &fold, term(subject), u64::MAX, 2)
            .unwrap(),
    ] {
        assert_eq!(plan.decision, SourceDecision::Scan);
        assert_eq!(plan.locations, [] as [[u64; 2]; 0]);
    }
    for (segment, expected) in [(0, SourceDecision::Restrict), (1, SourceDecision::Scan)] {
        let blank = fold
            .intern_term(Term::Blank {
                segment,
                label: b"unmatched".as_slice().into(),
            })
            .unwrap();
        let plan = select(&fold, term(blank), 0);
        assert_eq!(plan.decision, expected);
        assert_eq!(plan.locations, [] as [[u64; 2]; 0]);
    }

    let offset = offset_of_nth_frame(SOURCE_ALL, 26, 4);
    let item = Item::first(&SOURCE_ALL[offset..]).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let payload =
        cbor::decode_deterministic(frame.field(FrameField::Payload), cbor::Limits::default())
            .unwrap();
    // The two parent hops and the final miss each examine the entire payload.
    let exact = 3 * payload.as_bytes().unwrap().len() as u64;
    let walk = |reader: &DictionarySourceRead<'_>, payload, locations| {
        reader
            .select_ancestors(
                index,
                audience,
                &ancestor_terms,
                (TripleComponent::Object, leaf),
                payload,
                locations,
            )
            .unwrap()
    };
    let ancestors = walk(&sources, exact, 2);
    assert_eq!(ancestors.decision, SourceDecision::Restrict);
    assert_eq!(ancestors.locations, [[0, 6], [0, 7]]);
    assert_eq!(ancestors.signer, Some(key_id));
    assert_eq!(walk(&forward, exact, 2), ancestors);
    // The same physical directory can serve mixed probes. Coordinates
    // from another family must never authorize an empty answer.
    let binding = &case["result"]["plans"][0];
    for directory in [
        SourceIndexRead::prepare(SOURCE_ALL, limits, &signatures(), None, audience).unwrap(),
        SourceIndexRead::prepare_forward(
            SOURCE_ALL,
            NonZeroUsize::MIN,
            limits,
            signatures(),
            None,
            audience,
        )
        .unwrap(),
    ] {
        let request = SourceIndexRequest {
            segment: index.segment,
            position: index.position,
            probe: SourceSelectionProbe::DictionaryAncestors(
                &ancestor_terms,
                TripleComponent::Object,
                leaf,
            ),
            payload_limit: exact,
            location_limit: 2,
        };
        assert_eq!(
            directory.select_index(audience, request).unwrap().plan,
            ancestors
        );
        let mixed = SourceIndexRequest {
            probe: SourceSelectionProbe::Binding(BindingSourceProbe::TermIri("urn:s")),
            payload_limit: u64::MAX,
            location_limit: u64::MAX,
            ..request
        };
        let wrong = directory.select_index(audience, mixed).unwrap();
        assert_eq!(wrong.plan.decision, SourceDecision::Scan);
        assert_eq!(wrong.comparison, None);
        let bound = SourceIndexRequest {
            position: binding["item"].as_u64().unwrap() - 1,
            ..mixed
        };
        let foreign = directory.select_index(b"other", bound).unwrap();
        assert_eq!(foreign.plan.decision, SourceDecision::Scan);
        assert_eq!(foreign.comparison, None);
        let selected = directory.select_index(audience, bound).unwrap();
        assert_frozen_source_plan(&selected.plan, &binding["plan"]);
    }
    let prefix = &SOURCE_ALL[..offset_of_nth_frame(SOURCE_ALL, 26, 5)];
    let final_index = DictionarySourceRead::read_forward(
        prefix,
        NonZeroUsize::MIN,
        limits,
        signatures(),
        None,
        audience,
    )
    .unwrap();
    let end_plan = walk(&final_index, exact, 2);
    assert_eq!(end_plan.decision, SourceDecision::Order);
    assert_eq!(end_plan.locations, ancestors.locations);
    for (payload, locations) in [(exact - 1, 2), (exact, 1)] {
        let refused = walk(&sources, payload, locations);
        assert_eq!(walk(&forward, payload, locations), refused);
        assert_eq!(refused.decision, SourceDecision::Scan);
        assert_eq!(refused.locations, [] as [[u64; 2]; 0]);
    }
    let different = sources
        .select_ancestors(
            index,
            audience,
            &ancestor_terms,
            (TripleComponent::Object, alternate),
            exact,
            0,
        )
        .unwrap();
    assert_eq!(different.decision, SourceDecision::Restrict);
    assert_eq!(different.locations, [] as [[u64; 2]; 0]);
    assert_eq!(
        forward
            .select_ancestors(
                index,
                audience,
                &ancestor_terms,
                (TripleComponent::Object, alternate),
                exact,
                0,
            )
            .unwrap(),
        different
    );
}

/// Both a referenced spelling and referenced octets survive a dictionary
/// miss. Neither can prove that an enclosing triple is absent.
#[test]
fn dictionary_residuals_keep_referenced_values_on_both_reads() {
    use super::{Data, Raw, chain, groups, posting, raw_source_index};
    use purrdf_gts::v2::{
        DictionarySourceProbe, DictionarySourceRead, RdfFold, SignatureInputs, SourceDecision,
        Term, TripleComponent,
    };
    use purrdf_hash::sha2::Sha256;

    let mut out = SegmentWriter::new(Vec::new()).unwrap();
    let name = out.add_value(b"cat").unwrap();
    let value = out.into_inner();
    // P3 section 2.2. The language literal and octets share the same value.
    let mut payload = vec![0x82, 0x82, 0x86, 5, 0x81];
    head::write_bytes(&mut payload, &name.digest).unwrap();
    payload.extend([0x81, 3, 0x81, 2, 0x80, 0x81, 0, 0x83, 7, 0x81]);
    head::write_bytes(&mut payload, &name.digest).unwrap();
    payload.extend([0x81, 3, 0x81, 0x62, b'e', b'n']);
    let content = [0x84, 0, 0x82, 0x82, 5, 1, 0x82, 7, 1, 1, 1];
    let terms = Raw {
        code: FrameType::Terms as u64,
        content: cbor::decode_deterministic(&content, cbor::Limits::default()).unwrap(),
        payload,
        broken_link: false,
        bad_signatures: false,
    };
    // Without the chunk, both by-reference definitions keep their slots
    // but neither supplies a term. Later readable definitions still match.
    let mut damaged = chain(&[
        fixture_frame(&value, FrameType::Value),
        Raw {
            code: terms.code,
            content: terms.content.clone(),
            payload: terms.payload.clone(),
            broken_link: false,
            bad_signatures: false,
        },
    ]);
    let residual = posting(&Sha256::digest(&[0x80]), 2, 0, &Data::List(vec![1]));
    let file = chain(&[
        fixture_frame(&value, FrameType::Chunk),
        fixture_frame(&value, FrameType::Value),
        terms,
        raw_source_index(5, 2, 1, groups(&[residual])),
    ]);
    let mut fold = RdfFold::default();
    let literal = fold
        .intern_term(Term::Language {
            lexical: "cat".into(),
            language: "en".into(),
            direction: None,
        })
        .unwrap();
    let other = fold.intern_term(Term::Iri("urn:unrelated".into())).unwrap();
    damaged.extend_from_slice(&file);
    let probe =
        purrdf_gts::v2::DefinitionQuery::Values([purrdf_gts::v2::TypedValue::Octets(b"cat"); 2]);
    let read = purrdf_gts::v2::AttachmentRead::read_indexed(
        &damaged,
        ReadLimits::default(),
        &SignatureInputs::default(),
        None,
        b"example",
    )
    .unwrap()
    .unwrap();
    for payload in [0, u64::MAX] {
        let matches = read.select_definitions(probe, payload, 2).unwrap();
        let [row] = matches.rows.as_slice() else {
            panic!("one readable stored value")
        };
        assert_eq!((row.segment, row.position, row.ordinal), (1, 2, 1));
    }
    let limits = ReadLimits::default();
    let audience = b"example";
    let keys = SignatureInputs::default();
    let whole = DictionarySourceRead::read(&file, limits, &keys, None, audience).unwrap();
    let forward =
        DictionarySourceRead::read_forward(&file, NonZeroUsize::MIN, limits, keys, None, audience)
            .unwrap();
    for source in [&whole, &forward] {
        let index = source.indexes(audience).next().unwrap();
        assert_eq!(index.comparison, SummaryClaim::Verified);
        for term in [literal, other] {
            let probe = DictionarySourceProbe::Definition(term);
            let plan = source
                .select(index, audience, &fold, probe, u64::MAX, 2)
                .unwrap();
            assert_eq!(plan.decision, SourceDecision::Order);
            assert_eq!(plan.locations, [[2, 0], [2, 1]]);
        }
        let walk = source
            .select_ancestors(
                index,
                audience,
                &fold,
                (TripleComponent::Object, literal),
                u64::MAX,
                2,
            )
            .unwrap();
        assert_eq!(walk.decision, SourceDecision::Scan);
    }
}

/// A sealed prefix withholds source-index authority, and a recognized sealed
/// target contradicts the string index even without an opening key.
#[test]
fn sealed_query_sources_grant_no_index_authority() {
    let source = include_bytes!("../fixtures/v2/P5/source-index.sealed.bin").as_slice();
    let string = substring_fixture("string-index.sealed.bin");
    for (file, kind, position, finding, expected) in [
        (
            source,
            SOURCE_INDEX,
            13,
            FrameRecordFinding::SourceIndex,
            SummaryClaim::Unverified,
        ),
        (
            string,
            STRING_INDEX,
            12,
            FrameRecordFinding::StringIndex,
            SummaryClaim::Contradicted,
        ),
    ] {
        let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
            panic!("a generation two file")
        };
        assert!(
            graph
                .frame_wire
                .iter()
                .any(|frame| { frame.position == position && frame.frame_type == Some(kind) })
        );
        assert_eq!(
            graph
                .frame_content_findings(0, position)
                .unwrap()
                .filter(|candidate| *candidate == finding)
                .count(),
            usize::from(expected == SummaryClaim::Contradicted)
        );
        for width in [1, file.len()] {
            let mut stream = Stream::new(ReadCapacity::default());
            let mut cursor = ResultCursor::default();
            let mut claim = None;
            let mut observe = |frame: &purrdf_gts::v2::forward::FrameFoldResult| {
                if frame.position == position as u64 && frame.frame_type == Some(kind) {
                    claim = frame.findings.index_claim;
                }
            };
            for bytes in file.chunks(width) {
                stream
                    .feed(bytes, |event| {
                        if let Event::Fold(frame) = event {
                            observe(&frame);
                        }
                    })
                    .unwrap();
            }
            stream
                .result_delta(true, &mut cursor, |change| {
                    if let FrameFoldChange::Set(frame) = change {
                        observe(frame);
                    }
                })
                .unwrap();
            assert_eq!(claim, Some(expected));
        }
    }
}
