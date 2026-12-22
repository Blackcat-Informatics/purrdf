// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Cross-engine derivation and release decisions on native signed frame ranges.

use super::NativeReconstruction;
use crate::cose::SigningKeyRef;
use crate::v2::snapshot::{
    AuthorityFrame, AuthorityRejection, CheckpointGrant, Derivation, DerivationGrant,
    DerivationScope, Freshness, ManifestIntegrity, ProjectionVariant, PublicCheckpoint,
    SelectedSnapshot, SnapshotError, SnapshotLocation, SnapshotWriter, authority_statement_issuer,
    check_derivation, check_freshness,
};
use crate::v2::{FrameField, Header, HeldKey, Item, SignatureInputs};
use purrdf_hash::hex;
use purrdf_lex::{cbor, json};

fn material() -> json::Value {
    json::read(include_str!(
        "../../../tests/fixtures/v2/snapshot-authority/materials.json"
    ))
    .unwrap()
}
fn cases() -> json::Value {
    json::read(include_str!(
        "../../../tests/fixtures/v2/snapshot-authority/cases.json"
    ))
    .unwrap()
}
fn digest(value: &json::Value) -> [u8; 32] {
    hex::decode_32(value.as_str().unwrap()).unwrap()
}
pub(in crate::v2) fn envelope(v: &json::Value, label: &str) -> Vec<u8> {
    hex::decode(v["envelopes"][label]["signed_segment"].as_str().unwrap()).unwrap()
}
pub(in crate::v2) fn frame(bytes: &[u8]) -> AuthorityFrame<'_> {
    let item = Item::first(bytes).unwrap().unwrap();
    let opener = Header::decode(item).unwrap();
    let id = opener.identifier().unwrap();
    AuthorityFrame {
        registry: opener.registry_version(),
        opener: id,
        predecessor: id,
        bytes: Item::first(&bytes[item.bytes().len()..])
            .unwrap()
            .unwrap()
            .bytes(),
    }
}
fn statement(bytes: &[u8]) -> &[u8] {
    let item = Item::first(frame(bytes).bytes)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    cbor::head::read_bytes(&mut item.field(FrameField::Payload))
        .unwrap()
        .strip_prefix(&[0x82, 3])
        .unwrap()
}

fn check_issued_frame(
    v: &json::Value,
    label: &str,
    issue: impl Fn(
        &mut SnapshotWriter<Vec<u8>>,
        SigningKeyRef<'_>,
    ) -> Result<SnapshotLocation, SnapshotError>,
) {
    let role = v["envelopes"][label]["key"].as_str().unwrap();
    let seed =
        purrdf_hash::sha2::Sha512::digest(format!("gts2 snapshot authority {role}").as_bytes());
    let key = crate::cose::composite::SigningKey::from_bytes(&seed).unwrap();
    assert_eq!(
        key.verifying_key().to_bytes().as_slice(),
        hex::decode(v["public_keys"][role].as_str().unwrap()).unwrap()
    );
    let reference = envelope(v, label);
    let start = v["envelopes"][label]["authority_offset"].as_u64().unwrap();
    let encoded = v["envelopes"][label]["authority_length"].as_u64().unwrap();
    let decoded = (statement(&reference).len() + 2) as u64;
    let mut short = SnapshotWriter::new(Vec::new(), 0, decoded - 1).unwrap();
    assert!(matches!(
        issue(&mut short, SigningKeyRef::Composite(&key)),
        Err(SnapshotError::Capacity)
    ));
    assert_eq!(short.position(), start);
    // A preparation refusal preserves the chain and the next available offset.
    assert_eq!(short.append_block(&[0x80]).unwrap().start, start);
    let mut exact = SnapshotWriter::new(Vec::new(), 0, decoded).unwrap();
    let location = issue(&mut exact, SigningKeyRef::Composite(&key)).unwrap();
    assert_eq!(
        (location.start, location.encoded, location.decoded),
        (start, encoded, decoded)
    );
    assert_eq!(exact.into_inner(), reference);
    let mut embedded = SnapshotWriter::new(Vec::new(), 19, decoded).unwrap();
    embedded.append_block(&[0x80]).unwrap();
    let prefix = embedded.position();
    let relocated = issue(&mut embedded, SigningKeyRef::Composite(&key)).unwrap();
    assert_eq!(relocated.start, prefix + start);
    assert_eq!(&embedded.into_inner()[(prefix - 19) as usize..], reference);
}
pub(in crate::v2) fn with_keys<T>(
    v: &json::Value,
    test: impl FnOnce(&SignatureInputs<'_>) -> T,
) -> T {
    let roles = ["certifier", "publisher", "release"];
    let bytes = roles.map(|role| hex::decode(v["public_keys"][role].as_str().unwrap()).unwrap());
    let held = roles
        .iter()
        .zip(&bytes)
        .map(|(&role, key)| HeldKey {
            algorithm: 2,
            key_id: digest(&v["key_ids"][role]),
            public_key: key,
        })
        .collect();
    let trusted = roles
        .iter()
        .map(|&role| digest(&v["key_ids"][role]))
        .collect();
    test(&SignatureInputs::new(trusted, held))
}

pub(in crate::v2) fn checked_manifest(bytes: &[u8], limit: u64) -> Vec<u8> {
    let frame = super::transport::exact_frame(bytes).unwrap();
    super::transport::checked_native(
        &frame,
        super::SnapshotRole::Block,
        bytes.len() as u64,
        limit,
    )
    .unwrap()
    .into_owned()
}

pub(in crate::v2) fn with_selection<T>(
    v: &json::Value,
    snapshot: &json::Value,
    raw: Option<&[u8]>,
    test: impl FnOnce(SelectedSnapshot<'_>, &[DerivationGrant<'_>]) -> T,
) -> T {
    // A withheld manifest still has an independent requested selection.
    let requested;
    let payload = if let Some(raw) = raw {
        raw
    } else {
        assert_eq!(snapshot["pin"], v["snapshots"]["base"]["pin"]);
        requested =
            hex::decode(v["snapshots"]["base"]["manifest_payload"].as_str().unwrap()).unwrap();
        &requested
    };
    let parsed = cbor::decode(payload, cbor::Limits::default()).unwrap();
    let m = parsed.as_array().unwrap()[1].as_array().unwrap();
    let families: Vec<_> = m[6]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| u8::try_from(f.as_array().unwrap()[0].as_integer().unwrap()).unwrap())
        .collect();
    let scope = DerivationScope {
        history: digest(&v["history"]),
        projection: ProjectionVariant::Visible,
        layout_revision: 1,
        families: &families,
    };
    let selected = SelectedSnapshot {
        scope,
        state: digest(&v["source_state"]),
        manifest: digest(&snapshot["pin"]),
        dataset: m[2].as_bytes().unwrap().try_into().unwrap(),
        quad_count: u64::try_from(m[4].as_integer().unwrap()).unwrap(),
    };
    let [role] = v["derivation_grants"].as_array().unwrap().as_slice() else {
        panic!("one derivation signer")
    };
    let signer = digest(&v["key_ids"][role.as_str().unwrap()]);
    let family_grants: Vec<Vec<_>> = v["family_grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|capabilities| {
            assert_eq!(capabilities[0].as_u64(), Some(scope.layout_revision));
            assert_eq!(
                capabilities[2].as_array().unwrap().as_slice(),
                &[] as &[json::Value]
            );
            capabilities.as_array().unwrap()[1]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| u8::try_from(id.as_u64().unwrap()).unwrap())
                .collect()
        })
        .collect();
    let grants: Vec<_> = family_grants
        .iter()
        .map(|families| DerivationGrant {
            signer,
            scope: DerivationScope { families, ..scope },
        })
        .collect();
    test(selected, &grants)
}

#[test]
fn independently_signed_derivations_distinguish_grants_and_block_identity() {
    let v = material();
    let contract = cases();
    with_keys(&v, |keys| {
        for case in contract["cases"]["derivations"].as_array().unwrap() {
            let row = case.as_array().unwrap();
            // Delegation never reads the named source. Test the precedence
            // of completed reconstruction separately from these operations.
            if row[3].as_bool().unwrap() {
                continue;
            }
            let name = row[0].as_str().unwrap();
            let label = row[1].as_str().unwrap();
            let snapshot = &v["snapshots"][label];
            let raw = snapshot["manifest_payload"]
                .as_str()
                .map(|x| hex::decode(x).unwrap());
            with_selection(&v, snapshot, raw.as_deref(), |selected, grants| {
                let signer = grants[0].signer;
                let proof = row[2].as_str().map(|label| envelope(&v, label));
                let evidence = check_derivation(
                    selected,
                    raw.as_deref(),
                    8192,
                    proof.as_deref().map(frame),
                    keys,
                    grants,
                    None,
                )
                .unwrap();
                let accepted = evidence.accepted();
                match row[5].as_str().unwrap() {
                    "attested" => {
                        let token = accepted.unwrap();
                        assert_eq!(token.selection(), &selected);
                        assert_eq!(token.signer(), Some(&signer));
                    }
                    _ => assert!(accepted.is_none()),
                }
                let integrity = match evidence.integrity {
                    ManifestIntegrity::Verified => "verified",
                    ManifestIntegrity::Mismatch => "mismatch",
                    ManifestIntegrity::Missing
                    | ManifestIntegrity::Capacity
                    | ManifestIntegrity::InvalidSize => "unavailable",
                };
                let derivation = match evidence.derivation {
                    Derivation::Attested(_) => "attested",
                    Derivation::Rebuilt(_) | Derivation::Contradicted => {
                        panic!("no reconstruction supplied")
                    }
                    Derivation::Unestablished | Derivation::Rejected(_) => "unestablished",
                };
                assert_eq!(
                    (integrity, derivation),
                    (row[4].as_str().unwrap(), row[5].as_str().unwrap()),
                    "{name}"
                );
            });
        }
    });
}

#[test]
fn a_completed_local_decision_takes_precedence_over_the_same_valid_attestation() {
    let v = material();
    let item = &v["snapshots"]["base"];
    let raw = hex::decode(item["manifest_payload"].as_str().unwrap()).unwrap();
    let proof = envelope(&v, "base");
    with_keys(&v, |keys| {
        with_selection(&v, item, Some(&raw), |selected, grants| {
            let check = |agrees| {
                check_derivation(
                    selected,
                    Some(&raw),
                    4096,
                    Some(frame(&proof)),
                    keys,
                    grants,
                    Some(&NativeReconstruction {
                        selection: selected,
                        agrees,
                    }),
                )
                .unwrap()
            };
            let conflict = check(false);
            assert!(matches!(conflict.derivation, Derivation::Contradicted));
            assert!(conflict.accepted().is_none());
            let local = check(true);
            assert_eq!(local.accepted().unwrap().signer(), None);
            let Derivation::Rebuilt(layout) = local.derivation else {
                panic!("local decision")
            };
            let signer = grants[0].signer;
            let mut issued = Vec::new();
            layout.write_statement(&signer, &mut issued).unwrap();
            assert_eq!(issued, statement(&proof));
            assert_eq!(authority_statement_issuer(&issued).unwrap(), signer);
            check_issued_frame(&v, "base", |writer, key| {
                writer.append_derivation_with_mode(
                    &layout,
                    key,
                    crate::v2::CompositeSigning::Deterministic,
                )
            });
        });
    });
}

#[test]
fn release_selection_is_scoped_external_and_independent_of_proof_order() {
    let v = material();
    let contract = cases();
    let history = digest(&v["history"]);
    let grant = CheckpointGrant {
        signer: digest(&v["key_ids"]["release"]),
        history,
    };
    let mut issued = Vec::new();
    let selected = PublicCheckpoint {
        history,
        release: 7,
        state: digest(&v["source_state"]),
    };
    selected
        .write_statement(&grant.signer, &mut issued)
        .unwrap();
    assert_eq!(issued, statement(&envelope(&v, "r7")));
    assert_eq!(authority_statement_issuer(&issued).unwrap(), grant.signer);
    check_issued_frame(&v, "r7", |writer, key| {
        writer.append_checkpoint_with_mode(
            &selected,
            key,
            crate::v2::CompositeSigning::Deterministic,
        )
    });
    issued.push(0);
    assert!(authority_statement_issuer(&issued).is_err());
    with_keys(&v, |keys| {
        for case in contract["cases"]["checkpoints"].as_array().unwrap() {
            let row = case.as_array().unwrap();
            let state = if row[1].as_str() == Some("later") {
                digest(&v["later_state"])
            } else {
                digest(&v["source_state"])
            };
            let bytes: Vec<_> = row[3]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| envelope(&v, n.as_str().unwrap()))
                .collect();
            let mut ranges: Vec<_> = bytes.iter().map(|b| frame(b)).collect();
            let check = |ranges: &[AuthorityFrame<'_>]| {
                check_freshness(&history, &state, row[2].as_u64(), ranges, 8, keys, &[grant])
                    .unwrap()
            };
            let got = check(&ranges);
            ranges.reverse();
            assert_eq!(check(&ranges), got);
            let reason = match got {
                Freshness::Current => "selected_state",
                Freshness::Historical => "earlier_release",
                Freshness::DifferentState => "different_selected_state",
                Freshness::NoReleaseSelector => "no_release_selector",
                Freshness::NoAuthorizedCheckpoint => "no_authorized_checkpoint",
                Freshness::ConflictingCheckpoints => "conflicting_checkpoints",
                Freshness::SupersededSelector => "superseded_selector",
                Freshness::CheckpointCapacity => "checkpoint_capacity",
            };
            assert_eq!(row[5].as_str().unwrap(), reason, "{case:?}");
        }
    });
}

#[test]
fn composite_checkpoints_fit_the_portable_frame_and_a_partial_sink_stops_the_chain() {
    let key = crate::cose::composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let algorithm = crate::v2::signature::COMPOSITE;
    let key_id = crate::v2::signature::key_identifier(algorithm, &public);
    let keys = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            algorithm,
            key_id,
            public_key: &public,
        }],
    );
    let checkpoint = PublicCheckpoint {
        history: [1; 32],
        release: u64::MAX,
        state: [2; 32],
    };
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 8192).unwrap();
    let location = writer
        .append_checkpoint_with_mode(
            &checkpoint,
            SigningKeyRef::Composite(&key),
            crate::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
    let bytes = writer.into_inner();
    assert!(location.encoded <= super::authority::MAX_AUTHORITY_FRAME as u64);
    let authority = AuthorityFrame {
        bytes: &bytes[location.start as usize..(location.start + location.encoded) as usize],
        ..frame(&bytes)
    };
    assert_eq!(authority.verify(&keys).unwrap().unwrap().signer(), &key_id);
    // A sink that fits the signed frame but tears the commit cannot be reused.
    let mut short = vec![0; bytes.len() - 1];
    let mut writer = SnapshotWriter::new(short.as_mut_slice(), 0, 8192).unwrap();
    assert!(matches!(
        writer.append_checkpoint_with_mode(
            &checkpoint,
            SigningKeyRef::Composite(&key),
            crate::v2::CompositeSigning::Deterministic
        ),
        Err(SnapshotError::Io(_))
    ));
    assert!(matches!(
        writer.append_block(&[0x80]),
        Err(SnapshotError::Write(
            crate::v2::SegmentWriteError::IncompleteFrame
        ))
    ));
}

#[test]
fn range_and_grant_boundaries_are_checked_before_authority_is_used() {
    let v = material();
    let bytes = envelope(&v, "base");
    let original = frame(&bytes);
    with_keys(&v, |keys| {
        assert!(original.verify(keys).unwrap().is_ok());
        assert!(matches!(
            AuthorityFrame {
                registry: crate::v2::snapshot::transport::REGISTRY
                    .checked_add(1)
                    .unwrap(),
                ..original
            }
            .verify(keys)
            .unwrap(),
            Err(AuthorityRejection::Envelope)
        ));
        assert!(matches!(
            AuthorityFrame {
                predecessor: [0; 32],
                ..original
            }
            .verify(keys)
            .unwrap(),
            Err(AuthorityRejection::Link)
        ));
        assert!(matches!(
            AuthorityFrame {
                opener: [0; 32],
                ..original
            }
            .verify(keys)
            .unwrap(),
            Err(AuthorityRejection::Signature(_))
        ));
        assert!(matches!(
            AuthorityFrame {
                bytes: &[0; 8193],
                ..original
            }
            .verify(keys)
            .unwrap(),
            Err(AuthorityRejection::FrameSize(8193))
        ));
        assert!(matches!(
            original
                .verify(&SignatureInputs::new(vec![], keys.held_keys().to_vec()))
                .unwrap(),
            Err(AuthorityRejection::UntrustedKey(_))
        ));
        assert_eq!(
            check_freshness(&[0; 32], &[0; 32], Some(1), &[original], 0, keys, &[]).unwrap(),
            Freshness::CheckpointCapacity
        );
    });
}

#[test]
fn inline_families_and_manifest_admission_use_the_selected_publication() {
    let raw = include_bytes!("../../../tests/fixtures/v2/snapshot-authority/tiny-inline.bin");
    let frame = Item::first(frame(raw).bytes)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let payload = cbor::head::read_bytes(&mut frame.field(FrameField::Payload)).unwrap();
    let pin =
        hex::decode_32("78df3bbcda6eb326c2b08eaade0408a876a479ad717c71ab06f3744cb7d90ae1").unwrap();
    let selected = SelectedSnapshot {
        scope: DerivationScope {
            history: [19; 32],
            projection: ProjectionVariant::Visible,
            layout_revision: 1,
            families: &[0, 1, 2, 3, 4, 5],
        },
        state: hex::decode_32("5bb6782fbb1214d82f7b7b4dd934e226dda3c10393d5885382bc66f0227723c8")
            .unwrap(),
        quad_count: 1,
        dataset: hex::decode_32("8edb5485857cf90c17a35c3a6f46055688b99face5ec7e7bc76c0c5ded9f81a4")
            .unwrap(),
        manifest: pin,
    };
    let keys = SignatureInputs::new(vec![], vec![]);
    let check = |scope, cap| {
        check_derivation(
            SelectedSnapshot { scope, ..selected },
            Some(payload),
            cap,
            None,
            &keys,
            &[],
            Some(&NativeReconstruction {
                selection: SelectedSnapshot { scope, ..selected },
                agrees: true,
            }),
        )
        .unwrap()
    };
    assert!(matches!(
        check(selected.scope, payload.len()).derivation,
        Derivation::Rebuilt(_)
    ));
    assert_eq!(
        check(selected.scope, payload.len() - 1).integrity,
        ManifestIntegrity::Capacity
    );
    assert!(matches!(
        check(
            DerivationScope {
                layout_revision: 2,
                ..selected.scope
            },
            payload.len()
        )
        .derivation,
        Derivation::Rejected(AuthorityRejection::Binding)
    ));
    // Enlarge the final dictionary IRI while preserving its rank and CBOR encoding.
    let iri = "https://example.org/z";
    let mut old = Vec::new();
    cbor::head::write_text(&mut old, iri).unwrap();
    let at = payload.windows(old.len()).position(|s| s == old).unwrap();
    let mut full = payload[..at].to_vec();
    let long = iri.to_owned() + &"z".repeat(4096 - payload.len() - 2);
    cbor::head::write_text(&mut full, &long).unwrap();
    full.extend_from_slice(&payload[at + old.len()..]);
    assert_eq!(full.len(), 4096);
    let selected = SelectedSnapshot {
        manifest: crate::v2::payload::payload_digest(&full),
        ..selected
    };
    let at_format_limit =
        check_derivation(selected, Some(&full), 4096, None, &keys, &[], None).unwrap();
    assert_eq!(at_format_limit.integrity, ManifestIntegrity::Verified);
    assert!(matches!(
        at_format_limit.derivation,
        Derivation::Unestablished
    ));
    full.push(0);
    let oversize = check_derivation(selected, Some(&full), 8192, None, &keys, &[], None).unwrap();
    assert_eq!(oversize.integrity, ManifestIntegrity::InvalidSize);
    assert!(matches!(
        oversize.derivation,
        Derivation::Rejected(AuthorityRejection::ManifestSize(4097))
    ));
}
