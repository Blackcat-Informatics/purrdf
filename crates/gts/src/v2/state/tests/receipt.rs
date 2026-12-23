// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Equal observations do not identify the request that published them.

use super::super::{
    Current, Finding, Freshness, Issuer, ReceiptCheck, ReceiptGrant, ReceiptStorage,
};
use super::{
    Change, Error, Failure, File, Head, Mode, Protection, ReadLimits, Release, Request,
    SegmentWriter, edit, fixture, meter,
};
use crate::{
    cose::{SigningKeyRef, composite},
    v2::{CompositeSigning, HeldKey, SignatureInputs, signature::key_identifier},
};

impl ReceiptStorage for File {
    fn authorize_receipt(&self, publication: &Head, grant: &ReceiptGrant<'_>) -> Result<(), Error> {
        if &self.head == publication
            && grant.purpose == "publish"
            && !self.receipt_revoked.as_ref().is_some_and(|v| v.get())
        {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
    fn witness(&mut self, publication: &Head, _: &ReceiptGrant<'_>) -> Result<(), Error> {
        if publication.generation != self.head.generation + 1 {
            return Err(Error::Mismatch);
        }
        self.head = *publication;
        Ok(())
    }
}

#[test]
fn transaction_evidence_distinguishes_equal_images_and_never_resolves_a_displaced_retry() {
    let (prefix, pins) = fixture(false);
    let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let head = release
        .recover(initial.bytes(), None, &mut meter())
        .unwrap()
        .head();
    let first = edit(
        pins,
        &[Change {
            field: 2,
            index: 7,
            value: Some(&[46, 0]),
        }],
    );
    let alternate = Request {
        invocation: [0x52; 32],
        ..first
    };
    let key = composite::SigningKey::from_bytes(&[13; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let signer = key_identifier(2, &public);
    let keys = SignatureInputs::new(
        vec![signer],
        vec![HeldKey {
            algorithm: 2,
            key_id: signer,
            public_key: &public,
        }],
    );
    let grant = ReceiptGrant {
        signer,
        purpose: "publish",
        audience: first.audience,
        release: head.release,
        instance: head.instance,
        epoch: head.epoch,
        from: 4,
        through: 5,
        rely_on_signer: false,
    };
    let publish = |file: &mut File, request: &Request<'_>| {
        release
            .publish_attested(
                file,
                request,
                Protection::Clear,
                Issuer {
                    grant,
                    time: 5,
                    key: &key,
                    mode: CompositeSigning::Deterministic,
                },
                &mut meter(),
            )
            .unwrap()
    };
    let mut left = File::new(initial.bytes(), &head);
    let mut right = left.clone();
    let a = publish(&mut left, &first).receipt.unwrap().unwrap();
    let b = publish(&mut right, &alternate).receipt.unwrap().unwrap();
    assert_eq!(left.head.manifest, right.head.manifest);
    assert_eq!(left.head.image, right.head.image);
    assert_ne!(left.head.identifier, right.head.identifier);
    assert_ne!(left.head.request.digest, right.head.request.digest);
    for (receipt, request) in [(&a, &first), (&b, &alternate)] {
        let selected = receipt.frozen.head();
        let current = Current {
            instance: head.instance,
            epoch: head.epoch,
            generation: 1,
            manifest: selected.manifest,
            decision: Some(selected.identifier),
        };
        let [(_, image), (_, manifest)] = receipt.frozen.objects();
        let check = ReceiptCheck {
            receipt: receipt.name,
            purpose: "publish",
            request,
            image,
            manifest,
            time: 5,
            grant: Some(grant),
            publication: Some(selected),
            current: Some(current),
        };
        let verify = |input: ReceiptCheck<'_>| {
            release
                .verify_receipt(
                    receipt.carrier(),
                    &input,
                    ReadLimits::default(),
                    &keys,
                    &mut meter(),
                )
                .unwrap()
        };
        let verified = verify(check);
        let missing = release
            .verify_receipt(
                receipt.carrier(),
                &check,
                ReadLimits::default(),
                &SignatureInputs::default(),
                &mut meter(),
            )
            .unwrap();
        assert_eq!(
            (missing.signature, missing.authority),
            (Finding::Unavailable, Finding::Untrusted)
        );
        assert_eq!(
            verify(ReceiptCheck {
                grant: Some(ReceiptGrant {
                    signer: [0xff; 32],
                    ..grant
                }),
                ..check
            })
            .authority,
            Finding::Untrusted
        );
        assert_eq!(
            [
                verified.signature,
                verified.authority,
                verified.request,
                verified.image,
                verified.decision
            ],
            [Finding::Verified; 5]
        );
        assert_eq!(verified.freshness, Freshness::Current);
        let without = Current {
            decision: None,
            ..current
        };
        assert_eq!(
            verify(ReceiptCheck {
                current: Some(without),
                ..check
            })
            .freshness,
            Freshness::Unknown
        );
        assert_eq!(
            verify(ReceiptCheck {
                current: Some(Current {
                    generation: 2,
                    ..without
                }),
                ..check
            })
            .freshness,
            Freshness::Stale
        );
        assert_eq!(
            verify(ReceiptCheck {
                current: Some(Current {
                    decision: Some([5; 32]),
                    ..current
                }),
                ..check
            })
            .freshness,
            Freshness::Invalid
        );
        assert_eq!(
            verify(ReceiptCheck {
                grant: None,
                ..check
            })
            .authority,
            Finding::Untrusted
        );
        assert_eq!(
            verify(ReceiptCheck { time: 6, ..check }).authority,
            Finding::Untrusted
        );
        assert_eq!(
            verify(ReceiptCheck {
                purpose: "validate",
                ..check
            })
            .authority,
            Finding::Invalid
        );
        let wrong = Request {
            audience: [8; 32],
            ..*request
        };
        assert_eq!(
            verify(ReceiptCheck {
                request: &wrong,
                ..check
            })
            .authority,
            Finding::Invalid
        );
        let displaced = Request {
            invocation: [0x77; 32],
            ..*request
        };
        assert_eq!(
            verify(ReceiptCheck {
                request: &displaced,
                ..check
            })
            .request,
            Finding::Mismatch
        );
        let conflict = Request {
            action: super::super::Action::Changes(&[Change {
                field: 2,
                index: 7,
                value: Some(&[48, 0]),
            }]),
            ..*request
        };
        assert_eq!(
            verify(ReceiptCheck {
                request: &conflict,
                ..check
            })
            .request,
            Finding::Conflict
        );
        let no_proof = ReceiptCheck {
            publication: None,
            ..check
        };
        assert_eq!(verify(no_proof).decision, Finding::Incomplete);
        assert_eq!(
            verify(ReceiptCheck {
                grant: Some(ReceiptGrant {
                    rely_on_signer: true,
                    ..grant
                }),
                ..no_proof
            })
            .decision,
            Finding::Attested
        );
        let crate::v2::ReadGraph::Second(graph) =
            crate::v2::read(receipt.carrier(), crate::v2::ReadCapacity::default()).unwrap()
        else {
            panic!("generation two")
        };
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(&graph.blobs[0].bytes, None).unwrap();
        writer
            .add_signed_commit_with_mode(
                &[SigningKeyRef::Composite(&key)],
                CompositeSigning::Deterministic,
            )
            .unwrap();
        let commit_only = release
            .verify_receipt(
                &writer.into_inner(),
                &check,
                ReadLimits::default(),
                &keys,
                &mut meter(),
            )
            .unwrap();
        assert_eq!(commit_only.signature, Finding::Invalid);
        let mut concealed = SegmentWriter::new(Vec::new()).unwrap();
        concealed
            .attest_blob(&graph.blobs[0].bytes, &key, CompositeSigning::Deterministic)
            .unwrap();
        let mut claims = crate::v2::ReferenceFold::default();
        claims
            .add_suppression(crate::v2::Suppression::Blob(receipt.name.digest))
            .unwrap();
        concealed
            .add_rdf_with_references(&crate::v2::RdfFold::default(), &claims)
            .unwrap();
        concealed.add_commit().unwrap();
        assert!(matches!(
            release.verify_receipt(
                &concealed.into_inner(),
                &check,
                ReadLimits::default(),
                &keys,
                &mut meter()
            ),
            Err(Error::Opaque)
        ));
    }
    // Losing authority in a host callback after publication must never
    // expose the signature. The accepted publication remains observable.
    let mut revoked = File::new(initial.bytes(), &head);
    let flag = std::rc::Rc::new(std::cell::Cell::new(false));
    revoked.receipt_revoked = Some(flag.clone());
    let mut revoke = |bytes: &mut [u8; 32]| {
        flag.set(true);
        bytes.fill(5);
        Ok(())
    };
    let result = release
        .publish_attested(
            &mut revoked,
            &first,
            Protection::Clear,
            Issuer {
                grant,
                time: 5,
                key: &key,
                mode: CompositeSigning::Hedged(&mut revoke),
            },
            &mut meter(),
        )
        .unwrap();
    assert!(flag.get());
    assert!(matches!(
        result.receipt,
        Err(Failure::Refused(Error::Denied))
    ));
    assert_eq!(result.publication.head, left.head);
    let issue = |budget: &mut super::Meter| {
        release
            .publish_attested(
                &mut File::new(initial.bytes(), &head),
                &first,
                Protection::Clear,
                Issuer {
                    grant,
                    time: 5,
                    key: &key,
                    mode: CompositeSigning::Deterministic,
                },
                budget,
            )
            .unwrap()
    };
    let mut full = meter();
    let accepted = issue(&mut full);
    let signed = accepted.receipt.unwrap().unwrap();
    assert_eq!(
        full.charges()[super::Resource::Written],
        accepted.publication.written + signed.carrier().len() as u64
    );
    let mut exact = full.charges();
    let again = issue(&mut super::Meter::new(exact))
        .receipt
        .unwrap()
        .unwrap();
    assert_eq!(signed.carrier(), again.carrier());
    exact[super::Resource::Written] -= 1;
    let short = issue(&mut super::Meter::new(exact));
    assert_eq!(short.publication.head, left.head);
    assert!(matches!(
        short.receipt,
        Err(Failure::Refused(Error::Capacity {
            resource: super::Resource::Written,
            ..
        }))
    ));
    let writes = right.writes;
    assert!(publish(&mut right, &alternate).receipt.unwrap().is_none());
    assert!(matches!(
        release.transact(
            &mut right,
            &first,
            Mode::Resolve,
            Protection::Clear,
            &mut meter()
        ),
        Err(Failure::Indeterminate(Error::Unproven))
    ));
    assert_eq!(right.writes, writes);
}
