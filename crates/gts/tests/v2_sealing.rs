// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! GTS P8 primitive, recipient wrapping and sealed state known answers.

use purrdf_gts::v2::sealing::{RecipientPublicKey, RecipientSecretKey};
use purrdf_hash::hex;
use purrdf_lex::json;

fn bytes<const N: usize>(v: &json::Value) -> [u8; N] {
    hex::decode(v.as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap()
}

#[test]
fn xwing_matches_the_draft_encapsulation_and_decapsulation() {
    let fixture = json::read(include_str!("fixtures/v2/P8/xwing-kat.json")).unwrap();
    for case in fixture["cases"].as_array().unwrap() {
        let secret = RecipientSecretKey::from_seed(&bytes(&case["seed"]));
        let public = RecipientPublicKey::from_bytes(&bytes(&case["pk"])).unwrap();
        assert_eq!(secret.public_key(), &public);
        assert_eq!(public.identifier(), bytes(&case["recipient_key_id"]));
        let (ciphertext, shared) = public.encapsulate(&bytes(&case["eseed"]));
        assert_eq!(ciphertext, bytes(&case["ct"]));
        assert_eq!(*shared, bytes(&case["ss"]));
        assert_eq!(*secret.decapsulate(&ciphertext), *shared);
        let mut invalid = *public.as_bytes();
        invalid[..2].copy_from_slice(&[0xff, 0x0f]);
        assert_eq!(
            RecipientPublicKey::from_bytes(&invalid).unwrap_err().value,
            4095
        );
        let mut changed = ciphertext;
        changed[0] ^= 1;
        assert_ne!(*secret.decapsulate(&changed), *shared);
    }
}

#[test]
fn hpke_opens_and_reproduces_the_frozen_segment_key_wrap() {
    use purrdf_gts::v2::sealing::{SegmentKey, WrappedKey};
    let fixture = json::read(include_str!("fixtures/v2/P8/p8-wrap-kat.json")).unwrap();
    let case = &fixture["cases"][0];
    let recipient = RecipientSecretKey::from_seed(&bytes(
        &case["read"]["sealing_input"]["recipient_keys"][0]["seed"],
    ));
    let result = &case["result"];
    let info = hex::decode(result["info"].as_str().unwrap()).unwrap();
    let opener = info[3..35].try_into().unwrap();
    let target = info[72..104].try_into().unwrap();
    let seed = std::array::from_fn(|i| 0x80 + i as u8);
    let original = SegmentKey::from_bytes(bytes(&result["unwrapped_sk"]));
    let frozen = WrappedKey {
        encapsulation: bytes(&result["encapsulation"]),
        wrapped: bytes(&result["wrapped"]),
    };
    assert_eq!(
        recipient
            .public_key()
            .wrap(opener, target, &original, &seed)
            .unwrap(),
        frozen
    );
    let opened = recipient.unwrap_key(opener, target, &frozen).unwrap();
    assert_eq!(
        recipient
            .public_key()
            .wrap(opener, target, &opened, &seed)
            .unwrap(),
        frozen
    );
    assert!(recipient.unwrap_key(opener, &[0xff; 32], &frozen).is_err());
}

#[test]
fn registered_seal_reopens_the_frozen_inner_frame_with_admitted_storage() {
    use purrdf_gts::v2::{
        FrameField, Header, Item, PayloadBudget, PayloadCapacity, PayloadRefusal, ReadCapacity,
        ReadFailure,
        sealing::{InnerFrame, InnerKind, SealAddress, SealError, SegmentKey},
    };
    use purrdf_lex::cbor::head;
    let mut wire = include_bytes!("fixtures/v2/P8/p8-seal-kat.bin").as_slice();
    let header = Item::first(wire).unwrap().unwrap();
    let h = Header::decode(header).unwrap();
    let opener = h.identifier().unwrap();
    wire = &wire[header.bytes().len()..];
    let keys = Item::first(wire).unwrap().unwrap();
    wire = &wire[keys.bytes().len()..];
    let sealed = Item::first(wire)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let address = SealAddress {
        opener: &opener,
        key_id: &[0x11; 32],
        context: b"file-1",
        index: 0,
        ordinal: 1,
    };
    let synthetic = sealed.field(FrameField::Content)[5..].try_into().unwrap();
    let ciphertext = head::read_bytes(&mut sealed.field(FrameField::Payload)).unwrap();
    let key = SegmentKey::from_bytes(std::array::from_fn(|i| i as u8));
    let stored = ciphertext.len() as u64;
    let budget_for = |limit| {
        PayloadBudget::new(PayloadCapacity {
            stored_bytes_per_frame: limit,
            ..ReadCapacity::default().payload
        })
    };
    let mut short = budget_for(stored - 1);
    assert!(matches!(
        key.open_frame(address, synthetic, ciphertext, h.registry_version(), &mut short, |_| ()),
        Err(ReadFailure::PayloadRefusal(PayloadRefusal::StoredSize(length))) if length == stored
    ));
    assert_eq!(short.charged(), 0);
    let mut budget = budget_for(stored);
    let result = key
        .open_frame(
            address,
            synthetic,
            ciphertext,
            h.registry_version(),
            &mut budget,
            |opened| {
                assert_eq!(opened.kind, InnerKind::Pack);
                key.seal_frame(
                    address,
                    InnerFrame {
                        kind: opened.kind,
                        content: opened.content,
                        payload: &opened.payload,
                    },
                    || Ok((1 << 32) - 1),
                )
                .unwrap()
            },
        )
        .unwrap();
    assert_eq!(result.ciphertext, ciphertext);
    assert_eq!(&result.synthetic, synthetic);
    assert_eq!(budget.charged(), 44);
    let mut altered = *synthetic;
    altered[31] ^= 1;
    let rejected = key.open_frame(
        address,
        &altered,
        ciphertext,
        h.registry_version(),
        &mut budget,
        |_| panic!("a failed commitment cannot release content"),
    );
    assert!(matches!(
        rejected,
        Err(ReadFailure::Seal(SealError::Commitment))
    ));
    let mut altered = ciphertext.to_vec();
    altered[0] ^= 1;
    let rejected = key.open_frame(
        address,
        synthetic,
        &altered,
        h.registry_version(),
        &mut budget,
        |_| panic!("failed authentication cannot release content"),
    );
    assert!(matches!(rejected, Err(ReadFailure::Seal(SealError::Aead))));
}

#[test]
fn sealing_preserves_the_inner_grammar_and_key_reservation_causes() {
    use purrdf_gts::v2::{
        MalformedReason, WireError,
        sealing::{InnerFrame, InnerKind, SealAddress, SealError, SegmentKey},
    };
    use std::{error::Error, io};

    let key = SegmentKey::from_bytes([7; 32]);
    let address = SealAddress {
        opener: &[3; 32],
        key_id: &[4; 32],
        context: b"example",
        index: 0,
        ordinal: 1,
    };
    let valid = InnerFrame {
        kind: InnerKind::EmptyGraphs,
        content: &[0x81, 0x00],
        payload: &[0x81, 0x80],
    };
    assert!(matches!(
        key.seal_frame(address, valid, || Ok(1 << 32)),
        Err(SealError::Usage)
    ));
    let refusal = key
        .seal_frame(address, valid, || {
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .unwrap_err();
    assert!(
        matches!(&refusal, SealError::Reservation(cause) if cause.kind() == io::ErrorKind::PermissionDenied)
    );
    assert!(refusal.source().unwrap().is::<io::Error>());
    let invalid = InnerFrame {
        content: &[0x80],
        ..valid
    };
    let rejected = key
        .seal_frame(address, invalid, || {
            panic!("malformed content cannot reserve a use")
        })
        .unwrap_err();
    assert!(matches!(
        rejected,
        SealError::Inner(WireError {
            reason: MalformedReason::WrongLength,
            offset: 0
        })
    ));
    assert!(rejected.source().unwrap().is::<WireError>());
}

/// Each paired vector has one keys frame and one sealed frame. The P7 result
/// supplies the two item positions and the verdict independently of this reader.
fn check_inner_case(wire: &[u8], manifest: &str) {
    use purrdf_gts::v2::{
        FrameField, Header, Item, MalformedReason, PayloadBudget, PayloadDamage, ReadCapacity,
        ReadFailure,
        sealing::{InnerKind, SealAddress, SegmentKey},
    };
    use purrdf_lex::cbor::{self, Value, head};
    let manifest = json::read(manifest).unwrap();
    let case = &manifest["cases"][0];
    let report = hex::decode(case["read_result"].as_str().unwrap()).unwrap();
    let decoded = cbor::decode(&report, cbor::Limits::default()).unwrap();
    fn array(v: &Value) -> &[Value] {
        v.as_array().unwrap()
    }
    let n = |v: &Value| usize::try_from(v.as_integer().unwrap()).unwrap();
    let file = array(&array(&decoded)[6]);
    let [segment] = array(&file[1]) else {
        panic!("expected one segment")
    };
    let segment = array(segment);
    let header = Header::decode(Item::first(&wire[n(&segment[1])..]).unwrap().unwrap()).unwrap();
    let [table, sealed] = array(&segment[16]) else {
        panic!("expected keys and seal")
    };
    let envelope = |frame: &Value| {
        Item::first(&wire[n(&array(frame)[1])..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap()
    };
    let table = envelope(table);
    let table = head::read_bytes(&mut table.field(FrameField::Payload)).unwrap();
    let table = cbor::decode(table, cbor::Limits::default()).unwrap();
    let entry = array(&array(&array(&table)[0])[0]);
    let source = &case["read"]["sealing_input"]["segment_keys"][0];
    assert_eq!(
        entry[0].as_bytes().unwrap(),
        &bytes::<32>(&source["key_id"])
    );
    let key = SegmentKey::from_bytes(bytes(&source["segment_key"]));
    let seal = envelope(sealed);
    let fields = cbor::decode(seal.field(FrameField::Content), cbor::Limits::default()).unwrap();
    let fields = array(&fields);
    let address = SealAddress {
        opener: &header.identifier().unwrap(),
        key_id: entry[0].as_bytes().unwrap().try_into().unwrap(),
        context: entry[2].as_bytes().unwrap(),
        index: fields[0].as_integer().unwrap().try_into().unwrap(),
        ordinal: fields[1].as_integer().unwrap().try_into().unwrap(),
    };
    let opened = key.open_frame(
        address,
        fields[2].as_bytes().unwrap().try_into().unwrap(),
        head::read_bytes(&mut seal.field(FrameField::Payload)).unwrap(),
        header.registry_version(),
        &mut PayloadBudget::new(ReadCapacity::default().payload),
        |inner| inner.kind,
    );
    let frame = array(sealed);
    if array(&frame[8]).len() == 1 && n(&array(&frame[8])[0]) == 1 {
        assert_eq!(opened.unwrap(), InnerKind::Pack);
    } else {
        let [finding] = array(&frame[10]) else {
            panic!("expected one rejection")
        };
        let finding = array(finding);
        let expected = (n(&finding[0]), n(&array(&finding[1])[1]));
        let actual = match opened.unwrap_err() {
            ReadFailure::Wire(e) => (
                7,
                match e.reason {
                    MalformedReason::WrongLength => 5,
                    MalformedReason::OutOfRange => 6,
                    MalformedReason::NotDeterministic => 3,
                    other => panic!("unexpected inner grammar violation {other:?}"),
                },
            ),
            ReadFailure::PayloadDamage(PayloadDamage::DecodeFailed(_)) => (13, 16),
            other => panic!("unexpected inner diagnosis {other:?}"),
        };
        assert_eq!(actual, expected, "{}", manifest["name"].as_str().unwrap());
    }
}

#[test]
fn frozen_inner_frames_follow_grammar_padding_and_payload_precedence() {
    macro_rules! check {
        ($name:literal) => {
            check_inner_case(
                include_bytes!(concat!("fixtures/v2/P8/", $name, ".bin")),
                include_str!(concat!("fixtures/v2/P8/", $name, ".json")),
            );
        };
    }
    check!("p8-inner-precedence");
    check!("p8-inner-external-length");
    check!("p8-inner-grammar");
    check!("p8-inner-payload");
    check!("p8-padding");
}

fn named_graph(iri: &str) -> purrdf_gts::v2::RdfFold {
    use purrdf_gts::v2::{Line, RdfFold, Term};
    let mut fold = RdfFold::default();
    let id = fold.intern_term(Term::Iri(iri.into())).unwrap();
    fold.add_line(Line::EmptyGraph(id)).unwrap();
    fold
}

#[test]
fn four_recipients_reopen_signed_public_and_private_checkpoints() {
    use purrdf_gts::{
        cose::SigningKeyRef,
        v2::{
            Audience, FileEnd, HeldKey, ReadGraph, ReadLimits, RecipientWriter, SignatureInputs,
            Visibility, WrapRecipient, read_with_inputs,
            sealing::{RecipientInput, SealingInputs, SegmentKey},
        },
    };
    let seeds = [[0x53; 32], [0x61; 32], [0x70; 32], [0xd1; 32]];
    let secret = seeds.map(|seed| RecipientSecretKey::from_seed(&seed));
    let randomness = [[0x23; 64], [0x59; 64], [0x8a; 64], [0xc2; 64]];
    let recipients: [WrapRecipient<'_>; 4] = std::array::from_fn(|i| WrapRecipient {
        public: secret[i].public_key(),
        randomness: &randomness[i],
    });
    let all = SegmentKey::from_bytes([0x5a; 32]);
    let subset = SegmentKey::from_bytes([0x9f; 32]);
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    let id = [0x33; 32];
    let overlap_id = [0x11; 32];
    writer
        .add_audience(Audience {
            id,
            context: b"release/1",
            key: &all,
            recipients: &recipients,
        })
        .unwrap();
    let overlap_random = [[0x99; 64], [0x75; 64]];
    let overlap: [WrapRecipient<'_>; 2] = std::array::from_fn(|i| WrapRecipient {
        public: secret[i].public_key(),
        randomness: &overlap_random[i],
    });
    writer
        .add_audience(Audience {
            id: overlap_id,
            context: b"review/1",
            key: &subset,
            recipients: &overlap,
        })
        .unwrap();
    let signing = purrdf_gts::cose::composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let signers = [SigningKeyRef::Composite(&signing)];
    writer
        .add_public_rdf(&named_graph("https://example.org/release"))
        .unwrap();
    let public = writer
        .add_signed_commit_with_mode(&signers, purrdf_gts::v2::CompositeSigning::Deterministic)
        .unwrap();
    let inventory = "https://example.org/inventory-restricted";
    let private = named_graph(inventory);
    let mut uses = 0u64;
    let reserve = || {
        let n = uses;
        uses += 1;
        Ok(n)
    };
    writer.add_private_rdf(&id, &private, reserve).unwrap();
    let shared = writer
        .add_signed_commit_with_mode(&signers, purrdf_gts::v2::CompositeSigning::Deterministic)
        .unwrap();
    let smaller = "https://example.org/overlap";
    let mut uses = 0u64;
    writer
        .add_private_rdf(&overlap_id, &named_graph(smaller), || {
            let n = uses;
            uses += 1;
            Ok(n)
        })
        .unwrap();
    let limited = writer
        .add_signed_commit_with_mode(&signers, purrdf_gts::v2::CompositeSigning::Deterministic)
        .unwrap();
    let wire = writer.into_inner();
    assert!(
        !wire
            .windows(inventory.len())
            .any(|w| w == inventory.as_bytes())
    );
    let ReadGraph::Second(discovered) = read_with_inputs(
        &wire,
        ReadLimits::default(),
        &SignatureInputs::default(),
        None,
    )
    .unwrap() else {
        panic!("v2")
    };
    let key_id = discovered.signatures[0].checks[0].key_id;
    let verifying = signing.verifying_key().to_bytes();
    let signatures = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: 2,
            public_key: &verifying,
        }],
    );
    let hold = |seed: &[u8; 32], recipient: &RecipientSecretKey| {
        SealingInputs::new(
            &[],
            &[RecipientInput {
                suite: 1,
                id: recipient.public_key().identifier(),
                seed,
            }],
        )
        .unwrap()
    };
    let check = |keys: Option<&SealingInputs>, has_inventory: bool, has_overlap: bool| {
        let ReadGraph::Second(graph) =
            read_with_inputs(&wire, ReadLimits::default(), &signatures, keys).unwrap()
        else {
            panic!("v2")
        };
        assert_eq!(graph.end, FileEnd::AtAuthenticatedCommit);
        assert!(
            graph
                .signatures
                .iter()
                .all(|frame| frame.checks[0].authenticated)
        );
        assert_eq!(
            graph
                .read_state(&public)
                .unwrap()
                .unwrap()
                .rdf
                .lines()
                .count(),
            1
        );
        assert_eq!(
            graph
                .read_state(&shared)
                .unwrap()
                .map(|s| s.rdf.lines().count()),
            has_inventory.then_some(2)
        );
        assert_eq!(
            graph
                .read_state(&limited)
                .unwrap()
                .map(|s| s.rdf.lines().count()),
            has_overlap.then_some(3)
        );
        let has = |iri: &str| {
            graph
                .rdf
                .terms()
                .any(|term| matches!(term,purrdf_gts::v2::Term::Iri(value) if value==iri))
        };
        assert_eq!(has(inventory), has_inventory);
        assert_eq!(has(smaller), has_overlap);
        if !has_inventory {
            assert!(!format!("{graph:?}").contains(inventory));
            assert_eq!(
                graph.visibility,
                Visibility::Incomplete {
                    unfolded_suppress: 0,
                    unopened_sealed: 4,
                    unauthenticated_suppress: 0
                }
            );
        }
    };
    check(None, false, false);
    for (i, key) in secret.iter().enumerate() {
        check(Some(&hold(&seeds[i], key)), true, i < 2);
    }
    let other = [0xf3; 32];
    check(
        Some(&hold(&other, &RecipientSecretKey::from_seed(&other))),
        false,
        false,
    );
    let wrong = purrdf_gts::v2::sealing::SegmentInput {
        id,
        key: &[0xe1; 32],
    };
    let wrong = SealingInputs::new(&[wrong], &[]).unwrap();
    check(Some(&wrong), false, false);
}

#[test]
fn keyless_signed_history_hides_the_private_row_count() {
    use purrdf_gts::{
        cose::SigningKeyRef,
        v2::{
            Audience, FileEnd, HeldKey, Line, RdfFold, ReadGraph, ReadLimits, RecipientWriter,
            SignatureInputs, Term, read_with_inputs,
            sealing::{SealingInputs, SegmentInput, SegmentKey},
        },
    };
    let signer = purrdf_gts::cose::composite::SigningKey::from_bytes(&[11; 64]).unwrap();
    let signers = [SigningKeyRef::Composite(&signer)];
    let verifying = signer.verifying_key().to_bytes();
    let key = SegmentKey::from_bytes([42; 32]);
    let id = [7; 32];
    let material = SealingInputs::new(&[SegmentInput { id, key: &[42; 32] }], &[]).unwrap();
    let mut reservations = 0;
    let mut read = |count: u8, context: &[u8]| {
        let mut writer = RecipientWriter::new(Vec::new()).unwrap();
        writer
            .add_audience(Audience {
                id,
                context,
                key: &key,
                recipients: &[],
            })
            .unwrap();
        writer
            .add_public_rdf(&named_graph("https://example.org/public"))
            .unwrap();
        let public = writer
            .add_signed_commit_with_mode(&signers, purrdf_gts::v2::CompositeSigning::Deterministic)
            .unwrap();
        let mut inventory = RdfFold::default();
        for row in 0..count {
            let iri = format!("https://example.org/private/{row:02}");
            let graph = inventory.intern_term(Term::Iri(iri.into())).unwrap();
            inventory.add_line(Line::EmptyGraph(graph)).unwrap();
        }
        writer
            .add_private_rdf(&id, &inventory, || {
                let used = reservations;
                reservations += 1;
                Ok(used)
            })
            .unwrap();
        let private = writer
            .add_signed_commit_with_mode(&signers, purrdf_gts::v2::CompositeSigning::Deterministic)
            .unwrap();
        let wire = writer.into_inner();
        let ReadGraph::Second(discovery) = read_with_inputs(
            &wire,
            ReadLimits::default(),
            &SignatureInputs::default(),
            None,
        )
        .unwrap() else {
            panic!("v2")
        };
        let key_id = discovery.signatures[0].checks[0].key_id;
        let sig = SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: 2,
                public_key: &verifying,
            }],
        );
        let ReadGraph::Second(held) =
            read_with_inputs(&wire, ReadLimits::default(), &sig, Some(&material)).unwrap()
        else {
            panic!("v2")
        };
        assert_eq!(
            held.read_state(&private)
                .unwrap()
                .unwrap()
                .rdf
                .lines()
                .count(),
            1 + usize::from(count)
        );
        let ReadGraph::Second(keyless) =
            read_with_inputs(&wire, ReadLimits::default(), &sig, None).unwrap()
        else {
            panic!("v2")
        };
        assert_eq!(keyless.end, FileEnd::AtAuthenticatedCommit);
        let publication = keyless.read_state(&public).unwrap().unwrap();
        assert_eq!(publication.rdf.lines().count(), 1);
        assert!(keyless.read_state(&private).unwrap().is_none());
        assert_eq!(keyless.rdf.lines().count(), 1);
        assert_eq!(keyless.rdf.terms().count(), 1);
        assert!(!format!("{keyless:?}").contains("example.org/private"));
        assert!(keyless.frame_failures.is_empty());
        assert_eq!(keyless.sealed_member_findings, []);
        (
            public,
            keyless.visibility,
            keyless.left_out,
            keyless.key_findings,
            keyless
                .frame_wire
                .iter()
                .map(|f| (f.position, f.frame_type, f.link, f.payload))
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(read(1, b"first-file"), read(12, b"second-file"));
}

#[test]
fn a_sealed_blob_commit_names_its_state_only_to_a_holder_with_one_candidate() {
    use purrdf_gts::v2::{
        ReadGraph, ReadLimits, SignatureInputs, read_with_inputs,
        sealing::{KeyFinding, KeyFindingReason, RecipientInput, SealingInputs, SegmentInput},
    };
    use purrdf_lex::cbor;
    let wire = include_bytes!("fixtures/v2/P8/p8-state-sealed-blob.bin");
    let manifest = json::read(include_str!("fixtures/v2/P8/p8-state-sealed-blob.json")).unwrap();
    let report = hex::decode(manifest["cases"][0]["read_result"].as_str().unwrap()).unwrap();
    let result = cbor::decode(&report, cbor::Limits::default()).unwrap();
    let file = result.as_array().unwrap()[6].as_array().unwrap();
    let segment = file[1].as_array().unwrap()[0].as_array().unwrap();
    let last = segment[16]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .as_array()
        .unwrap();
    let offset = usize::try_from(last[1].as_integer().unwrap()).unwrap();
    let frame = purrdf_gts::v2::Item::first(&wire[offset..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let commit = cbor::head::read_bytes(&mut frame.field(purrdf_gts::v2::FrameField::Identifier))
        .unwrap()
        .try_into()
        .unwrap();
    let wrap = json::read(include_str!("fixtures/v2/P8/p8-wrap-kat.json")).unwrap();
    let custody = &wrap["cases"][0];
    let r = &custody["read"]["sealing_input"]["recipient_keys"][0];
    let seed = bytes(&r["seed"]);
    let id = [0x11; 32];
    let recipient = RecipientInput {
        id: bytes(&r["recipient_key_id"]),
        suite: 1,
        seed: &seed,
    };
    let held = SealingInputs::new(
        &[SegmentInput {
            id,
            key: &bytes(&custody["result"]["unwrapped_sk"]),
        }],
        &[],
    )
    .unwrap();
    let conflict = SealingInputs::new(
        &[SegmentInput {
            id,
            key: &[0x99; 32],
        }],
        &[recipient],
    )
    .unwrap();
    for (keys, expected) in [
        (None, Some(KeyFindingReason::SegmentKeyNotHeld { count: 2 })),
        (Some(&held), None),
        (Some(&conflict), Some(KeyFindingReason::KeyConflict)),
    ] {
        let ReadGraph::Second(g) = read_with_inputs(
            wire,
            ReadLimits::default(),
            &SignatureInputs::default(),
            keys,
        )
        .unwrap() else {
            panic!("v2")
        };
        let findings = expected.map(|reason| {
            (
                0,
                KeyFinding {
                    position: 2,
                    reason,
                },
            )
        });
        assert_eq!(g.key_findings, findings.as_slice());
        let resolved = g.read_state(commit).unwrap();
        if expected.is_none() {
            let state = resolved.unwrap();
            assert_eq!(state.blob_set.len(), 1);
            assert_eq!(state.blob_set[0].name.length, 17);
        } else {
            assert!(resolved.is_none());
            assert!(g.blob_set.is_empty());
        }
    }
}

#[test]
fn complete_wire_known_answers_open_frozen_packs_and_report_keyless_coverage() {
    use purrdf_gts::v2::{
        ReadGraph, ReadLimits, SignatureInputs, Visibility, read_with_inputs,
        sealing::{SealingInputs, SegmentInput},
    };
    let key = std::array::from_fn(|i| i as u8);
    let held = SealingInputs::new(
        &[SegmentInput {
            id: [0x11; 32],
            key: &key,
        }],
        &[],
    )
    .unwrap();
    let wire = include_bytes!("fixtures/v2/P8/p8-seal-kat.bin");
    for keys in [None, Some(&held)] {
        let ReadGraph::Second(graph) = read_with_inputs(
            wire,
            ReadLimits::default(),
            &SignatureInputs::default(),
            keys,
        )
        .unwrap() else {
            panic!("v2")
        };
        if keys.is_some() {
            assert_eq!(
                graph.visibility,
                Visibility::Complete {
                    unauthenticated_suppress: 0
                }
            );
            assert!(
                graph.frame_failures.is_empty(),
                "{:?}",
                graph.frame_failures
            );
            assert_eq!(graph.unreferenced_units.len(), 1);
            assert_eq!(graph.sealed_member_findings, []);
        } else {
            assert_eq!(
                graph.visibility,
                Visibility::Incomplete {
                    unfolded_suppress: 0,
                    unopened_sealed: 2,
                    unauthenticated_suppress: 0
                }
            );
            assert_eq!(graph.unreferenced_units, []);
        }
    }
}

#[test]
fn a_late_keys_envelope_reports_the_earlier_clear_index() {
    use purrdf_gts::v2::{FrameType, Item, ReadGraph, ReadLimits, read_with_limits};
    use purrdf_lex::cbor::{self, Value};
    let mut input: &[u8] = include_bytes!("fixtures/v2/P8/p8-canonical.bin");
    let [header, keys, _, index] = core::array::from_fn(|_| {
        let item = Item::first(input).unwrap().unwrap().bytes();
        input = &input[item.len()..];
        item
    });
    let unsigned = |value: &Value| value.as_integer().and_then(|n| u64::try_from(n).ok());
    let present = |value: &Value| value.as_array().unwrap().get(1).and_then(unsigned);
    for (suffix, sealed) in [(&[][..], false), (keys, true)] {
        let reordered = [header, index, suffix].concat();
        let ReadGraph::Second(graph) = read_with_limits(&reordered, ReadLimits::default()).unwrap()
        else {
            panic!("expected a generation two graph")
        };
        assert_eq!(
            graph.frame_wire[0].frame_type,
            Some(FrameType::Index as u64)
        );
        let mut encoded = Vec::new();
        graph.write_frame_read_result(0, 1, &mut encoded).unwrap();
        let decoded = cbor::decode_deterministic(&encoded, cbor::Limits::DEFAULT).unwrap();
        let frame = decoded.as_array().unwrap();
        assert_eq!(unsigned(&frame[4]), Some(3), "the link stays broken");
        let findings = frame[10].as_array().unwrap();
        let breaks = findings
            .iter()
            .filter(|f| unsigned(&f.as_array().unwrap()[0]) == Some(11));
        assert_eq!(breaks.count(), usize::from(!sealed));
        let mut forbidden = findings
            .iter()
            .map(|f| f.as_array().unwrap())
            .filter(|f| unsigned(&f[0]) == Some(7) && present(&f[1]) == Some(10));
        if sealed {
            let finding = forbidden
                .next()
                .expect("late seal keeps the earlier index finding");
            assert_eq!(present(&finding[3]), Some(1));
            assert_eq!(present(&finding[4]), Some(header.len() as u64));
            assert_eq!(present(&finding[5]), Some(index.len() as u64));
        }
        assert!(forbidden.next().is_none());
    }
}

#[test]
fn whole_sealed_frame_reports_the_inner_decoded_limit() {
    use purrdf_gts::v2::{
        ReadGraph, ReadLimits, SignatureInputs, read_with_inputs,
        sealing::{SealingInputs, SegmentInput},
    };
    use purrdf_lex::cbor::{self, Value};
    let wire = include_bytes!("fixtures/v2/P7/read__capacity__total-sealed.bin");
    let key = core::array::from_fn(|index| u8::try_from(index).unwrap());
    let direct = [SegmentInput {
        id: [0x11; 32],
        key: &key,
    }];
    let keys = SealingInputs::new(&direct, &[]).unwrap();
    let unsigned = |value: &Value| value.as_integer().and_then(|n| u64::try_from(n).ok());
    for (limit, refused_count) in [(109, Some(110)), (114, Some(115)), (115, None)] {
        let mut limits = ReadLimits::default();
        limits.second_generation.payload.decoded_bytes_per_read = limit;
        let ReadGraph::Second(graph) =
            read_with_inputs(wire, limits, &SignatureInputs::default(), Some(&keys)).unwrap()
        else {
            panic!("expected a generation two graph")
        };
        let mut encoded = Vec::new();
        graph.write_frame_read_result(0, 2, &mut encoded).unwrap();
        let frame = cbor::decode_deterministic(&encoded, cbor::Limits::DEFAULT).unwrap();
        let record = frame.as_array().unwrap();
        let state = record[5].as_array().unwrap();
        let expected_state: &[u64] = if refused_count.is_some() {
            &[3, 2]
        } else {
            &[1]
        };
        assert!(
            state
                .iter()
                .map(unsigned)
                .eq(expected_state.iter().copied().map(Some))
        );
        let findings = record[10].as_array().unwrap();
        let mut capacity = findings.iter().filter(|finding| {
            let fields = finding.as_array().unwrap();
            unsigned(&fields[0]) == Some(20)
                && fields[1].as_array().unwrap().get(1).and_then(unsigned) == Some(86)
        });
        if let Some(count) = refused_count {
            // Both refusals name the enclosing frame and the respective full charge.
            let mut expected = hex::decode("87148202185681018202028202188c820218b5820218").unwrap();
            expected.push(count);
            let expected = cbor::decode_deterministic(&expected, cbor::Limits::DEFAULT).unwrap();
            assert_eq!(capacity.next(), Some(&expected), "decoded limit {limit}");
        }
        assert!(capacity.next().is_none(), "decoded limit {limit}");
    }
}

#[test]
fn frozen_audiences_and_damaged_frames_match_their_recipient_visible_evidence() {
    use purrdf_gts::v2::{
        HeldKey, PayloadOutcome, ReadFailure, ReadGraph, ReadLabellingLimits, ReadLimits,
        RebuildState, SignatureInputs, Visibility, read_with_inputs,
        sealing::{KeyFindingReason, RecipientInput, SealError, SealingInputs, SegmentInput},
    };
    use purrdf_lex::cbor;
    macro_rules! fixture {
        ($n:literal) => {
            (
                include_bytes!(concat!("fixtures/v2/P8/", $n, ".bin")).as_slice(),
                include_str!(concat!("fixtures/v2/P8/", $n, ".json")),
            )
        };
    }
    for (wire, manifest) in [
        fixture!("p8-audiences"),
        fixture!("p8-audiences-suppress"),
        fixture!("p8-wrap-kat"),
        fixture!("p8-inner-payload"),
        fixture!("p8-aead"),
        fixture!("p8-commitment"),
        fixture!("p8-seal-scope"),
        fixture!("p8-keys-precedence"),
        fixture!("p8-clear-precedence"),
        fixture!("frame-value-above-header"),
        fixture!("p8-canonical"),
        fixture!("p8-recipient-conflict"),
        fixture!("p8-wrap-conflict"),
        fixture!("p8-wrap-tamper"),
        fixture!("p8-wrap-partial"),
        fixture!("p8-wrap-lengths"),
        fixture!("p8-wrap-precedence"),
        fixture!("p8-state-sealed-blob"),
        fixture!("p8-layout-early-use"),
        fixture!("p8-members"),
        fixture!("p8-members-lookup"),
        fixture!("p8-members-first-below-boundary"),
        fixture!("p8-members-first-names-neighbour"),
        fixture!("p8-members-grammar"),
        fixture!("p8-members-layout-empty"),
        fixture!("p8-members-layout-misplaced"),
        fixture!("p8-members-layout-missing-small"),
        fixture!("p8-failed-openings-order"),
    ] {
        let d = json::read(manifest).unwrap();
        for case in d["cases"].as_array().unwrap() {
            let label = (&d["name"], &case["label"]);
            let report = hex::decode(case["read_result"].as_str().unwrap()).unwrap();
            let result = cbor::decode(&report, cbor::Limits::default()).unwrap();
            let record = result.as_array().unwrap();
            let signatures = record[5].as_array().unwrap();
            let held = signatures[1]
                .as_array()
                .unwrap()
                .iter()
                .map(|key| {
                    let f = key.as_array().unwrap();
                    HeldKey {
                        key_id: f[0].as_bytes().unwrap().try_into().unwrap(),
                        algorithm: f[1].as_integer().unwrap().try_into().unwrap(),
                        public_key: f[2].as_bytes().unwrap(),
                    }
                })
                .collect();
            let trusted = signatures[0]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_bytes().unwrap().try_into().unwrap())
                .collect();
            let signatures = SignatureInputs::new(trusted, held);
            let source = case.get("read").and_then(|read| read.get("sealing_input"));
            let entries = |field: &str| {
                source.map_or(&[][..], |source| {
                    source[field].as_array().unwrap().as_slice()
                })
            };
            let wrapped: Vec<_> = entries("recipient_keys")
                .iter()
                .map(|k| (bytes(&k["recipient_key_id"]), bytes::<32>(&k["seed"])))
                .collect();
            let direct: Vec<_> = entries("segment_keys")
                .iter()
                .map(|k| (bytes(&k["key_id"]), bytes::<32>(&k["segment_key"])))
                .collect();
            let wrapped: Vec<_> = wrapped
                .iter()
                .map(|(id, seed)| RecipientInput {
                    id: *id,
                    seed,
                    suite: 1,
                })
                .collect();
            let direct: Vec<_> = direct
                .iter()
                .map(|(id, key)| SegmentInput { id: *id, key })
                .collect();
            let keys = SealingInputs::new(&direct, &wrapped).unwrap();
            let mut limits = ReadLimits::default();
            limits.labelling = Some(ReadLabellingLimits::default());
            let ReadGraph::Second(g) =
                read_with_inputs(wire, limits, &signatures, Some(&keys)).unwrap()
            else {
                panic!("v2")
            };
            compare_sealing_findings(&g, &record[6], &format!("{label:?}"));
            let file = record[6].as_array().unwrap();
            let number = |v: &cbor::Value| u64::try_from(v.as_integer().unwrap()).unwrap();
            let visible: Vec<_> = file[4].as_array().unwrap().iter().map(number).collect();
            let expected = match visible.as_slice() {
                [1, n] => Visibility::Complete {
                    unauthenticated_suppress: *n,
                },
                [2, s, e, a] => Visibility::Incomplete {
                    unfolded_suppress: *s,
                    unopened_sealed: *e,
                    unauthenticated_suppress: *a,
                },
                _ => panic!("invalid frozen visibility"),
            };
            assert_eq!(g.visibility, expected, "{label:?}");
            assert_eq!(g.left_out, number(&file[6]), "{label:?}");
            use purrdf_gts::v2::{
                FrameType, ReadCapacity,
                forward::{
                    Event, FrameFold, FrameFoldChange, OpaqueReason, PayloadVerdict, PointChange,
                    ResultCursor, SealFinding, Stream,
                },
            };
            let mut stream = Stream::with_inputs(
                ReadCapacity::default(),
                SignatureInputs::new(
                    signatures.trusted_keys().to_vec(),
                    signatures.held_keys().to_vec(),
                ),
                Some(&keys),
            );
            let report_kind = match d["name"].as_str().unwrap() {
                "p8-aead" | "p8-commitment" | "p8-wrap-tamper" => Some(FrameType::Sealed),
                "p8-canonical" => Some(FrameType::Index),
                "p8-clear-precedence" | "p8-wrap-precedence" => Some(FrameType::Keys),
                _ => None,
            };
            let mut report_opener = None;
            let mut report_frames = std::collections::BTreeMap::new();
            let mut report_notices = Vec::new();
            let mut live_keys = std::collections::BTreeMap::new();
            let mut temporary_keys = std::collections::BTreeMap::new();
            let mut folds = std::collections::BTreeMap::new();
            let mut frame_payloads = std::collections::BTreeMap::new();
            let mut private_arrivals = Vec::new();
            let mut pending_frames = Vec::new();
            for part in wire.chunks(37) {
                stream
                    .feed(part, |event| match event {
                        Event::Opener(opener) if report_kind.is_some() => {
                            report_opener = Some(opener);
                        }
                        Event::Sealing(notice) => {
                            if report_kind.is_some() {
                                report_notices.push(notice);
                            }
                            if let purrdf_gts::v2::forward::SealNotice::Key { segment, finding } =
                                notice
                            {
                                live_keys.insert(key_finding_slot(segment, finding), finding);
                            }
                        }
                        Event::Frame {
                            segment,
                            position,
                            payload,
                            ..
                        } => {
                            frame_payloads.insert((segment, position), payload);
                        }
                        Event::Fold(f) => {
                            folds.insert(
                                (f.segment, f.position),
                                (f.state, f.checks.payload, f.findings.sealing),
                            );
                            if report_kind.is_some() {
                                report_frames.insert((f.segment, f.position), f);
                            }
                        }
                        Event::Arrival(arrival, _) => {
                            private_arrivals.push((arrival.segment, arrival.position));
                        }
                        _ => {}
                    })
                    .unwrap();
            }
            let final_point = stream
                .result_delta(true, &mut ResultCursor::default(), |change| {
                    if let FrameFoldChange::Set(f) = change {
                        pending_frames.push((f.segment, f.position));
                        folds.insert(
                            (f.segment, f.position),
                            (f.state, f.checks.payload, f.findings.sealing),
                        );
                        if report_kind.is_some() {
                            report_frames.insert((f.segment, f.position), f.try_clone().unwrap());
                        }
                    }
                })
                .unwrap();
            for change in final_point.iter() {
                if let PointChange::Sealing { notice, present } = change {
                    assert!(present);
                    if report_kind.is_some() {
                        report_notices.push(notice);
                    }
                    if let purrdf_gts::v2::forward::SealNotice::Key { segment, finding } = notice {
                        temporary_keys.insert(key_finding_slot(segment, finding), finding);
                    }
                }
            }
            if let Some(kind) = report_kind {
                use purrdf_gts::v2::forward::{ForwardSegmentReport, SegmentProgressChange};

                let frames: Vec<_> = report_frames.into_values().collect();
                let [SegmentProgressChange::Set(progress)] =
                    final_point.segments().collect::<Vec<_>>()[..]
                else {
                    panic!("expected one readable segment: {label:?}");
                };
                let end = final_point
                    .iter()
                    .find_map(|change| match change {
                        PointChange::SegmentEnd(end) => end,
                        _ => None,
                    })
                    .unwrap();
                let mut segment =
                    ForwardSegmentReport::new(report_opener.unwrap(), end, Some(progress));
                segment.frames = &frames;
                segment.sealing = &report_notices;
                segment.uncommitted = final_point.iter().find_map(|change| match change {
                    PointChange::UncommittedTail { segment: 0, tail } => tail,
                    _ => None,
                });
                let mut encoded = Vec::new();
                segment.write(&mut encoded).unwrap();
                let actual = cbor::decode(&encoded, cbor::Limits::default()).unwrap();
                let frozen = &file[1].as_array().unwrap()[0];
                compare_report_frame_type(&actual, frozen, kind, label);
            }
            live_keys.extend(temporary_keys);
            assert_eq!(
                live_keys,
                g.key_findings
                    .iter()
                    .map(|&(segment, finding)| (key_finding_slot(segment, finding), finding))
                    .collect(),
                "{label:?}"
            );
            assert!(
                final_point
                    .iter()
                    .any(|p| p == PointChange::Visibility(expected)),
                "forward visibility {label:?}"
            );
            assert!(
                final_point
                    .iter()
                    .any(|p| p == PointChange::LeftOut(number(&file[6]))),
                "forward omissions {label:?}"
            );
            let whole_sealing: std::collections::BTreeMap<_, _> = g
                .frame_failures
                .iter()
                .filter_map(|finding| {
                    let sealing = match finding.failure {
                        ReadFailure::Seal(SealError::Aead) => SealFinding::Aead,
                        ReadFailure::Seal(SealError::Commitment) => SealFinding::Commitment,
                        ReadFailure::FailedOpenings => SealFinding::FailedOpenings,
                        _ => return None,
                    };
                    let frame = &g.frame_wire[g
                        .frame_wire
                        .binary_search_by_key(&finding.offset, |frame| frame.offset)
                        .ok()?];
                    Some(((frame.segment, frame.position as u64), sealing))
                })
                .collect();
            let mut actual = g.frame_wire.iter();
            let mut expected_scope = Vec::new();
            for (i, segment) in file[1].as_array().unwrap().iter().enumerate() {
                let segment = segment.as_array().unwrap();
                assert_eq!(
                    g.segment_authentication[i].authenticated_frames,
                    number(&segment[12]),
                    "{label:?}"
                );
                for frame in segment[16].as_array().unwrap() {
                    let fields = frame.as_array().unwrap();
                    let payload = fields[5].as_array().unwrap();
                    for finding in fields[10].as_array().unwrap() {
                        if number(&finding.as_array().unwrap()[0]) == 53 {
                            expected_scope.push(number(&fields[1]) as usize);
                        }
                    }
                    let position = (i as u64, number(&fields[0]));
                    let expected_fold = fields[8].as_array().unwrap();
                    let expected_fold = match number(&expected_fold[0]) {
                        1 => FrameFold::Folded,
                        2 => FrameFold::NotContent,
                        3 => FrameFold::Opaque(match number(&expected_fold[1]) {
                            1 => OpaqueReason::Damaged,
                            2 => OpaqueReason::Malformed,
                            7 => OpaqueReason::ExceedsCapacity,
                            9 => OpaqueReason::MissingKey,
                            code => panic!("unexpected frozen opaque reason {code}"),
                        }),
                        code => panic!("unexpected frozen fold {code}"),
                    };
                    let (fold, verdict, sealing) = folds.remove(&position).unwrap();
                    assert_eq!(fold, expected_fold, "{label:?} {position:?}");
                    assert_eq!(
                        sealing,
                        whole_sealing.get(&position).copied(),
                        "forward sealing finding {label:?} {position:?}"
                    );
                    assert_eq!(
                        verdict == PayloadVerdict::Verified,
                        number(&payload[0]) == 1,
                        "{label:?} {position:?}"
                    );
                    if fold == FrameFold::Opaque(OpaqueReason::MissingKey) {
                        assert!(!private_arrivals.contains(&position));
                    }
                    let actual = actual.next().unwrap();
                    if let Some(payload) = frame_payloads.remove(&position) {
                        assert_eq!(payload, actual.payload, "{label:?} {position:?}");
                    } else {
                        assert!(pending_frames.contains(&position), "{label:?} {position:?}");
                    }
                    assert_eq!(actual.offset as u64, number(&fields[1]));
                    assert_eq!(
                        actual.payload,
                        match number(&payload[0]) {
                            1 => PayloadOutcome::Verified,
                            2 => PayloadOutcome::Damaged,
                            _ => panic!("unexpected frozen payload refusal"),
                        },
                        "{label:?}"
                    );
                }
            }
            assert_eq!(g.seal_scope_violations, expected_scope, "{label:?}");
            if d["name"].as_str() == Some("p8-seal-scope") {
                assert!(
                    g.rebuilds.iter().any(|rebuild| {
                        expected_scope.contains(&rebuild.offset)
                            && rebuild.state == RebuildState::MissingUnit
                    }),
                    "clear seal-scope recipe rebuilt sealed-only bytes"
                );
            }
            if d["name"].as_str() == Some("p8-wrap-precedence") {
                assert_eq!(
                    g.key_findings
                        .iter()
                        .filter_map(|(_, finding)| match finding.reason {
                            KeyFindingReason::Recipient { index, .. } => Some(index),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                    [0, 1],
                    "recipient findings must retain their original entry indices"
                );
            }
            assert!(actual.next().is_none());
            assert!(folds.is_empty());
        }
    }
}

fn compare_report_frame_type(
    actual: &purrdf_lex::cbor::Value,
    frozen: &purrdf_lex::cbor::Value,
    kind: purrdf_gts::v2::FrameType,
    label: (&json::Value, &json::Value),
) {
    let frames = |segment: &purrdf_lex::cbor::Value| {
        segment.as_array().unwrap()[16]
            .as_array()
            .unwrap()
            .iter()
            .filter(|frame| {
                let tag = frame.as_array().unwrap()[3].as_array().unwrap();
                tag.get(1)
                    .and_then(purrdf_lex::cbor::Value::as_integer)
                    .and_then(|number| u64::try_from(number).ok())
                    == Some(kind as u64)
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let expected = frames(frozen);
    assert!(!expected.is_empty(), "{label:?}");
    assert_eq!(frames(actual), expected, "forward frame records {label:?}");
}

fn key_finding_slot(
    segment: u64,
    finding: purrdf_gts::v2::sealing::KeyFinding,
) -> (u64, u64, u64, u64) {
    use purrdf_gts::v2::sealing::KeyFindingReason;
    let (code, entry) = match finding.reason {
        KeyFindingReason::Recipient { index, .. } => (7, index),
        KeyFindingReason::UnwrapFailed { index } => (50, index),
        KeyFindingReason::SegmentKeyNotHeld { .. } => (49, 0),
        KeyFindingReason::KeyConflict => (51, 0),
        other => panic!("unexpected key decision {other:?}"),
    };
    (segment, finding.position, code, entry)
}

/// Compare P8's public diagnostics at their original segment, item and byte coordinates.
/// Sorting preserves duplicate findings for distinct bad entries at the same position.
fn compare_sealing_findings(
    g: &purrdf_gts::v2::RdfGraph<'_>,
    file: &purrdf_lex::cbor::Value,
    label: &str,
) {
    use purrdf_gts::v2::{
        MalformedReason, ReadFailure,
        sealing::{KeyFindingReason, SealError},
    };
    use purrdf_lex::cbor::Value;
    fn number(v: &Value) -> u64 {
        v.as_integer().unwrap().try_into().unwrap()
    }
    fn optional(v: &Value) -> Option<u64> {
        match v.as_array().unwrap().as_slice() {
            [tag] if number(tag) == 1 => None,
            [tag, value] if number(tag) == 2 => Some(number(value)),
            _ => panic!("invalid option"),
        }
    }
    fn malformed(reason: MalformedReason) -> u64 {
        match reason {
            MalformedReason::NotDeterministic => 3,
            MalformedReason::WrongType => 4,
            MalformedReason::WrongLength => 5,
            MalformedReason::OutOfRange => 6,
            MalformedReason::UnregisteredValue => 7,
            MalformedReason::UnorderedOrRepeated => 8,
            MalformedReason::InconsistentCounts => 9,
            MalformedReason::ForbiddenCombination => 10,
            MalformedReason::CodecConstraint => 11,
            MalformedReason::Padding => 93,
            MalformedReason::SealedOrdinal => 94,
            other => panic!("unrecognized fixture reason {other:?}"),
        }
    }
    fn segments(result: &Value) -> &[Value] {
        result.as_array().unwrap()[1].as_array().unwrap()
    }
    let report_findings = |result: &Value, inner_payload: bool| {
        let mut observations = Vec::new();
        for (i, segment) in segments(result).iter().enumerate() {
            for frame in segment.as_array().unwrap()[16].as_array().unwrap() {
                let frame = frame.as_array().unwrap();
                for finding in frame[10].as_array().unwrap() {
                    let finding = finding.as_array().unwrap();
                    let code = number(&finding[0]);
                    let reason = optional(&finding[1]);
                    if matches!(code, 7 | 49..=53)
                        || matches!((code, reason), (18, Some(95)) | (20, Some(96)))
                        || (inner_payload && code == 13)
                    {
                        let pos = optional(&finding[3]).unwrap();
                        assert_eq!(pos, number(&frame[0]));
                        observations.push((
                            i as u64,
                            pos,
                            code,
                            reason,
                            optional(&finding[4]),
                            optional(&finding[5]),
                            optional(&finding[6]),
                        ));
                    }
                }
            }
        }
        observations
    };
    let mut expected = report_findings(file, false);
    let mut encoded = Vec::new();
    g.write_file_read_result(&mut encoded).unwrap();
    let report = purrdf_lex::cbor::decode(&encoded, purrdf_lex::cbor::Limits::default()).unwrap();
    let inner_payload = label.contains("p8-inner-payload");
    assert_eq!(
        report_findings(&report, inner_payload),
        report_findings(file, inner_payload),
        "whole encoded findings {label}"
    );
    let observed_segments = segments(&report);
    for &(ordinal, offset) in &g.sealed_canonical_headers {
        let index = usize::try_from(ordinal).unwrap();
        let opener_findings = |item: &Value| {
            item.as_array().unwrap()[17]
                .as_array()
                .unwrap()
                .iter()
                .filter(|f| {
                    let fields = f.as_array().unwrap();
                    number(&fields[0]) == 7
                        && optional(&fields[1]) == Some(10)
                        && optional(&fields[3]) == Some(0)
                        && optional(&fields[4]) == Some(offset as u64)
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        let expected = opener_findings(&segments(file)[index]);
        assert_eq!(expected.len(), 1, "{label}");
        assert_eq!(
            opener_findings(&observed_segments[index]),
            expected,
            "{label}"
        );
        assert_eq!(
            number(&observed_segments[index].as_array().unwrap()[8]),
            3,
            "{label}"
        );
    }
    for (ordinal, finding) in &g.key_findings {
        if matches!(finding.reason, KeyFindingReason::Recipient { .. }) {
            let segment = observed_segments[usize::try_from(*ordinal).unwrap()]
                .as_array()
                .unwrap();
            assert_eq!(
                number(&segment[8]),
                3,
                "malformed recipient integrity {label}"
            );
        }
    }
    let mut actual = Vec::new();
    let mut at_offset = |offset: usize, code, reason, extent: bool| {
        let wire = &g.frame_wire[g
            .frame_wire
            .binary_search_by_key(&offset, |f| f.offset)
            .unwrap()];
        actual.push((
            wire.segment,
            wire.position as u64,
            code,
            reason,
            extent.then_some(wire.offset as u64),
            extent.then_some(wire.length as u64),
            (code == 20).then_some(1024),
        ));
    };
    for f in &g.frame_failures {
        match &f.failure {
            ReadFailure::Wire(wire)
            | ReadFailure::Content(purrdf_gts::v2::ContentError::Malformed(wire)) => {
                at_offset(f.offset, 7, Some(malformed(wire.reason)), true);
            }
            ReadFailure::Seal(SealError::Aead) => at_offset(f.offset, 52, Some(97), true),
            ReadFailure::Seal(SealError::Commitment) => at_offset(f.offset, 52, Some(98), true),
            ReadFailure::FailedOpenings => at_offset(f.offset, 20, Some(96), true),
            _ => {}
        }
    }
    for f in &g.sealed_member_findings {
        for _ in 0..f.count {
            at_offset(f.offset, 18, Some(95), false);
        }
    }
    for &offset in &g.seal_scope_violations {
        at_offset(offset, 53, None, false);
    }
    for (segment, f) in &g.key_findings {
        let (code, reason, count) = match f.reason {
            KeyFindingReason::Recipient { reason, .. } => (7, Some(malformed(reason)), None),
            KeyFindingReason::UnwrapFailed { .. } => (50, None, None),
            KeyFindingReason::KeyConflict => (51, None, None),
            KeyFindingReason::SegmentKeyNotHeld { count } => (49, None, Some(count)),
            other => panic!("unexpected key finding {other:?}"),
        };
        let frame = &g.frame_wire[g
            .frame_wire
            .binary_search_by_key(&(*segment, f.position), |f| (f.segment, f.position as u64))
            .unwrap()];
        actual.push((
            *segment,
            f.position,
            code,
            reason,
            (code == 7).then_some(frame.offset as u64),
            (code == 7).then_some(frame.length as u64),
            count,
        ));
    }
    expected.sort_unstable();
    actual.sort_unstable();
    assert_eq!(actual, expected, "{label}");
}

#[test]
fn keys_wait_for_the_next_seal_or_the_item_limit_before_arriving() {
    use purrdf_gts::v2::{
        Item, MalformedReason, ReadCapacity, SignatureInputs,
        forward::{
            Event, FrameFold, FrameFoldChange, OpaqueReason, PointChange, ResultCursor, Stream,
        },
        sealing::{SealingInputs, SegmentInput},
    };
    let wire = include_bytes!("fixtures/v2/P8/p8-seal-kat.bin").as_slice();
    let header_end = Item::first(wire).unwrap().unwrap().bytes().len();
    let table_end = header_end
        + Item::first(&wire[header_end..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    let seal_end = table_end
        + Item::first(&wire[table_end..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    let keys = SealingInputs::new(
        &[SegmentInput {
            id: [0x11; 32],
            key: &std::array::from_fn::<_, 32, _>(|i| i as u8),
        }],
        &[],
    )
    .unwrap();
    let malformed = FrameFold::Opaque(OpaqueReason::Malformed);
    let pending = |stream: &Stream<'_>, end| {
        let mut frames = Vec::new();
        let point = stream
            .result_delta(end, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(f) = change {
                    frames.push((f.position, f.state, f.findings.wire.map(|e| e.reason)));
                }
            })
            .unwrap();
        assert_eq!(
            frames,
            [(1, malformed, Some(MalformedReason::UnorderedOrRepeated))]
        );
        assert!(point.iter().any(|p| p == PointChange::LeftOut(1)));
    };
    for (inputs, seal) in [
        (None, FrameFold::Opaque(OpaqueReason::MissingKey)),
        (Some(&keys), FrameFold::Folded),
    ] {
        let mut stream =
            Stream::with_inputs(ReadCapacity::default(), SignatureInputs::default(), inputs);
        let mut seen = Vec::new();
        fn record(seen: &mut Vec<(u64, Option<FrameFold>)>, event: Event<'_>) {
            match event {
                Event::Identifier(a, _) => seen.push((a.position, None)),
                Event::Fold(f) => seen.push((f.position, Some(f.state))),
                _ => {}
            }
        }
        stream
            .feed(&wire[..table_end], |e| record(&mut seen, e))
            .unwrap();
        assert_eq!(seen, []);
        pending(&stream, false);
        pending(&stream, true);
        stream
            .feed(&wire[table_end..=table_end], |e| record(&mut seen, e))
            .unwrap();
        pending(&stream, false);
        assert_eq!(seen, []);
        let mut cursor = ResultCursor::default();
        stream.result_delta(false, &mut cursor, |_| {}).unwrap();
        stream
            .feed(&wire[table_end + 1..seal_end], |e| record(&mut seen, e))
            .unwrap();
        assert_eq!(
            seen,
            [
                (1, None),
                (1, Some(FrameFold::Folded)),
                (2, None),
                (2, Some(seal))
            ]
        );
        let mut withdrawn = Vec::new();
        stream
            .result_delta(false, &mut cursor, |c| {
                if let FrameFoldChange::Remove { segment, position } = c {
                    withdrawn.push((segment, position));
                }
            })
            .unwrap();
        assert_eq!(withdrawn, [(0, 1)]);
    }

    let mut capped = Stream::new(ReadCapacity {
        items: 2,
        ..ReadCapacity::default()
    });
    let mut seen = Vec::new();
    capped
        .feed(&wire[..table_end], |e| match e {
            Event::Identifier(a, _) => seen.push((a.position, None)),
            Event::Fold(f) => seen.push((f.position, Some(f.state))),
            _ => {}
        })
        .unwrap();
    assert_eq!(seen, [(1, None), (1, Some(malformed))]);
    let point = capped
        .result_delta(false, &mut ResultCursor::default(), |_| {
            panic!("the key is settled")
        })
        .unwrap();
    assert!(point.iter().any(|p| p == PointChange::LeftOut(1)));
    let mut lost = Stream::new(ReadCapacity::default());
    lost.feed(&wire[..table_end], |e| {
        assert!(!matches!(e, Event::Identifier(..) | Event::Fold(_)));
    })
    .unwrap();
    lost.read_failed(1);
    pending(&lost, false);
    let mut unreadable = Stream::new(ReadCapacity::default());
    let no_arrival =
        |event: Event<'_>| assert!(!matches!(event, Event::Identifier(..) | Event::Fold(_)));
    unreadable.feed(&wire[..table_end], no_arrival).unwrap();
    unreadable.feed(&[0xff], no_arrival).unwrap();
    pending(&unreadable, false);
    pending(&unreadable, true);
}

#[test]
fn private_packs_write_the_frozen_member_index_and_preserve_published_run_boundaries() {
    use purrdf_gts::v2::{
        Audience, PrivatePack, ReadFailure, RecipientWriter, SealedWriteError, ValueName,
        sealing::{InnerFrame, InnerKind, SegmentKey},
    };
    let key = SegmentKey::from_bytes(std::array::from_fn(|i| i as u8));
    let id = [0x11; 32];
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id,
            key: &key,
            recipients: &[],
            context: b"file-1",
        })
        .unwrap();
    let mut bytes = vec![0x82, 0x81, 0x83, 1, 0x81, 0x58, 32];
    bytes.extend_from_slice(&ValueName::of(b"abc").digest);
    bytes.extend_from_slice(&[3, 0x43, b'a', b'b', b'c']);
    let original = bytes.clone();
    *bytes.last_mut().unwrap() ^= 1;
    assert!(matches!(
        PrivatePack::from_payload(&bytes),
        Err(ReadFailure::BlobDigest)
    ));
    let pack = PrivatePack::from_payload(&original).unwrap();
    let raw = InnerFrame {
        kind: InnerKind::Pack,
        content: &[0x82, 1, 3],
        payload: &original,
    };
    for kind in [InnerKind::Pack, InnerKind::Members] {
        assert!(matches!(
            writer.add_sealed(&id, InnerFrame { kind, ..raw }, || panic!(
                "raw index or pack spent a use"
            )),
            Err(SealedWriteError::PackLayout)
        ));
    }
    let mut use_count = 0;
    writer
        .add_private_packs(&id, std::slice::from_ref(&pack), || {
            let used = use_count;
            use_count += 1;
            Ok(used)
        })
        .unwrap();
    assert_eq!(use_count, 2);
    assert!(matches!(
        writer.add_private_packs(&id, &[pack], || panic!(
            "already indexed run spent another use"
        )),
        Err(SealedWriteError::PackLayout)
    ));
    writer
        .add_signed_commit_with_mode(&[], purrdf_gts::v2::CompositeSigning::Deterministic)
        .unwrap();
    assert_eq!(
        writer.into_inner(),
        include_bytes!("fixtures/v2/P8/p8-seal-kat.bin")
    );

    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id,
            key: &key,
            recipients: &[],
            context: b"file-2",
        })
        .unwrap();
    let valid = PrivatePack::from_payload(&original).unwrap();
    writer
        .add_private_packs(
            &id,
            &[PrivatePack::from_payload(&original).unwrap(), valid],
            || {
                let used = use_count;
                use_count += 1;
                Ok(used)
            },
        )
        .unwrap();
    assert_eq!(use_count, 5);
    let wire = writer.into_inner();
    let direct = purrdf_gts::v2::sealing::SealingInputs::new(
        &[purrdf_gts::v2::sealing::SegmentInput {
            id,
            key: &std::array::from_fn(|i| i as u8),
        }],
        &[],
    )
    .unwrap();
    let purrdf_gts::v2::ReadGraph::Second(g) = purrdf_gts::v2::read_with_inputs(
        &wire,
        purrdf_gts::v2::ReadLimits::default(),
        &purrdf_gts::v2::SignatureInputs::default(),
        Some(&direct),
    )
    .unwrap() else {
        panic!("v2")
    };
    assert_eq!(g.frame_wire.len(), 4);
    assert!(g.frame_failures.is_empty());
    assert_eq!(g.sealed_member_findings, []);
}

#[test]
fn raw_sealed_rows_are_validated_before_a_key_use_is_reserved() {
    use purrdf_gts::v2::{
        Audience, ContentError, MalformedReason, RecipientWriter, SealedWriteError,
        sealing::{InnerFrame, InnerKind, SegmentKey},
    };
    let key = SegmentKey::from_bytes([19; 32]);
    let id = [23; 32];
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id,
            key: &key,
            recipients: &[],
            context: b"raw-row-admission",
        })
        .unwrap();
    let payload = [0x81, 0x81, 0];
    let invalid = InnerFrame {
        kind: InnerKind::EmptyGraphs,
        content: &[0x81, 2],
        payload: &payload,
    };
    let mut uses = 0;
    assert!(matches!(
        writer.add_sealed(&id, invalid, || {
            uses += 1;
            Ok(0)
        }),
        Err(SealedWriteError::Content(ContentError::Malformed(cause)))
            if cause.reason == MalformedReason::InconsistentCounts
    ));
    assert_eq!(uses, 0);
    writer
        .add_sealed(
            &id,
            InnerFrame {
                content: &[0x81, 1],
                ..invalid
            },
            || {
                uses += 1;
                Ok(0)
            },
        )
        .unwrap();
    assert_eq!(uses, 1);
}

#[test]
fn a_failed_first_reservation_preserves_the_unpublished_recipient_table_for_retry() {
    use purrdf_gts::v2::{
        Audience, FrameType, Item, RecipientWriter, SealedWriteError, WrapRecipient,
        sealing::{InnerFrame, InnerKind, SealError, SegmentKey},
    };
    use std::io;
    let key = SegmentKey::from_bytes([9; 32]);
    let holder = RecipientSecretKey::from_seed(&[3; 32]);
    let recipients = [WrapRecipient {
        public: holder.public_key(),
        randomness: &[8; 64],
    }];
    let id = [4; 32];
    let inner = InnerFrame {
        kind: InnerKind::EmptyGraphs,
        content: &[0x81, 1],
        payload: &[0x81, 0x81, 0],
    };
    let write = |refuse| {
        let mut writer = RecipientWriter::new(Vec::new()).unwrap();
        writer
            .add_audience(Audience {
                id,
                context: b"file",
                key: &key,
                recipients: &recipients,
            })
            .unwrap();
        writer
            .add_public_rdf(&named_graph("https://example.org/rows"))
            .unwrap();
        if refuse {
            assert!(
                matches!(writer.add_sealed(&id,inner,||Err(io::ErrorKind::PermissionDenied.into())),
                Err(SealedWriteError::Seal(SealError::Reservation(cause))) if cause.kind()==io::ErrorKind::PermissionDenied)
            );
        }
        writer.add_sealed(&id, inner, || Ok(0)).unwrap();
        writer.add_sealed(&id, inner, || Ok(1)).unwrap();
        writer.into_inner()
    };
    let bytes = write(true);
    assert_eq!(bytes, write(false));
    let mut wire = bytes.as_slice();
    let mut frames = Vec::new();
    while let Some(item) = Item::first(wire).unwrap() {
        if let Some(frame) = item.frame().unwrap() {
            let kind = frame.field(purrdf_gts::v2::FrameField::FrameType);
            frames.push(
                purrdf_lex::cbor::head::read_argument(
                    &mut &kind[..],
                    purrdf_lex::cbor::head::UNSIGNED,
                )
                .unwrap(),
            );
        }
        wire = &wire[item.bytes().len()..];
    }
    assert_eq!(
        frames,
        [
            FrameType::Terms as u64,
            FrameType::EmptyGraphs as u64,
            FrameType::Keys as u64,
            FrameType::Sealed as u64,
            FrameType::Sealed as u64
        ]
    );
    let mut capacity = [0; 64];
    let mut writer = RecipientWriter::new(&mut capacity[..]).unwrap();
    writer
        .add_audience(Audience {
            id,
            context: b"file",
            key: &key,
            recipients: &recipients,
        })
        .unwrap();
    let mut uses = 0;
    let err = writer
        .add_sealed(&id, inner, || {
            uses += 1;
            Ok(0)
        })
        .unwrap_err();
    assert!(
        matches!(err,SealedWriteError::Segment(purrdf_gts::v2::SegmentWriteError::Io(cause)) if cause.kind()==io::ErrorKind::WriteZero)
    );
    assert_eq!(uses, 1);
    assert!(matches!(
        writer.add_sealed(&id, inner, || panic!(
            "a torn writer cannot reserve another use"
        )),
        Err(SealedWriteError::Segment(
            purrdf_gts::v2::SegmentWriteError::IncompleteFrame
        ))
    ));
}

#[test]
fn sealing_input_reports_the_first_invalid_entry_before_a_read() {
    use purrdf_gts::v2::sealing::{
        InputError, InputRefusal, RecipientInput, SealingInputs, SegmentInput,
    };
    let seed = [3; 32];
    let id = RecipientSecretKey::from_seed(&seed)
        .public_key()
        .identifier();
    let valid = || RecipientInput {
        suite: 1,
        id,
        seed: &seed,
    };
    let mismatch = || RecipientInput {
        suite: 1,
        id,
        seed: &[4; 32],
    };
    let duplicate = || SegmentInput {
        id: [7; 32],
        key: &[8; 32],
    };
    let check = |direct: &[SegmentInput<'_>], wrapped: &[RecipientInput<'_>], expected, index| {
        assert!(
            matches!(SealingInputs::new(direct,wrapped), Err(InputError::Refused{reason,index:at}) if reason==expected && at==index)
        );
    };
    SealingInputs::new(&[duplicate()], &[valid()]).unwrap();
    check(
        &[duplicate(), duplicate()],
        &[mismatch()],
        InputRefusal::DuplicateSegmentKey,
        1,
    );
    check(
        &[],
        &[valid(), mismatch()],
        InputRefusal::DuplicateRecipientKey,
        1,
    );
    check(
        &[],
        &[mismatch(), valid()],
        InputRefusal::RecipientKeyMismatch,
        0,
    );
    check(
        &[],
        &[RecipientInput {
            suite: 2,
            ..valid()
        }],
        InputRefusal::RecipientKeyMismatch,
        0,
    );
}

#[test]
fn raw_terms_cannot_desynchronize_public_and_private_dictionary_writes() {
    use purrdf_gts::v2::{
        Audience, FrameField, Item, Line, RdfFold, ReadGraph, ReadLimits, RecipientWriter,
        SealedWriteError, SignatureInputs, Term, rdf_segment_bytes, read_with_inputs,
        sealing::{InnerFrame, InnerKind, SealingInputs, SegmentInput, SegmentKey},
    };
    use purrdf_lex::cbor::head;
    let id = [7; 32];
    let raw = [42; 32];
    let key = SegmentKey::from_bytes(raw);
    let graph = |name: &'static str| {
        let mut fold = RdfFold::default();
        let term = fold.intern_term(Term::Iri(name.into())).unwrap();
        fold.add_line(Line::EmptyGraph(term)).unwrap();
        fold
    };
    let dictionary = rdf_segment_bytes(&graph("https://example.org/a")).unwrap();
    let header = Item::first(&dictionary).unwrap().unwrap();
    let terms = Item::first(&dictionary[header.bytes().len()..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let inner = InnerFrame {
        kind: InnerKind::Terms,
        content: terms.field(FrameField::Content),
        payload: head::read_bytes(&mut terms.field(FrameField::Payload)).unwrap(),
    };
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id,
            key: &key,
            context: b"dictionary",
            recipients: &[],
        })
        .unwrap();
    assert!(matches!(
        writer.add_sealed(&id, inner, || panic!("a raw dictionary spent a use")),
        Err(SealedWriteError::RawTerms)
    ));
    writer
        .add_public_rdf(&graph("https://example.org/b"))
        .unwrap();
    let mut use_number = 1;
    writer
        .add_private_rdf(&id, &graph("https://example.org/c"), || {
            let n = use_number;
            use_number += 1;
            Ok(n)
        })
        .unwrap();
    let commit = writer
        .add_signed_commit_with_mode(&[], purrdf_gts::v2::CompositeSigning::Deterministic)
        .unwrap();
    let bytes = writer.into_inner();
    let keys = SealingInputs::new(&[SegmentInput { id, key: &raw }], &[]).unwrap();
    let ReadGraph::Second(full) = read_with_inputs(
        &bytes,
        ReadLimits::default(),
        &SignatureInputs::default(),
        Some(&keys),
    )
    .unwrap() else {
        panic!("v2")
    };
    assert_eq!(full.left_out, 0);
    assert_eq!(full.rdf.lines().count(), 2);
    assert!(full.read_state(&commit).unwrap().is_some());
}
