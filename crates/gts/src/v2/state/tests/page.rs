// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Page membership, confidentiality and range continuity at one decision.

use super::super::{
    Bank, DecisionPin, Disclosure, Error, Membership, Meter, PageGrant, Protection, RangePin,
    RangeSource, Release, Resource, directory::Interval, representation_pin,
};
use super::{Ledger, epoch, fixture, meter};
use crate::v2::{ReadLimits, ValueName};
use std::io;

struct Ranges<'a> {
    bytes: &'a [u8],
    file: RangePin,
    trusted: Option<DecisionPin>,
    fields_only: bool,
    reads: Vec<(u64, usize)>,
    change: Option<usize>,
    failure: Option<io::ErrorKind>,
    withheld: std::ops::Range<usize>,
}

impl RangeSource for Ranges<'_> {
    fn authorize(&self, grant: &PageGrant, disclosure: Disclosure) -> Result<(), Error> {
        if Some(grant.decision) != self.trusted {
            return Err(Error::Untrusted);
        }
        if grant.audience != [0x43; 32]
            || self.fields_only
                && !matches!(disclosure, Disclosure::Field(access) if access.field == 1 && access.index == 7)
        {
            return Err(Error::Denied);
        }
        if grant.file != self.file {
            return Err(Error::ChangedRepresentation);
        }
        Ok(())
    }

    fn read(&mut self, expected: RangePin, at: u64, out: &mut [u8]) -> io::Result<RangePin> {
        assert_eq!(expected, self.file);
        self.reads.push((at, out.len()));
        if let Some(kind) = self.failure {
            return Err(kind.into());
        }
        let start = usize::try_from(at).unwrap();
        if start < self.withheld.end && self.withheld.start < start + out.len() {
            return Err(io::ErrorKind::NotFound.into());
        }
        out.copy_from_slice(&self.bytes[start..start + out.len()]);
        let mut actual = self.file;
        if self.change == Some(self.reads.len()) {
            actual.validator[0] ^= 1;
        }
        Ok(actual)
    }
}

#[test]
fn compact_and_directory_reads_hold_one_decision_and_disclose_only_granted_bytes() {
    for private in [false, true] {
        let (prefix, admission) = fixture(private);
        let release =
            Release::admit(&prefix, admission, ReadLimits::default(), &mut meter()).unwrap();
        let mut ledger = Ledger::default();
        let mut key = epoch(&mut ledger);
        let mut salt = 0;
        let mut fill = || {
            salt += 1;
            Ok([salt; 32])
        };
        let protection = if private {
            Protection::Private {
                key: &mut key,
                entropy: &mut fill,
            }
        } else {
            Protection::Clear
        };
        let initial = release.initialize(protection, &mut meter()).unwrap();
        let input = initial.bytes();
        let current = release
            .recover(input, private.then_some(&mut key), &mut meter())
            .unwrap();
        let file = RangePin {
            identity: [1; 32],
            length: input.len() as u64,
            validator: representation_pin(input, &mut meter()).unwrap().digest,
        };
        let grant = PageGrant {
            file,
            decision: current.decision_pin(),
            audience: [0x43; 32],
        };
        let mut source = Ranges {
            file,
            trusted: Some(grant.decision),
            bytes: input,
            fields_only: false,
            reads: Vec::new(),
            change: None,
            failure: None,
            withheld: 0..0,
        };
        let proof = current
            .prove_page(&grant, 0, &source, &mut meter())
            .unwrap();
        let flag = current
            .prove_page(&grant, 1, &source, &mut meter())
            .unwrap();
        let compact = Membership::Compact(proof.bytes());
        let mut used = meter();
        let page = grant
            .read_page(
                &release,
                &mut source,
                0,
                compact,
                private.then_some(&mut key),
                &mut used,
            )
            .unwrap();
        assert_eq!(page.selected, current.pages()[0]);
        assert_eq!(page.bytes(), &current.image.as_bytes()[..64]);
        assert_eq!(source.reads.len(), 3);
        let selected = current.extents.get(Bank::Zero, 0).unwrap();
        assert_eq!(
            source.reads[2],
            (selected.start as u64, selected.frame_length())
        );
        let input_total =
            source.reads.iter().map(|r| r.1 as u64).sum::<u64>() + proof.bytes().len() as u64;
        assert_eq!(used.charges()[Resource::Input], input_total);
        let mut exact = Meter::new(used.charges());
        grant
            .read_page(
                &release,
                &mut source,
                0,
                compact,
                private.then_some(&mut key),
                &mut exact,
            )
            .unwrap();
        let mut short = used.charges();
        short.values[Resource::Input as usize] -= 1;
        assert!(matches!(
            grant.read_page(
                &release,
                &mut source,
                0,
                compact,
                private.then_some(&mut key),
                &mut Meter::new(short)
            ),
            Err(Error::Capacity {
                resource: Resource::Input,
                ..
            })
        ));
        source.reads.clear();
        let mut limited = used.charges();
        limited.values[Resource::Pages as usize] = 1;
        assert!(matches!(
            grant.read_page(
                &release,
                &mut source,
                0,
                compact,
                private.then_some(&mut key),
                &mut Meter::new(limited)
            ),
            Err(Error::Capacity {
                resource: Resource::Pages,
                requested: 2
            })
        ));
        assert_eq!(source.reads.len(), 2);
        source.reads.clear();
        let full = grant
            .read_page(
                &release,
                &mut source,
                0,
                Membership::Directory,
                private.then_some(&mut key),
                &mut meter(),
            )
            .unwrap();
        assert_eq!(full.bytes(), page.bytes());
        let neighbour = current.extents.get(Bank::Zero, 1).unwrap();
        assert_eq!(source.reads.len(), 4);
        assert_eq!(source.reads[3], (neighbour.identifier as u64, 32));
        source.reads.clear();
        source.change = Some(3);
        assert!(matches!(
            grant.read_page(
                &release,
                &mut source,
                0,
                compact,
                private.then_some(&mut key),
                &mut meter()
            ),
            Err(Error::ChangedRepresentation)
        ));
        source.change = None;
        assert!(matches!(
            grant.read_page(
                &release,
                &mut source,
                1,
                compact,
                private.then_some(&mut key),
                &mut meter()
            ),
            Err(Error::Invalid)
        ));
        if private {
            assert!(matches!(
                grant.read_page(&release, &mut source, 0, compact, None, &mut meter()),
                Err(Error::Opaque)
            ));
            let decision = current.extents.get(grant.decision.bank, 2).unwrap();
            for at in [decision.start, decision.digest] {
                let mut altered = input.to_vec();
                altered[at] = altered[at].wrapping_add(1);
                let file = RangePin {
                    validator: representation_pin(&altered, &mut meter()).unwrap().digest,
                    ..grant.file
                };
                let mut damaged = Ranges {
                    bytes: &altered,
                    file,
                    reads: Vec::new(),
                    withheld: source.withheld.clone(),
                    ..source
                };
                let attempt = PageGrant { file, ..grant };
                assert!(matches!(
                    attempt.read_page(&release, &mut damaged, 0, compact, None, &mut meter()),
                    Err(Error::Invalid)
                ));
            }
            let mut swapped = grant;
            swapped.decision.bank = swapped.decision.bank.other();
            source.trusted = Some(swapped.decision);
            assert!(matches!(
                swapped.read_page(&release, &mut source, 0, compact, None, &mut meter()),
                Err(Error::Invalid)
            ));
            source.trusted = Some(grant.decision);
        }
        for kind in [
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::PermissionDenied,
        ] {
            source.failure = Some(kind);
            let failed = grant.read_page(
                &release,
                &mut source,
                0,
                compact,
                private.then_some(&mut key),
                &mut meter(),
            );
            assert!(matches!(
                (kind, failed),
                (io::ErrorKind::UnexpectedEof, Err(Error::ShortRead(_)))
                    | (io::ErrorKind::PermissionDenied, Err(Error::Storage(_)))
            ));
        }
        source.failure = None;
        source.reads.clear();
        source.trusted = None;
        assert!(matches!(
            grant.read_page(
                &release,
                &mut source,
                0,
                compact,
                private.then_some(&mut key),
                &mut meter()
            ),
            Err(Error::Untrusted)
        ));
        source.trusted = Some(grant.decision);
        source.fields_only = true;
        assert!(matches!(
            current.prove_page(&grant, 0, &source, &mut meter()),
            Err(Error::Denied)
        ));
        assert!(matches!(
            grant.read_page(
                &release,
                &mut source,
                0,
                compact,
                private.then_some(&mut key),
                &mut meter()
            ),
            Err(Error::Denied)
        ));
        assert_eq!(source.reads, [] as [(u64, usize); 0]);
        grant
            .read_field(
                &release,
                &mut source,
                super::super::FieldRequest {
                    field: 1,
                    index: 7,
                    value: compact,
                    presence: Some(Membership::Compact(flag.bytes())),
                },
                private.then_some(&mut key),
                &mut meter(),
                |value| assert!(value.is_none()),
            )
            .unwrap();
        assert_eq!(source.reads.len(), 4);
        assert_eq!(
            source.reads[3],
            (neighbour.start as u64, neighbour.frame_length())
        );
    }
}

#[test]
fn crossing_proof_binds_the_complete_identifier_and_the_order_of_siblings() {
    let mut directory = vec![0u8; 511];
    for i in 0..4088u64 {
        directory.extend(i.to_le_bytes());
        directory.extend([0; 24]);
    }
    let plan = Interval::new(4088, 2032).unwrap();
    let target = 511 + 32 * 2032;
    let id = directory[target..target + 32].try_into().unwrap();
    let expected = ValueName::of(&directory).digest;
    let mut proof = plan
        .encode(&directory, &expected, &mut meter())
        .unwrap()
        .0
        .clone();
    let check = |bytes: &[u8]| plan.verify(bytes, &directory[..511], id, &expected, &mut meter());
    check(&proof).unwrap();
    let n = proof.len();
    assert_eq!(n, 2515);
    let mut limits = meter().limits();
    limits.values[Resource::Decoded as usize] = 2048 + 13 * 32 - 1;
    let truncated = &proof[..n - 1];
    assert!(matches!(
        plan.verify(
            truncated,
            &directory[..511],
            id,
            &expected,
            &mut Meter::new(limits)
        ),
        Err(Error::Capacity {
            resource: Resource::Decoded,
            ..
        })
    ));
    assert!(matches!(check(truncated), Err(Error::Wire(_))));
    proof[n - 13 * 34 - 2] ^= 1;
    assert!(matches!(check(&proof), Err(Error::Invalid)));
    proof[n - 13 * 34 - 2] ^= 1;
    let (left, right) = proof.split_at_mut(n - 34);
    left[n - 68..].swap_with_slice(right);
    assert!(matches!(check(&proof), Err(Error::Invalid)));
    assert!(matches!(
        Interval::new(4097, 0),
        Err(Error::Capacity {
            resource: Resource::Pages,
            ..
        })
    ));
}

// P12 directory boundaries use a clear selection bitmap and little-endian
// ordinals as identifiers. Only the geometry and detached proof are inputs.
pub(in crate::v2) fn observe_directory(
    case: &purrdf_lex::json::Value,
    proof: &[u8],
) -> ([u8; 32], purrdf_lex::json::Value) {
    use purrdf_lex::{cbor, json::Value as Json};

    let number = |key: &str| usize::try_from(case[key].as_u64().unwrap()).unwrap();
    let count = number("page_count");
    let coordinate = number("coordinate");
    let plan = Interval::new(count, coordinate).unwrap();
    let bitmap = count.div_ceil(8);
    let mut dir = vec![0; bitmap];
    for index in 0..count {
        dir.extend((index as u64).to_le_bytes());
        dir.extend([0; 24]);
    }
    let digest = ValueName::of(&dir).digest;
    let start = bitmap + 32 * coordinate;
    let id = dir[start..start + 32].try_into().unwrap();
    plan.verify(proof, &dir[..bitmap], id, &digest, &mut meter())
        .unwrap();
    let encoded = plan.encode(&dir, &digest, &mut meter()).unwrap();
    assert_eq!(encoded.0, proof);
    let record = cbor::decode(&encoded.0, cbor::Limits::DEFAULT).unwrap();
    let fields = record.as_array().unwrap();
    let result = Json::object([
        (
            "chunks_length",
            Json::from(fields[3].as_bytes().unwrap().len() as u64),
        ),
        (
            "siblings",
            Json::from(fields[4].as_array().unwrap().len() as u64),
        ),
    ]);
    (digest, result)
}

#[test]
#[ignore = "requires the pinned P12 directory evidence"]
fn pinned_directory_and_page_hash_inputs() {
    use purrdf_hash::hex;
    use purrdf_lex::json;
    use std::fs;
    let root =
        std::path::PathBuf::from(std::env::var_os("PURRDF_GTS_QUALIFICATION_VECTORS").unwrap())
            .join("P12/working-state-evidence");
    let load = |file: &str| json::read(&fs::read_to_string(root.join(file)).unwrap()).unwrap();
    let digest = |field: &json::Value| hex::decode_32(field.as_str().unwrap()).unwrap();
    let number = |field: &json::Value| usize::try_from(field.as_u64().unwrap()).unwrap();
    let cases = load("cases.json");
    let proofs = cases["proofs"].as_array().unwrap();
    assert_eq!(proofs.len(), 7);
    let first = &cases["cases"].as_array().unwrap()[0];
    let selection = hex::decode(first["result"]["selection"].as_str().unwrap()).unwrap();
    let expected = digest(&first["directory"]);
    let mut dir = Vec::new();
    for case in &proofs[1..3] {
        let body = fs::read(root.join(case["input_file"].as_str().unwrap())).unwrap();
        let mut fields = crate::v2::fields::Fields::new(&body);
        fields.record(5).unwrap();
        assert_eq!(fields.text().unwrap(), "gts2 page proof");
        assert_eq!(fields.uint().unwrap(), 1);
        assert_eq!(fields.uint().unwrap(), case["coordinate"].as_u64().unwrap());
        dir.extend_from_slice(fields.bytes().unwrap());
    }
    assert_eq!(ValueName::of(&dir).digest, expected);
    check_changed_nodes(&cases["incremental"], &dir);
    for case in &proofs[..3] {
        let proof = fs::read(root.join(case["input_file"].as_str().unwrap())).unwrap();
        let plan = Interval::new(65, number(&case["coordinate"])).unwrap();
        assert_eq!(plan.encode(&dir, &expected, &mut meter()).unwrap().0, proof);
        plan.verify(
            &proof,
            &selection,
            &digest(&case["identifier"]),
            &expected,
            &mut meter(),
        )
        .unwrap();
    }
    for pair in proofs[3..].as_chunks::<2>().0 {
        let mut dir = vec![1];
        for page in pair {
            dir.extend(digest(&page["identifier"]));
        }
        let expected = ValueName::of(&dir).digest;
        for page in pair {
            let proof = hex::decode(page["proof_hex"].as_str().unwrap()).unwrap();
            let plan = Interval::new(2, number(&page["coordinate"])).unwrap();
            assert_eq!(plan.encode(&dir, &expected, &mut meter()).unwrap().0, proof);
            plan.verify(
                &proof,
                &[1],
                &digest(&page["identifier"]),
                &expected,
                &mut meter(),
            )
            .unwrap();
        }
    }
}

fn check_changed_nodes(rows: &purrdf_lex::json::Value, directory: &[u8]) {
    use super::super::{directory::Retained, protection::Plain};
    use purrdf_hash::hex;
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let mut image = vec![0; 65 * 64];
    for (i, b) in (0u8..64).enumerate() {
        image[31 * 64 + i] = b;
    }
    for (row, after) in rows.iter().zip([directory, image.as_slice()]) {
        let mut before = vec![0; after.len()];
        if row["name"].as_str() == Some("directory") {
            // Use only the directory supplied by the standalone proofs.
            // Invert the edit's selection and identifier across the boundary.
            before.copy_from_slice(after);
            before[3] ^= 0x80;
            before[9 + 32 * 31..9 + 32 * 32].fill(0);
        } else {
            assert_eq!(row["name"].as_str(), Some("image"));
            assert_eq!(
                ValueName::of(&before).digest,
                hex::decode_32(row["before"].as_str().unwrap()).unwrap()
            );
        }
        let pin = ValueName::of(&before);
        let mut retained = Retained::build(Plain(before), &pin.digest, &mut meter()).unwrap();
        let mut nodes = Vec::new();
        let root = retained
            .update(after, &mut meter(), &mut |range, hash| {
                nodes.push((range.start / 1024, range.len().div_ceil(1024), hash));
            })
            .unwrap();
        assert_eq!(root, ValueName::of(after).digest);
        assert_eq!(
            root,
            hex::decode_32(row["after"].as_str().unwrap()).unwrap()
        );
        let expected = row["changed_nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), expected.len());
        for ((start, leaves, hash), record) in nodes.into_iter().zip(expected) {
            let fields = record.as_array().unwrap();
            assert_eq!(fields[0].as_u64(), Some(start as u64));
            assert_eq!(fields[1].as_u64(), Some(leaves as u64));
            assert_eq!(hash, hex::decode_32(fields[2].as_str().unwrap()).unwrap());
        }
    }
}

pub(super) fn withheld_page(release: &Release<'_>, input: &[u8]) -> Error {
    let recovered = release.recover(input, None, &mut meter()).unwrap();
    let page = recovered.extents.get(Bank::Zero, 1).unwrap();
    let file = RangePin {
        identity: [1; 32],
        length: input.len() as u64,
        validator: representation_pin(input, &mut meter()).unwrap().digest,
    };
    let grant = PageGrant {
        file,
        decision: recovered.decision_pin(),
        audience: [0x43; 32],
    };
    let mut source = Ranges {
        file,
        trusted: Some(grant.decision),
        bytes: input,
        fields_only: false,
        reads: Vec::new(),
        change: None,
        failure: None,
        withheld: 0..0,
    };
    let available = grant
        .read_page(
            release,
            &mut source,
            1,
            Membership::Directory,
            None,
            &mut meter(),
        )
        .unwrap();
    assert_eq!(available.bytes(), [0; 68]);
    source.withheld = page.start..page.end;
    let Err(error) = grant.read_page(
        release,
        &mut source,
        1,
        Membership::Directory,
        None,
        &mut meter(),
    ) else {
        panic!("missing page read")
    };
    error
}
