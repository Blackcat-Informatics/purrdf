// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Derive current releases from the logical handoff inputs. Recovery
//! reopens the original bytes without depending on a cached candidate.

use super::{
    Admission, Array, Binding, Bytes, EpochKey, Error, Failure, File, Ledger, Protection, RdfFold,
    ReadLimits, ReferenceFold, Referent, Release, ResolvedLeaf, SecretArray, SegmentWriter, Term,
    Text, Value, ValueName, encode, epoch, meter,
};
use crate::{
    cose::{SigningKeyRef, composite},
    v2::{
        CompositeSigning, HeldKey, SignatureInputs,
        secure::Policy,
        signature::key_identifier,
        state::{
            Elements, Export, Frozen, Handoff, Installation, Mapping, Meter, Origin, Previous,
            Provisioning, Reservation, Resource, Switch, Thresholds, Witness,
        },
    },
};

const RECORD: &[u8] = b"immutable record";
const DRAFT: &[u8] = b"draft";

struct Prefix {
    bytes: Vec<u8>,
    admission: Admission,
    definition: Vec<u8>,
}

impl Prefix {
    fn open(&self, inputs: &SignatureInputs<'_>) -> Release<'_> {
        let checkpoint = Policy::strict(inputs.trusted_keys(), &[2])
            .issue_checkpoint(&self.bytes)
            .unwrap();
        Release::admit_signed(
            &self.bytes,
            self.admission,
            ReadLimits::default(),
            inputs,
            &checkpoint,
            None,
            &mut meter(),
        )
        .unwrap()
    }
}

fn signed(
    signer: &composite::SigningKey,
    prior: Option<(&Prefix, &Frozen)>,
    clone: bool,
    draft: &[u8],
) -> Prefix {
    let n = Value::from;
    let text = |s: &str| Text(s.into());
    let absent = || Array(vec![n(1_u64)]);
    let pin = |bytes: &[u8]| {
        let name = ValueName::of(bytes);
        Array(vec![
            Array(vec![n(1_u64), Bytes(name.digest.to_vec())]),
            n(name.length),
        ])
    };
    let object = prior.is_some();
    let field = |id, name, kind| {
        Array(vec![
            n(id),
            text(name),
            text("one"),
            text(kind),
            n(1),
            absent(),
            absent(),
            absent(),
        ])
    };
    let schema = encode(&Array(vec![
        field(1, "record", if object { "object" } else { "bytes" }),
        field(2, "draft", "bytes"),
    ]));
    let mut initial = if object {
        ValueName::of(RECORD).digest.to_vec()
    } else {
        RECORD.to_vec()
    };
    let bits = initial.len() as u64 * 8;
    initial.extend_from_slice(draft);
    let layout = encode(&Array(vec![
        Array(vec![n(1), n(0), n(bits), n(bits), absent()]),
        Array(vec![n(2), n(bits), n(40), n(40), absent()]),
    ]));
    let mut assets = vec![
        ("schema", schema.as_slice()),
        ("layout", layout.as_slice()),
        ("image", initial.as_slice()),
    ];
    let migration;
    let (previous, migrate) = if let Some((old, export)) = prior {
        let [_, (manifest, bytes)] = export.objects();
        migration = encode(&Array(vec![
            pin(&old.definition),
            pin(bytes),
            pin(&initial),
        ]));
        assets.extend([
            ("old", old.definition.as_slice()),
            ("manifest", bytes),
            ("migration", migration.as_slice()),
            ("record", RECORD),
        ]);
        (
            Some(Previous {
                definition: old.admission.definition,
                manifest,
            }),
            Array(vec![n(2), pin(&migration)]),
        )
    } else {
        (None, absent())
    };
    let definition = encode(&Array(vec![
        text("gts2 state"),
        n(1),
        Bytes(vec![if clone { 0x42 } else { 0x41 }; 32]),
        n(u64::from(object)),
        pin(&schema),
        pin(&layout),
        pin(&initial),
        Array(vec![n(initial.len() as u64)]),
        Array(vec![
            text("private"),
            Array(vec![
                n(2),
                Bytes(vec![if object || clone { 0x21 } else { 0x20 }; 32]),
            ]),
        ]),
        migrate,
    ]));
    assets.push(("definition", definition.as_slice()));
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let mut rdf = RdfFold::default();
    let mut links = ReferenceFold::default();
    for (name, body) in assets {
        let term = rdf
            .intern_term(Term::Iri(format!("https://example.org/{name}").into()))
            .unwrap();
        let digest = writer.add_blob(body, None).unwrap();
        links.bindings.push(Binding {
            term: ResolvedLeaf::Named(term),
            referent: Referent::Blob(digest),
        });
    }
    writer.add_rdf_with_references(&rdf, &links).unwrap();
    let release = writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(signer)],
            CompositeSigning::Deterministic,
        )
        .unwrap();
    Prefix {
        bytes: writer.into_inner(),
        admission: Admission {
            release,
            definition: ValueName::of(&definition),
            previous,
        },
        definition,
    }
}

struct Fence {
    head: super::Head,
    clone_head: Option<super::Head>,
    token: u64,
    current: u64,
    revoke_on_install: bool,
    approved: Origin<'static>,
    completed: Option<Reservation>,
    pending: Option<Reservation>,
    installed: Vec<u8>,
    interrupted: bool,
}

impl Installation for Fence {
    fn authorize(
        &self,
        change: &Switch,
        origin: Origin<'_>,
        creation: Option<[u8; 32]>,
    ) -> Result<[u8; 32], Error> {
        let expected = if origin == Origin::Clone { 0xa2 } else { 0xa1 };
        if self.token == self.current
            && (self.head == change.source
                || self.completed.is_some_and(|r| r.transition == *change))
            && change.key == Some([0x21; 32])
            && self.approved == origin
            && creation == Some([expected; 32])
        {
            Ok([0x45; 32])
        } else {
            Err(Error::Denied)
        }
    }
    fn witness(&self, record: &Reservation) -> Result<Witness, Error> {
        if self.authorize(&record.transition, self.approved, record.creation)? != record.grant {
            return Err(Error::Denied);
        }
        if let Some(completed) = self.completed {
            let advanced = match self.approved {
                Origin::Continue(_) => self.head == record.candidate,
                Origin::Clone => {
                    self.head == record.transition.source
                        && self.clone_head == Some(record.candidate)
                }
            };
            if completed != *record || !advanced || self.pending.is_some() {
                return Err(Error::Conflict);
            }
            return Ok(Witness::Advanced);
        }
        if self.head != record.transition.source {
            return Err(Error::Stale);
        }
        match &self.pending {
            None => Ok(Witness::Original),
            Some(held) if held == record => Ok(Witness::Reserved),
            Some(_) => Err(Error::Conflict),
        }
    }
    fn reserve(&mut self, record: &Reservation) -> Result<(), Error> {
        if self.witness(record)? != Witness::Original {
            return Err(Error::Conflict);
        }
        self.pending = Some(*record);
        Ok(())
    }
    fn install(&mut self, record: &Reservation, bytes: &[u8]) -> Result<(), Error> {
        if self.revoke_on_install {
            self.current += 1;
        }
        if self.witness(record)? != Witness::Reserved {
            return Err(Error::Denied);
        }
        if !self.installed.is_empty() {
            return Err(Error::Conflict);
        }
        self.installed = bytes.to_vec();
        if self.interrupted {
            return Err(Error::Unproven);
        }
        Ok(())
    }
    fn reread(&mut self, record: &Reservation, out: &mut [u8]) -> Result<(), Error> {
        if self.witness(record)? == Witness::Original || out.len() != self.installed.len() {
            return Err(Error::Incomplete);
        }
        out.copy_from_slice(&self.installed);
        Ok(())
    }
    fn advance(&mut self, record: &Reservation) -> Result<(), Error> {
        if self.witness(record)? != Witness::Reserved {
            return Err(Error::Conflict);
        }
        self.completed = Some(*record);
        match self.approved {
            Origin::Continue(_) => self.head = record.candidate,
            Origin::Clone => self.clone_head = Some(record.candidate),
        }
        self.pending = None;
        Ok(())
    }
}

impl Provisioning for Ledger {
    fn acquire(&mut self, name: [u8; 32]) -> Result<(SecretArray<u8, 32>, [u8; 32]), Error> {
        if name != [0x21; 32] {
            return Err(Error::Denied);
        }
        let record = if self.assignment == 0x32 { 0xa2 } else { 0xa1 };
        Ok((SecretArray::new([self.assignment; 32]), [record; 32]))
    }
}

fn fresh(ledger: &mut Ledger, byte: u8) -> EpochKey<'_> {
    ledger.assignment = byte;
    EpochKey::provisioned([0x21; 32], ledger, Thresholds::default()).unwrap()
}

const fn element(field: u64) -> Elements {
    Elements {
        field,
        first: 0,
        count: 1,
    }
}

const RULES: [Mapping<'static>; 2] = [
    Mapping::StoreObject {
        from: element(1),
        to: element(1),
    },
    Mapping::Copy {
        from: element(2),
        to: element(2),
    },
];

fn fence(head: &super::Head) -> Fence {
    Fence {
        head: *head,
        clone_head: None,
        token: 1,
        current: 1,
        revoke_on_install: false,
        approved: Origin::Continue(&RULES),
        completed: None,
        pending: None,
        installed: Vec::new(),
        interrupted: false,
    }
}

#[test]
fn strict_release_preserves_findings_and_prices_each_verification() {
    let signer = composite::SigningKey::from_bytes(&[0x42; 64]).unwrap();
    let public = signer.verifying_key().to_bytes();
    let key_id = key_identifier(2, &public);
    let inputs = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: 2,
            public_key: &public,
        }],
    );
    let prefix = signed(&signer, None, false, DRAFT);
    let checkpoint = Policy::strict(inputs.trusted_keys(), &[2])
        .issue_checkpoint(&prefix.bytes)
        .unwrap();
    let admit = |expected: &[u8; 32], budget: &mut Meter| {
        Release::admit_signed(
            &prefix.bytes,
            prefix.admission,
            ReadLimits::default(),
            &inputs,
            expected,
            None,
            budget,
        )
    };
    let mut used = meter();
    let Err(ref error @ Error::Rejected(ref refusal)) = admit(&[0; 32], &mut used) else {
        panic!("wrong checkpoint must preserve strict findings");
    };
    assert_eq!(
        refusal.acceptance.checkpoint,
        crate::v2::secure::Checkpoint::Differs
    );
    assert_eq!(
        refusal.acceptance.findings[0].code,
        crate::v2::secure::Code::CheckpointMismatch
    );
    let acceptance = purrdf_testkit::error_capture::Capture::read(error)
        .child("rejection")
        .child("acceptance");
    assert_eq!(
        acceptance.child("checkpoint").code,
        "gts-p7-checkpoint-differs"
    );
    assert_eq!(
        acceptance.records("findings")[0].child("code").code,
        "gts-p7-code-checkpoint-mismatch"
    );
    // Prefix, key identifier, subject, representative, both components and checkpoint.
    assert_eq!(used.charges()[Resource::Crypto], 7);
    for limit in 4..=6 {
        let mut limits = meter().limits();
        limits[Resource::Crypto] = limit;
        assert!(
            matches!(admit(&checkpoint, &mut Meter::new(limits)), Err(Error::Capacity {
            resource: Resource::Crypto, requested
        }) if requested == limit + 1)
        );
    }
    let mut full = meter();
    admit(&checkpoint, &mut full).unwrap();
    admit(&checkpoint, &mut Meter::new(full.charges())).unwrap();
}

#[test]
fn rotation_requires_an_exact_mapping_and_reconciles_the_installed_banks() {
    let signer = composite::SigningKey::from_bytes(&[0x42; 64]).unwrap();
    let public = signer.verifying_key().to_bytes();
    let key_id = key_identifier(2, &public);
    let inputs = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: 2,
            public_key: &public,
        }],
    );
    let original = signed(&signer, None, false, DRAFT);
    let source = original.open(&inputs);
    let mut ledger = Ledger::default();
    let mut salt = 0;
    let mut entropy = || {
        salt += 1;
        Ok([salt; 32])
    };
    let working = source
        .initialize(
            Protection::Private {
                key: &mut epoch(&mut ledger),
                entropy: &mut entropy,
            },
            &mut meter(),
        )
        .unwrap();
    let head = source
        .recover(working.bytes(), Some(&mut epoch(&mut ledger)), &mut meter())
        .unwrap()
        .head();
    let mut file = File::new(working.bytes(), &head);
    let export = Export {
        actor: [0x42; 32],
        audience: [0x43; 32],
        expected: head,
    };
    let frozen = source
        .freeze(
            &mut file,
            &export,
            Some(&mut epoch(&mut ledger)),
            &mut meter(),
        )
        .unwrap();
    ledger.failures = super::super::FAILURES;
    assert!(matches!(
        source.recover(working.bytes(), Some(&mut epoch(&mut ledger)), &mut meter()),
        Err(Error::KeyCapacity)
    ));
    let [(_, image), (_, manifest)] = frozen.objects();
    let mut corrupt = manifest.to_vec();
    corrupt[0] ^= 1;
    assert!(matches!(
        source.restore_export(&head, image, &corrupt, &mut meter()),
        Err(Error::Mismatch)
    ));
    let mut impossible = head;
    impossible.request.digest[0] = 1;
    assert!(matches!(
        source.restore_export(&impossible, image, manifest, &mut meter()),
        Err(Error::Invalid)
    ));
    impossible = head;
    impossible.generation = 1;
    assert!(matches!(
        source.restore_export(&impossible, image, manifest, &mut meter()),
        Err(Error::Invalid)
    ));
    impossible = head;
    impossible.image[0] ^= 1;
    assert!(matches!(
        source.restore_export(&impossible, image, manifest, &mut meter()),
        Err(Error::Invalid)
    ));
    let restored = source
        .restore_export(&head, image, manifest, &mut meter())
        .unwrap();
    let source_counts = (ledger.encryptions, ledger.attempts);
    let target = signed(&signer, Some((&original, &restored)), false, DRAFT);
    let new = target.open(&inputs);
    let origin = Origin::Continue(&RULES);
    assert!(matches!(
        Handoff::compare(
            &source,
            &restored,
            &new,
            Origin::Continue(&RULES[..1]),
            &mut meter()
        ),
        Err(Error::Invalid)
    ));
    let altered = signed(&signer, Some((&original, &restored)), false, b"other");
    assert!(matches!(
        Handoff::compare(
            &source,
            &restored,
            &altered.open(&inputs),
            origin,
            &mut meter()
        ),
        Err(Error::Mismatch)
    ));
    let switched = Handoff::compare(&source, &frozen, &new, origin, &mut meter()).unwrap();
    let mut host = fence(&head);
    host.interrupted = true;
    let mut new_ledger = Ledger::default();
    assert!(matches!(
        switched.prepare(
            &host,
            Some(&epoch(&mut ledger)),
            Protection::Private {
                key: &mut fresh(&mut new_ledger, 0x30),
                entropy: &mut entropy
            },
            &mut meter()
        ),
        Err(Error::Mismatch)
    ));
    assert_eq!(new_ledger.encryptions, 0);
    new_ledger.unknown = true;
    assert!(matches!(
        switched.prepare(
            &host,
            Some(&epoch(&mut ledger)),
            Protection::Private {
                key: &mut fresh(&mut new_ledger, 0x31),
                entropy: &mut entropy
            },
            &mut meter()
        ),
        Err(Error::KeyCapacity)
    ));
    assert_eq!(
        new_ledger.last.unwrap().failures,
        super::super::Allowance::Unknown
    );
    new_ledger.unknown = false;
    let mut key = fresh(&mut new_ledger, 0x31);
    assert!(matches!(
        switched.prepare(
            &host,
            None,
            Protection::Private {
                key: &mut key,
                entropy: &mut entropy
            },
            &mut meter()
        ),
        Err(Error::Opaque)
    ));
    let substitute = [
        RULES[0],
        Mapping::Remove(element(2)),
        Mapping::Add {
            to: element(2),
            value: Some(DRAFT),
        },
    ];
    let unauthorized = Handoff::compare(
        &source,
        &restored,
        &new,
        Origin::Continue(&substitute),
        &mut meter(),
    )
    .unwrap();
    assert!(matches!(
        unauthorized.prepare(
            &host,
            None,
            Protection::Private {
                key: &mut key,
                entropy: &mut entropy
            },
            &mut meter()
        ),
        Err(Error::Denied)
    ));
    let candidate = switched
        .prepare(
            &host,
            Some(&epoch(&mut ledger)),
            Protection::Private {
                key: &mut key,
                entropy: &mut entropy,
            },
            &mut meter(),
        )
        .unwrap();
    let mut binding = meter();
    let record = switched
        .bind([1; 32], [2; 32], &candidate, Some(&mut key), &mut binding)
        .unwrap();
    let length = record.representation.length;
    let mut limits = binding.charges();
    for n in &mut limits.values {
        *n *= 2;
    }
    limits[Resource::Written] = length;
    let mut partial = limits;
    partial[Resource::Input] -= 1;
    partial[Resource::Work] = binding.charges()[Resource::Work] + length;
    assert!(matches!(
        switched.publish(&mut host, &record, &candidate, Some(&mut key), &mut Meter::new(partial)),
        Err(Failure::Refused(Error::Capacity { resource: Resource::Input, requested })) if requested == 2 * length
    ));
    assert_eq!(host.pending, None);
    let mut delayed = fence(&head);
    delayed.revoke_on_install = true;
    assert!(matches!(
        switched.publish(
            &mut delayed,
            &record,
            &candidate,
            Some(&mut key),
            &mut meter()
        ),
        Err(Failure::Indeterminate(Error::Denied))
    ));
    assert_eq!(delayed.installed.len(), 0);
    delayed.token = delayed.current;
    assert!(matches!(
        switched.reconcile(&mut delayed, &record, Some(&mut key), &mut meter()),
        Err(Failure::Indeterminate(Error::Incomplete))
    ));
    assert_eq!(delayed.head, head);
    delayed.revoke_on_install = false;
    let mut altered_bytes = candidate.bytes().to_vec();
    altered_bytes[0] ^= 1;
    assert!(matches!(
        switched.resume_installation(
            &mut delayed,
            &record,
            &altered_bytes,
            Some(&mut key),
            &mut meter()
        ),
        Err(Failure::Indeterminate(Error::Mismatch))
    ));
    assert_eq!(delayed.installed.len(), 0);
    let mut success = fence(&head);
    let proof = switched
        .publish(
            &mut success,
            &record,
            &candidate,
            Some(&mut key),
            &mut Meter::new(limits),
        )
        .unwrap();
    assert_eq!(proof.charges, limits);
    assert_eq!(proof.installed.candidate, success.head);
    assert_eq!(proof.initial_witness, Witness::Reserved);
    assert_eq!(proof.current_at_reservation, head);
    assert_eq!(proof.comparison, origin);
    assert!(matches!(
        switched.publish(&mut host, &record, &candidate, Some(&mut key), &mut meter()),
        Err(Failure::Indeterminate(Error::Unproven))
    ));
    assert_eq!(host.head, head);
    assert_eq!(host.pending, Some(record));
    host.approved = Origin::Clone;
    assert!(matches!(
        switched.reconcile(&mut host, &record, Some(&mut key), &mut meter()),
        Err(Failure::Indeterminate(Error::Denied))
    ));
    assert_eq!(host.installed, candidate.bytes());
    host.approved = origin;
    let mut conflict = record;
    conflict.new_file = [3; 32];
    assert!(matches!(
        switched.reconcile(&mut host, &conflict, Some(&mut key), &mut meter()),
        Err(Failure::Indeterminate(Error::Conflict))
    ));
    let verified = new
        .recover(candidate.bytes(), Some(&mut key), &mut meter())
        .unwrap();
    let inactive = verified.extents.get(super::Bank::One, 0).unwrap().payload;
    host.installed[inactive] ^= 1;
    assert!(
        new.recover(&host.installed, Some(&mut key), &mut meter())
            .is_ok()
    );
    assert!(matches!(
        switched.reconcile(&mut host, &record, Some(&mut key), &mut meter()),
        Err(Failure::Indeterminate(Error::Mismatch))
    ));
    assert_eq!(host.head, head);
    host.installed[inactive] ^= 1;
    let reopened = target.open(&inputs);
    let restart = Handoff::compare(&source, &restored, &reopened, origin, &mut meter()).unwrap();
    // The first fence expired after reservation but before any write.
    // A restarted verifier needs the retained bytes and the original grant.
    let completed = restart
        .resume_installation(
            &mut delayed,
            &record,
            candidate.bytes(),
            Some(&mut key),
            &mut Meter::new(limits),
        )
        .unwrap();
    assert_eq!(completed.charges, limits);
    assert_eq!(delayed.head, record.candidate);
    assert_eq!(delayed.pending, None);
    assert!(matches!(
        restart.resume_installation(
            &mut delayed,
            &record,
            candidate.bytes(),
            Some(&mut key),
            &mut meter()
        ),
        Err(Failure::Indeterminate(Error::Unproven))
    ));
    assert!(matches!(
        restart.resume_installation(
            &mut host,
            &record,
            candidate.bytes(),
            Some(&mut key),
            &mut meter()
        ),
        Err(Failure::Indeterminate(Error::Conflict))
    ));
    restart
        .reconcile(&mut host, &record, Some(&mut key), &mut meter())
        .unwrap();
    assert_eq!(host.head, record.candidate);
    assert_eq!(host.head.epoch, 1);
    assert_eq!(host.head.generation, 0);
    assert_eq!(host.pending, None);
    restart
        .reconcile(&mut host, &record, Some(&mut key), &mut meter())
        .unwrap();
    assert_eq!(new_ledger.encryptions, 4);
    assert_eq!(source_counts, (ledger.encryptions, ledger.attempts));
    let copied = signed(&signer, None, true, DRAFT);
    let distinct = copied.open(&inputs);
    assert!(matches!(
        Handoff::compare(&source, &restored, &distinct, origin, &mut meter()),
        Err(Error::Mismatch)
    ));
    let cloned =
        Handoff::compare(&source, &restored, &distinct, Origin::Clone, &mut meter()).unwrap();
    host = fence(&head);
    host.approved = Origin::Clone;
    let mut separate = Ledger::default();
    let mut clone_key = fresh(&mut separate, 0x32);
    let writable = cloned
        .prepare(
            &host,
            None,
            Protection::Private {
                key: &mut clone_key,
                entropy: &mut entropy,
            },
            &mut meter(),
        )
        .unwrap();
    let independent = distinct
        .recover(writable.bytes(), Some(&mut clone_key), &mut meter())
        .unwrap()
        .head();
    assert_ne!(independent.instance, head.instance);
    assert_eq!((independent.epoch, independent.generation), (0, 0));
    assert_eq!(independent.image, head.image);
    let record = cloned
        .bind(
            [1; 32],
            [3; 32],
            &writable,
            Some(&mut clone_key),
            &mut meter(),
        )
        .unwrap();
    cloned
        .publish(
            &mut host,
            &record,
            &writable,
            Some(&mut clone_key),
            &mut meter(),
        )
        .unwrap();
    let confirmed = cloned
        .reconcile(&mut host, &record, Some(&mut clone_key), &mut meter())
        .unwrap();
    assert_eq!(confirmed.initial_witness, Witness::Advanced);
    assert_eq!(host.clone_head, Some(independent));
    assert_eq!(host.head, head);
    assert_eq!(separate.encryptions, 4);
}

#[test]
fn private_delivery_checks_the_complete_original_before_host_access() {
    use crate::v2::{
        sealing::SealingInputs,
        state::{Delivery, Grant},
    };
    let signer = composite::SigningKey::from_bytes(&[0x42; 64]).unwrap();
    let public = signer.verifying_key().to_bytes();
    let key_id = key_identifier(2, &public);
    let publishers = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: 2,
            public_key: &public,
        }],
    );
    let original = signed(&signer, None, false, DRAFT);
    let id = [0x59; 32];
    let (bytes, keys) = seal_member(&signer, id, &original.bytes);
    assert!(
        !bytes
            .windows(original.definition.len())
            .any(|w| w == original.definition)
    );
    let policy = Policy::strict(publishers.trusted_keys(), &[2]);
    let inner = Grant {
        publishers: &publishers,
        opening: None,
        checkpoint: policy.issue_checkpoint(&original.bytes).unwrap(),
    };
    let empty = SealingInputs::default();
    let mut delivery = Delivery {
        audience: id,
        member: ValueName::of(&original.bytes),
        outer: Grant {
            publishers: &publishers,
            opening: Some(&empty),
            checkpoint: policy.issue_checkpoint(&bytes).unwrap(),
        },
    };
    let denied = |delivery: &Delivery<'_>, grant, limits, meter: &mut Meter| {
        delivery.open::<()>(
            &bytes,
            original.admission,
            grant,
            limits,
            meter,
            |_, _, _| panic!("unauthorized host call"),
        )
    };
    assert!(denied(&delivery, inner, ReadLimits::default(), &mut meter()).is_err());
    delivery.outer.opening = Some(&keys);
    let mut low = meter().limits();
    low[Resource::Crypto] = 2;
    assert!(matches!(
        denied(
            &delivery,
            inner,
            ReadLimits::default(),
            &mut Meter::new(low)
        ),
        Err(Error::Capacity {
            resource: Resource::Crypto,
            requested: 3
        })
    ));
    delivery.audience[0] ^= 1;
    assert!(matches!(
        denied(&delivery, inner, ReadLimits::default(), &mut meter()),
        Err(Error::Denied)
    ));
    delivery.audience = id;
    let wrong = Grant {
        checkpoint: delivery.outer.checkpoint,
        ..inner
    };
    assert!(matches!(
        denied(&delivery, wrong, ReadLimits::default(), &mut meter()),
        Err(Error::Rejected(_))
    ));
    let count = |mut input: &[u8]| {
        let mut items = 0;
        while let Some(item) = crate::v2::Item::first(input).unwrap() {
            items += 1_u64;
            input = &input[item.bytes().len()..];
        }
        items
    };
    // Neither read requests labelling. The allowance must fit the sum
    // of both records, even though either would fit on its own.
    let mut limits = ReadLimits::default();
    limits.work.labelling_units = 0;
    limits.second_generation.items = count(&bytes) + count(&original.bytes) - 1;
    assert!(denied(&delivery, inner, limits, &mut meter()).is_err());
    limits.second_generation.items += 1;
    let mut shared = meter().limits();
    shared[Resource::Input] = (bytes.len() + original.bytes.len() - 1) as u64;
    assert!(matches!(
        denied(
            &delivery,
            inner,
            ReadLimits::default(),
            &mut Meter::new(shared)
        ),
        Err(Error::Capacity {
            resource: Resource::Input,
            ..
        })
    ));
    delivery
        .open(
            &bytes,
            original.admission,
            inner,
            limits,
            &mut meter(),
            |release, _, _| {
                assert_eq!(release.prefix, original.bytes);
                assert_eq!(release.admission.release, original.admission.release);
                Ok(())
            },
        )
        .unwrap();
}

pub(super) fn seal_member(
    signer: &composite::SigningKey,
    id: [u8; 32],
    member: &[u8],
) -> (Vec<u8>, crate::v2::sealing::SealingInputs) {
    use crate::v2::{
        Audience, RecipientWriter, WrapRecipient,
        sealing::{RecipientInput, RecipientSecretKey, SealingInputs, SegmentKey},
    };
    let key_bytes = [0x65; 32];
    let key = SegmentKey::from_bytes(key_bytes);
    let seed = [0x5e; 32];
    let recipient = RecipientSecretKey::from_seed(&seed);
    let recipients = [WrapRecipient {
        public: recipient.public_key(),
        randomness: &[0x68; 64],
    }];
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id,
            key: &key,
            recipients: &recipients,
            context: b"confidential",
        })
        .unwrap();
    let mut uses = 0..;
    writer
        .add_private_blob(&id, member, || Ok(uses.next().unwrap()))
        .unwrap();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(signer)],
            CompositeSigning::Deterministic,
        )
        .unwrap();
    let bytes = writer.into_inner();
    let keys = SealingInputs::new(
        &[],
        &[RecipientInput {
            suite: 1,
            id: recipient.public_key().identifier(),
            seed: &seed,
        }],
    )
    .unwrap();
    (bytes, keys)
}
