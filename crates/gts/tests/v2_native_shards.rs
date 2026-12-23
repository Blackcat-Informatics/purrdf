// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Cross-member blank identities, partial results and independently reconstructed set coverage.

use core::num::NonZeroU64;
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::fixture::visible_snapshot_projection;
use purrdf_gts::v2::snapshot::native::{
    NativeAnswerGrade, NativeGraphScope, NativePattern, NativeShardSet, QuadOrder, ShardMember,
};
use purrdf_gts::v2::snapshot::native::{NativePacking, ShardBound, ShardInput};
use purrdf_gts::v2::snapshot::{
    BootstrapRead, ProjectionVariant, SnapshotBounds, SnapshotError, SnapshotLocation,
    SnapshotProjection, SnapshotRangeInput, SnapshotReader, SnapshotRole,
};
use purrdf_gts::v2::snapshot::{SnapshotBinding, SnapshotOffer, SnapshotSelection, SnapshotWriter};
use purrdf_gts::v2::{RdfFold, ReadCapacity, ReadGraph, SegmentWriter, read};
use purrdf_lex::cbor::{self, Value};
use std::io;

#[path = "support/http_reply.rs"]
mod http_reply;

macro_rules! bytes {
    ($name:literal) => {
        include_bytes!(concat!("golden/snapshot/", $name, ".bin")).as_slice()
    };
}
const BOUNDS: SnapshotBounds = SnapshotBounds {
    blocks: 8192,
    requests: 8192,
    physical: 2_000_000,
    decoded: 2_000_000,
    per_frame: 4096,
    per_encoded_frame: 4096,
    per_request: 4096,
    range_output: 4096,
};

fn ranges(data: &[u8]) -> impl SnapshotRangeInput + '_ {
    move |pos: u64, buf: &mut [u8]| -> io::Result<Option<usize>> {
        let at = usize::try_from(pos).unwrap();
        buf.copy_from_slice(&data[at..at + buf.len()]);
        Ok(Some(buf.len()))
    }
}
fn reader(data: &[u8]) -> SnapshotReader<impl SnapshotRangeInput + '_> {
    SnapshotReader::new(data.len() as u64, BOUNDS, ranges(data))
}

fn set<R: SnapshotRangeInput>(reader: &mut SnapshotReader<R>) -> NativeShardSet {
    let catalog = reader.open(BootstrapRead::Exact, None).unwrap();
    let selection = reader.select(&catalog, None).unwrap().unwrap();
    NativeShardSet::open(&selection, [77; 32]).unwrap()
}
fn selection(bytes: &[u8]) -> SnapshotSelection {
    let mut src = reader(bytes);
    let cat = src.open(BootstrapRead::Exact, None).unwrap();
    src.select(&cat, None).unwrap().unwrap()
}
fn object(data: &'static [u8]) -> (u64, impl SnapshotRangeInput) {
    (data.len() as u64, ranges(data))
}

#[test]
fn shard_set_open_admits_only_bounded_backward_descriptor_claims() {
    let base = bytes!("set-complete");
    let original = selection(base);
    for (back, encoded, decoded) in [(32_u64, 32_u64, 16_u64), (31, 32, 16), (32, 32, 4097)] {
        let mut writer = SnapshotWriter::new(base.to_vec(), base.len() as u64, 4096).unwrap();
        let parent = writer.position();
        let mut body = cbor::decode(original.manifest().body(), cbor::Limits::DEFAULT).unwrap();
        let fields = body.as_array_mut().unwrap();
        // Preserve the three old roots when appending the new manifest.
        for root in &mut fields[6].as_array_mut().unwrap()[1..] {
            relocate(root, original.binding().manifest.start, parent);
        }
        fields.push(Value::Array(vec![
            u64::MAX.into(),
            Value::Array(vec![
                Value::Bytes(vec![7; 32]),
                back.into(),
                encoded.into(),
                decoded.into(),
            ]),
        ]));
        let manifest = writer.append_block(&cbor::encode(&body)).unwrap();
        let (bytes, pin) = writer
            .publish(&[SnapshotOffer {
                binding: SnapshotBinding {
                    manifest,
                    ..original.binding()
                },
                dataset: original.dataset(),
                position: (0, 1),
            }])
            .unwrap();
        let mut reader = reader(&bytes);
        let catalog = reader.open(BootstrapRead::Exact, Some(pin)).unwrap();
        let selected = reader.select(&catalog, None);
        if back < encoded {
            assert!(matches!(selected, Err(SnapshotError::Extent)));
        } else if decoded > 4096 {
            assert!(matches!(selected, Err(SnapshotError::Structure)));
        } else {
            let selection = selected.unwrap().unwrap();
            let (claim, page) = selection.descriptor_catalog().unwrap();
            assert_eq!((claim, page.start), (u64::MAX, parent - back));
            let set = NativeShardSet::open(&selection, [77; 32]).unwrap();
            assert_eq!(set.counts(), original.counts());
            assert_eq!(set.identity().dataset, original.dataset());
        }
    }
}

fn relocate(root: &mut Value, old_parent: u64, new_parent: u64) {
    let back = &mut root.as_array_mut().unwrap()[1];
    let distance = u64::try_from(back.as_integer().unwrap().get()).unwrap();
    *back = (distance + (new_parent - old_parent)).into();
}

fn decode(bytes: &[u8]) -> Value {
    cbor::decode(bytes, cbor::Limits::DEFAULT).unwrap()
}

fn location(child: SnapshotLocation, at: u64) -> Value {
    let mut address = Vec::new();
    child.write_relative(&mut address, at).unwrap();
    decode(&address)
}

// Rebuild every ancestor of an independent inverse tree. Both candidate
// maps are sorted bijections but only one agrees with the member.
fn with_inverse(locals: [u8; 2]) -> Vec<u8> {
    let base = bytes!("set-complete");
    let original = selection(base);
    let parent = original.binding().manifest.start;
    let mut manifest = decode(original.manifest().body());
    let roots = manifest.as_array_mut().unwrap()[6].as_array_mut().unwrap();
    let address = roots[3].as_array().unwrap();
    let uint = |i: usize| u64::try_from(address[i].as_integer().unwrap().get()).unwrap();
    let old = SnapshotLocation::from_parent(
        parent,
        address[0].as_bytes().unwrap().try_into().unwrap(),
        uint(1),
        uint(2),
        uint(3),
    )
    .unwrap();
    let page = reader(base).read_block(old, SnapshotRole::Block).unwrap();
    let mut directory = decode(page.body());
    let mut writer = SnapshotWriter::new(base.to_vec(), base.len() as u64, 4096).unwrap();
    let inverse = writer
        .append_block(&[0x83, 3, 0, 0x82, 0x82, 0, locals[0], 0x82, 1, locals[1]])
        .unwrap();
    let members = directory.as_array_mut().unwrap()[2].as_array_mut().unwrap();
    for (index, entry) in members.iter_mut().enumerate() {
        let target = entry.as_array_mut().unwrap()[2].as_array_mut().unwrap();
        let map = target[6].as_array_mut().unwrap();
        relocate(&mut map[2], old.start, writer.position());
        if index == 1 {
            map[0] = 3_u64.into();
            map.push(location(inverse, writer.position()));
        }
    }
    let updated = writer.append_block(&cbor::encode(&directory)).unwrap();
    for root in &mut roots[1..3] {
        relocate(root, parent, writer.position());
    }
    roots[3] = location(updated, writer.position());
    let manifest = writer.append_block(&cbor::encode(&manifest)).unwrap();
    writer
        .publish(&[SnapshotOffer {
            binding: SnapshotBinding {
                manifest,
                ..original.binding()
            },
            dataset: original.dataset(),
            position: (0, 1),
        }])
        .unwrap()
        .0
}

#[test]
fn verified_shards_preserve_global_terms_and_reject_uncovered_partitions() {
    use purrdf_gts::v2::snapshot::{
        DescriptorInspection, DescriptorInvocation, DescriptorOutcome, DescriptorQuery, PageFamily,
        PageFilter, PageKey, PageRequest, QueryClass,
    };
    let source = visible_snapshot_projection(
        bytes!("source"),
        "9d48e70edd10babe11cd8a421fa810f636236aeb6a2a1f67bbf51b5dc8716d65",
    );
    let left = visible_snapshot_projection(
        bytes!("left-source"),
        "d70ee6755269e5085541181c6ef91db4bac677f16156598818cdff6694a6c0af",
    );
    let right = visible_snapshot_projection(
        bytes!("right-source"),
        "fa5165950af4f1e14a18483765b6f40658e6be308135619164d0b9b83e1c072e",
    );
    let a = selection(bytes!("left"));
    let b = selection(bytes!("right"));
    let mut inputs = [
        ShardInput {
            source: &left,
            selected: &a,
            upper: ShardBound::Key([1, 7, 12, 5]),
            blank_map: &[(0, 0)],
        },
        ShardInput {
            source: &right,
            selected: &b,
            upper: ShardBound::End,
            blank_map: &[(0, 1), (1, 0)],
        },
    ];
    let mut stream = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let loc = stream
        .write_shard_set(&source, QuadOrder::Spog, &inputs, NativePacking::default())
        .unwrap();
    let offset = stream.position();
    let catalog = SnapshotWriter::new(stream.into_inner(), offset, 4096).unwrap();
    let (wire, _pin) = catalog
        .publish(&[SnapshotOffer {
            binding: SnapshotBinding {
                state: *source.state(),
                variant: source.variant(),
                manifest: loc,
                authority: None,
            },
            dataset: *source.dataset_digest(),
            position: (0, 1),
        }])
        .unwrap();
    assert_eq!(wire.as_slice(), bytes!("set-complete"));
    let mut split = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let layout = split
        .write_shard_set_with_pages(
            &source,
            QuadOrder::Spog,
            &inputs,
            NativePacking {
                page_records: 1,
                ..NativePacking::default()
            },
            &[PageRequest {
                family: PageFamily::Domains(0, 7),
                required: false,
            }],
        )
        .unwrap();
    let split = split.publish(&[offer(&source, layout)]).unwrap().0;
    inputs[1].blank_map = &[(0, 0), (1, 1)];
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let before_members = writer.position();
    assert!(matches!(
        writer.write_shard_set(&source, QuadOrder::Spog, &inputs, NativePacking::default()),
        Err(SnapshotError::Selector)
    ));
    assert_eq!(writer.position(), before_members);
    let source_member = |m: &ShardMember| -> Result<_, SnapshotError> {
        let (data, src) = if m.state == *left.state() {
            (bytes!("left"), &left)
        } else {
            (bytes!("right"), &right)
        };
        let (n, range) = object(data);
        Ok(Some((n, range, src)))
    };
    for (locals, agrees) in [([1, 0], true), ([0, 1], false)] {
        let wire = with_inverse(locals);
        let mut io = reader(&wire);
        let admission = set(&mut io)
            .reconstruct(&mut io, &source, source_member)
            .unwrap();
        assert_eq!(admission.is_some(), agrees);
    }
    let mut io = reader(bytes!("set-complete"));
    let valid = set(&mut io);
    let certified = valid
        .reconstruct(&mut io, &source, source_member)
        .unwrap()
        .unwrap();
    let mut wrong_io = reader(bytes!("set-wrong-blank"));
    let wrong = set(&mut wrong_io);
    assert!(
        wrong
            .reconstruct(&mut wrong_io, &source, source_member)
            .unwrap()
            .is_none()
    );
    let pattern = NativePattern {
        slots: [NonZeroU64::new(1), NonZeroU64::new(7), None],
        graph: NativeGraphScope::Any,
    };
    let both = |m: &ShardMember| {
        Ok(Some(object(if m.state == *left.state() {
            bytes!("left")
        } else {
            bytes!("right")
        })))
    };
    let withheld = |m: &ShardMember| Ok((m.state == *left.state()).then(|| object(bytes!("left"))));
    assert!(matches!(
        wrong.scan(
            &mut wrong_io,
            &certified,
            pattern,
            QuadOrder::Spog,
            10,
            withheld
        ),
        Err(SnapshotError::Selector)
    ));
    for (missing, want) in [
        (false, NativeAnswerGrade::Exact),
        (true, NativeAnswerGrade::Incomplete),
    ] {
        let result = valid
            .scan(&mut io, &certified, pattern, QuadOrder::Spog, 10, |m| {
                if missing { withheld(m) } else { both(m) }
            })
            .unwrap();
        assert_eq!(result.grade, want);
        assert_eq!(
            result.rows,
            [[1, 7, 10, 0], [1, 7, 12, 5]][..if missing { 1 } else { 2 }]
        );
        assert_eq!(result.missing.len(), usize::from(missing));
        let scoped = NativePattern {
            graph: NativeGraphScope::Named(NonZeroU64::new(3).unwrap()),
            ..pattern
        };
        let absent = valid
            .scan(&mut io, &certified, scoped, QuadOrder::Spog, 10, |m| {
                if missing { withheld(m) } else { both(m) }
            })
            .unwrap();
        assert_eq!(absent.rows, [] as [[u64; 4]; 0]);
        assert_eq!(
            absent.grade,
            if missing {
                NativeAnswerGrade::Incomplete
            } else {
                NativeAnswerGrade::Absent
            }
        );
    }
    for capacity in [false, true] {
        let result = valid
            .scan(&mut io, &certified, pattern, QuadOrder::Spog, 10, |m| {
                if m.state == *left.state() {
                    both(m)
                } else if capacity {
                    Err(SnapshotError::Capacity)
                } else {
                    Err(SnapshotError::Withheld)
                }
            })
            .unwrap();
        assert_eq!(result.grade, NativeAnswerGrade::Incomplete);
        assert_eq!(result.rows, [[1, 7, 10, 0]]);
        assert_eq!(result.missing.len(), 1);
        assert_eq!(result.missing[0].publication, Some(b.publication()));
        assert_eq!(result.missing[0].capacity, capacity);
    }
    assert!(matches!(
        valid.scan(&mut io, &certified, pattern, QuadOrder::Spog, 10, |m| {
            if m.state == *left.state() {
                both(m)
            } else {
                Err(SnapshotError::Identity)
            }
        }),
        Err(SnapshotError::Identity)
    ));
    let dictionary = valid.dictionary(&certified).unwrap();
    let term = [0x82, 3, 0x41, 0];
    let rank = dictionary.lookup_term(&mut io, &term).unwrap();
    assert_eq!(rank.grade, NativeAnswerGrade::Exact);
    let id = NonZeroU64::new(rank.rows[0]).unwrap();
    assert_eq!(
        dictionary
            .resolve_term(&mut io, id, term.len())
            .unwrap()
            .rows,
        [term]
    );
    let blank = NativePattern {
        slots: [None, None, Some(id)],
        ..NativePattern::default()
    };
    let shared = valid
        .scan(&mut io, &certified, blank, QuadOrder::Ospg, 10, both)
        .unwrap();
    assert_eq!(shared.rows, [[1, 7, 10, 0], [2, 7, 10, 0]]);
    // The right member uses local blank 1 for global blank 0. The second
    // [0, 1] leaf is the inverse. A nested triple needs that same leaf.
    let log = Requests::default();
    let export = purrdf_gts::v2::snapshot::HttpObject::new(&split, "public");
    let cold = |deny| page_transport(&export, &log, deny);
    let mut all = cold(None);
    let paged = set(&mut all);
    let selected = selection(&split);
    let domains = selected
        .certify_pages(&mut all, &source, PageFamily::Domains(0, 7))
        .unwrap()
        .unwrap();
    assert!(domains.scope().covers(
        selected.binding(),
        selected.dataset(),
        1,
        domains.entry().descriptor
    ));
    assert!(!domains.scope().covers(
        selected.binding(),
        selected.dataset(),
        2,
        domains.entry().descriptor
    ));
    let proof = paged
        .reconstruct(&mut all, &source, source_member)
        .unwrap()
        .unwrap();
    let leaves: Vec<_> = log
        .borrow()
        .iter()
        .filter_map(|&(at, len)| {
            let frame = &split[at as usize..at as usize + len];
            frame
                .windows(9)
                .any(|w| w == [0x82, 2, 0x83, 3, 0, 0x81, 0x82, 0, 1])
                .then_some(at)
        })
        .collect();
    let [forward, inverse] = leaves[..] else {
        panic!("expected both trees");
    };
    assert!(matches!(
        paged.reconstruct(&mut cold(Some(inverse)), &source, source_member),
        Err(SnapshotError::Withheld)
    ));
    let nested = NativePattern {
        slots: [None, None, NonZeroU64::new(12)],
        ..blank
    };
    for (probe, expected) in [
        (blank, shared.rows.as_slice()),
        (nested, &[[1, 7, 12, 5]][..]),
    ] {
        log.borrow_mut().clear();
        let exact = paged
            .scan(
                &mut cold(Some(forward)),
                &proof,
                probe,
                QuadOrder::Ospg,
                10,
                both,
            )
            .unwrap();
        assert_eq!(exact.grade, NativeAnswerGrade::Exact);
        assert_eq!(exact.rows, expected);
        assert!(!log.borrow().iter().any(|&(at, _)| at == forward));
        let partial = paged
            .scan(
                &mut cold(Some(inverse)),
                &proof,
                probe,
                QuadOrder::Ospg,
                10,
                both,
            )
            .unwrap();
        assert_eq!(partial.grade, NativeAnswerGrade::Incomplete);
        assert_eq!(partial.rows, &expected[..expected.len() - 1]);
        assert_eq!(partial.missing.len(), 1);
        assert_eq!(partial.missing[0].block.unwrap().start, inverse);
        assert_eq!(partial.missing[0].interval.lower, inputs[0].upper);
        if probe == blank {
            // A certified object candidate cannot fill a missing member.
            let query = DescriptorQuery {
                class: QueryClass::Pattern,
                audience: 1,
                invocation: DescriptorInvocation::Accelerator(&[domains.entry()]),
            };
            let decision = selected
                .judge_descriptors(
                    &mut cold(None),
                    &partial,
                    query,
                    |io, _, root| {
                        let candidates = domains.scan(io, root, PageFilter::Domain(2, 10), 1)?;
                        assert_eq!(candidates[0].key, PageKey::Domain(2, 10));
                        Ok(DescriptorInspection::Candidates(domains.scope()))
                    },
                    |_, effect| {
                        assert_eq!(
                            effect,
                            purrdf_gts::v2::snapshot::DescriptorEffect::Candidates
                        );
                    },
                )
                .unwrap();
            assert_eq!(decision.outcome, DescriptorOutcome::Incomplete);
        }
    }
    let bytes = bytes!("set-complete");
    let mut missing_map = SnapshotReader::new(
        bytes.len() as u64,
        BOUNDS,
        |start: u64, target: &mut [u8]| {
            if start == 528 {
                return Ok(None);
            }
            let offset = usize::try_from(start).unwrap();
            target.copy_from_slice(&bytes[offset..offset + target.len()]);
            Ok(Some(target.len()))
        },
    );
    let partial = valid
        .scan(
            &mut missing_map,
            &certified,
            blank,
            QuadOrder::Ospg,
            10,
            both,
        )
        .unwrap();
    assert_eq!(partial.grade, NativeAnswerGrade::Incomplete);
    assert_eq!(partial.rows, [[1, 7, 10, 0]]);
    assert_eq!(partial.missing[0].block.unwrap().start, 528);
    let inventory = dictionary.graph_inventory(&mut io, None, 8).unwrap();
    assert_eq!(inventory.grade, NativeAnswerGrade::Exact);
    let empty_id = inventory
        .rows
        .iter()
        .find(|(_, count)| *count == 0)
        .unwrap()
        .0;
    let empty = NativePattern {
        graph: NativeGraphScope::Named(NonZeroU64::new(empty_id).unwrap()),
        ..NativePattern::default()
    };
    let mut member_requested = false;
    let no_members = valid
        .scan(&mut io, &certified, empty, QuadOrder::Gspo, 0, |member| {
            member_requested = true;
            both(member)
        })
        .unwrap();
    assert_eq!(no_members.grade, NativeAnswerGrade::Absent);
    assert!(!member_requested);
    use purrdf_gts::v2::snapshot::native::compound::{
        Count, Limits, Pattern, Refusal, Scan, Slot, Step, evaluate,
    };
    let term = |n| Slot::Term(NonZeroU64::new(n).unwrap());
    let shared = Slot::Variable("blank");
    let scan = |slots| Pattern {
        source: certified.into(),
        slots,
    };
    let p = scan([Slot::Variable("s"), term(7), shared, Slot::DefaultGraph]);
    let q = scan([shared, term(8), term(9), Slot::DefaultGraph]);
    let steps = [
        Step::Join(q),
        Step::Project {
            variables: &["blank"],
            distinct: false,
        },
    ];
    let limits = Limits {
        rows: 2,
        scans: 2,
        pairs: 2,
    };
    let mut read = |_, request| {
        valid
            .scan(&mut io, &certified, request, QuadOrder::Posg, 10, both)
            .map(Scan::Shards)
    };
    let joined = evaluate(p, &steps, limits, &mut read).unwrap();
    assert_eq!(joined.count(), Count::Exact(2));
    assert_eq!(joined.deciding(), Some(&[0, 1][..]));
    // Both subjects point to the same blank. Joining by subject first
    // checks two pairs and joining the result by blank checks two more.
    let ordered = [Step::Join(p), steps[0], steps[1]];
    let budget = Limits {
        pairs: 4,
        scans: 3,
        ..limits
    };
    let merged = evaluate(p, &ordered, budget, &mut read).unwrap();
    assert_eq!(merged.count(), joined.count());
    assert_eq!(merged.candidate_pairs(), 4);
    for (actual, expected) in merged.rows().iter().zip(joined.rows()) {
        assert_eq!(actual.values(), expected.values());
        assert_eq!(actual.proof(), &[0, 1, 2]);
    }
    assert!(matches!(
        evaluate(p, &ordered, Limits { pairs: 3, ..budget }, &mut read),
        Err(Refusal::Evaluation(SnapshotError::Capacity))
    ));
    for row in joined.rows() {
        assert_eq!(row.values(), &[("blank", NonZeroU64::new(10).unwrap())]);
        assert_eq!(row.proof(), &[0, 1]);
    }
    // Two different subjects share a global blank. Their identical inner
    // pattern fits one consultation, even when the deciding member is missing.
    for step in [Step::Bind(q), Step::Exists(q)] {
        let rows = evaluate(p, &[step, steps[1]], limits, &mut read).unwrap();
        assert_eq!(rows.count(), joined.count());
        assert_eq!(rows.deciding(), joined.deciding());
        for (actual, expected) in rows.rows().iter().zip(joined.rows()) {
            assert_eq!(actual.values(), expected.values());
            assert_eq!(actual.proof(), expected.proof());
        }
    }
    let mut incomplete = |step, request| {
        if !matches!(step, 1 | 3) {
            read(step, request)
        } else {
            valid
                .scan(
                    &mut reader(bytes!("set-complete")),
                    &certified,
                    request,
                    QuadOrder::Posg,
                    10,
                    withheld,
                )
                .map(Scan::Shards)
        }
    };
    // An incomplete right run supplies one witness. Skipping a rank
    // cannot prove absence of the missing member's other subject.
    let observed = evaluate(p, &[Step::Join(p)], limits, &mut incomplete).unwrap();
    assert_eq!(observed.count(), Count::LowerBound(1));
    assert_eq!(observed.ask(), Some((true, &[0, 1][..])));
    assert_eq!(observed.candidate_pairs(), 1);
    assert!(observed.deciding().is_none());
    let uncertain = [Step::NotExists(q), Step::Bind(q)];
    let pending = evaluate(p, &uncertain, limits, &mut incomplete).unwrap();
    assert_eq!(pending.count(), Count::LowerBound(0));
    assert_eq!(pending.ask(), None);
    assert_eq!(pending.undecided().len(), 2);
    for outer in pending.undecided() {
        assert_eq!(outer.proof(), &[0, 1]);
    }
    let absent = scan([shared, term(8), term(9), term(empty_id)]);
    let decided = evaluate(
        p,
        &[Step::NotExists(q), Step::Join(absent)],
        Limits { scans: 3, ..limits },
        &mut incomplete,
    )
    .unwrap();
    assert_eq!(decided.count(), Count::Exact(0));
    assert_eq!(decided.deciding(), Some(&[2][..]));
    assert!(decided.undecided().is_empty());
    // One undecided subject survives the first filter. The other joins
    // twice and both products need the missing member at the last filter.
    let other = scan([Slot::Variable("other"), term(7), shared, Slot::DefaultGraph]);
    let filters = [Step::Exists(p), Step::Join(other), Step::NotExists(q)];
    let capacity = Limits { scans: 5, ..limits };
    assert!(matches!(
        evaluate(p, &filters, capacity, &mut incomplete),
        Err(Refusal::Evaluation(SnapshotError::Capacity))
    ));
    let full = evaluate(
        p,
        &filters,
        Limits {
            rows: 3,
            ..capacity
        },
        incomplete,
    )
    .unwrap();
    assert_eq!(full.undecided().len(), 3);
    assert_eq!(full.count(), Count::LowerBound(0));
    for bound in [
        Limits { rows: 1, ..limits },
        Limits { scans: 1, ..limits },
        Limits { pairs: 1, ..limits },
    ] {
        assert!(matches!(
            evaluate(p, &steps, bound, &mut read),
            Err(Refusal::Evaluation(SnapshotError::Capacity))
        ));
    }
    let mut invalid = p;
    invalid.slots[0] = Slot::DefaultGraph;
    assert!(matches!(
        evaluate(invalid, &steps, limits, &mut read),
        Err(Refusal::Evaluation(SnapshotError::Structure))
    ));
    // The split layout certifies the same projection under a different manifest.
    let split_q = Pattern {
        source: proof.into(),
        ..q
    };
    assert!(matches!(
        evaluate(p, &[Step::Join(split_q)], limits, &mut read),
        Err(Refusal::Failed(1, SnapshotError::Selector))
    ));
    let mixed = evaluate(p, &[Step::Join(split_q)], limits, |step, request| {
        if step == 0 {
            read(step, request)
        } else {
            paged
                .scan(&mut cold(None), &proof, request, QuadOrder::Posg, 10, both)
                .map(Scan::Shards)
        }
    })
    .unwrap();
    assert_eq!(mixed.count(), Count::Exact(2));
    let stale = valid.scan(&mut io, &certified, pattern, QuadOrder::Spog, 10, |m| {
        Ok(Some(object(if m.state == *left.state() {
            bytes!("left")
        } else {
            include_bytes!("fixtures/v2/P10/snapshot-shards/stale.bin").as_slice()
        })))
    });
    assert!(matches!(stale, Err(SnapshotError::Identity)));
    for file in [
        include_bytes!("fixtures/v2/P10/snapshot-shards/set-gap.bin").as_slice(),
        include_bytes!("fixtures/v2/P10/snapshot-shards/set-overlap.bin").as_slice(),
    ] {
        let mut src = reader(file);
        let invalid = set(&mut src);
        assert!(matches!(
            invalid.inventory(&mut src, pattern),
            Err(SnapshotError::Structure)
        ));
    }
}

fn scalar_point_source() -> SnapshotProjection {
    use purrdf_gts::v2::{Line, Term};
    let mut fold = RdfFold::default();
    let [g1, g2, p, o] = ["g1", "g2", "p", "o"].map(|s| {
        fold.intern_term(Term::Iri(format!("https://example.org/{s}").into()))
            .unwrap()
    });
    for i in 0..2048 {
        let subject = fold
            .intern_term(Term::Iri(format!("https://example.org/s{i:04}").into()))
            .unwrap();
        fold.add_line(Line::Quad(
            [subject, p, o],
            Some(if i % 2 == 0 { g1 } else { g2 }),
        ))
        .unwrap();
    }
    let unrelated = fold
        .intern_term(Term::Blank {
            segment: 0,
            label: b"other".as_slice().into(),
        })
        .unwrap();
    fold.add_line(Line::Quad([unrelated, p, o], Some(g1)))
        .unwrap();
    project_fold(&fold)
}

fn project_fold(fold: &RdfFold) -> SnapshotProjection {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(fold).unwrap();
    let state = writer.add_commit().unwrap();
    let wire = writer.into_inner();
    let ReadGraph::Second(graph) = read(&wire, ReadCapacity::default()).unwrap() else {
        panic!("expected native source");
    };
    graph
        .snapshot_projection(
            state,
            ProjectionVariant::Visible,
            Limit::new(1 << 24),
            &mut LabellingCapacity::new(1 << 24, 1 << 26),
        )
        .unwrap()
}

#[test]
fn empty_member_graphs_require_global_graph_membership_after_rank_translation() {
    use purrdf_gts::v2::{Line, Term};
    for blank in [false, true] {
        let project = |root: bool, declare: bool| {
            let mut fold = RdfFold::default();
            let [a, p, s] = ["urn:a", "urn:p", "urn:s"]
                .map(|iri| fold.intern_term(Term::Iri(iri.into())).unwrap());
            let graph = fold
                .intern_term(if blank {
                    Term::Blank {
                        segment: 0,
                        label: b"g".as_slice().into(),
                    }
                } else {
                    Term::Iri("urn:z".into())
                })
                .unwrap();
            fold.add_line(Line::Quad([s, p, graph], None)).unwrap();
            if root {
                fold.add_line(Line::EmptyGraph(a)).unwrap();
            }
            if declare {
                fold.add_line(Line::EmptyGraph(graph)).unwrap();
            }
            project_fold(&fold)
        };
        let local = project(false, true);
        let packing = NativePacking::default();
        let (bytes, _) = local.standalone(packing, &[], 1 << 20, 4096).unwrap();
        let pin = selection(&bytes);
        let members = [ShardInput {
            selected: &pin,
            source: &local,
            upper: ShardBound::End,
            blank_map: if blank { &[(0, 0)] } else { &[] },
        }];
        let publish = |global: &SnapshotProjection| {
            global.standalone_shards(&members, packing, &[], 1 << 20, 4096)
        };
        let restricted = project(true, false);
        assert!(matches!(publish(&restricted), Err(SnapshotError::Selector)));
        let global = project(true, true);
        let (wire, _) = publish(&global).unwrap();
        let certify = |object: &[u8], root: &SnapshotProjection| {
            let mut io = reader(object);
            let mut consulted = false;
            let proof = set(&mut io)
                .reconstruct(&mut io, root, |member| {
                    consulted = true;
                    assert_eq!(member.publication, pin.publication());
                    Ok(Some((bytes.len() as u64, ranges(&bytes), &local)))
                })
                .unwrap();
            assert!(consulted);
            proof.is_some()
        };
        assert!(certify(&wire, &global));

        // Retain the same member and blank map, but bind the root to the
        // independently valid projection excluding the member's empty graph.
        let plain = project(false, false);
        let plain_pin = selection(&plain.standalone(packing, &[], 1 << 20, 4096).unwrap().0);
        let input = ShardInput {
            selected: &plain_pin,
            source: &plain,
            upper: ShardBound::End,
            blank_map: members[0].blank_map,
        };
        let clean = restricted
            .standalone_shards(&[input], packing, &[], 1 << 20, 4096)
            .unwrap()
            .0;
        let approved = selection(&clean);
        let original = selection(&wire);
        let mut manifest = decode(approved.manifest().body());
        let roots = manifest.as_array_mut().unwrap()[6].as_array_mut().unwrap();
        let start = wire.len() as u64;
        let image = [wire, clean].concat();
        let offset = image.len() as u64;
        let mut writer = SnapshotWriter::new(image, offset, 4096).unwrap();
        for root in &mut roots[1..3] {
            relocate(
                root,
                start + approved.binding().manifest.start,
                writer.position(),
            );
        }
        roots[3] = decode(original.manifest().body()).as_array().unwrap()[6]
            .as_array()
            .unwrap()[3]
            .clone();
        relocate(
            &mut roots[3],
            original.binding().manifest.start,
            writer.position(),
        );
        let layout = writer.append_block(&cbor::encode(&manifest)).unwrap();
        let mixed = writer.publish(&[offer(&restricted, layout)]).unwrap().0;
        assert!(!certify(&mixed, &restricted));
    }
}

type Requests = std::cell::RefCell<Vec<(u64, usize)>>;

fn traced<'a>(
    bytes: &'a [u8],
    log: &'a Requests,
    deny: Option<u64>,
) -> impl SnapshotRangeInput + 'a {
    move |at: u64, dest: &mut [u8]| {
        log.borrow_mut().push((at, dest.len()));
        if Some(at) == deny {
            return Ok(None);
        }
        let start = usize::try_from(at).unwrap();
        dest.copy_from_slice(&bytes[start..start + dest.len()]);
        Ok(Some(dest.len()))
    }
}

fn offer(projection: &SnapshotProjection, manifest: SnapshotLocation) -> SnapshotOffer {
    SnapshotOffer {
        binding: SnapshotBinding {
            state: *projection.state(),
            variant: projection.variant(),
            manifest,
            authority: None,
        },
        dataset: *projection.dataset_digest(),
        position: (0, 1),
    }
}

#[test]
fn scalar_point_shard_scans_need_only_their_deciding_dictionary_and_quad_pages() {
    use purrdf_gts::v2::snapshot::native::NativeTermKey;
    let projection = scalar_point_source();
    let packing = NativePacking {
        page_records: 16,
        target_bytes: 4096,
        fanout: 8,
        inline: false,
    };
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let manifest = writer
        .write_native_layout(&projection, packing, &[])
        .unwrap();
    let (member, _) = writer.publish(&[offer(&projection, manifest)]).unwrap();
    let selected = selection(&member);
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let manifest = writer
        .write_shard_set(
            &projection,
            QuadOrder::Spog,
            &[ShardInput {
                source: &projection,
                selected: &selected,
                upper: ShardBound::End,
                blank_map: &[(0, 0)],
            }],
            packing,
        )
        .unwrap();
    let (wire, _) = writer.publish(&[offer(&projection, manifest)]).unwrap();

    let member_log = Requests::default();
    let set_log = Requests::default();
    let mut setup = SnapshotReader::new(wire.len() as u64, BOUNDS, traced(&wire, &set_log, None));
    let shard_set = set(&mut setup);
    let certified = shard_set
        .reconstruct(&mut setup, &projection, |_| {
            Ok(Some((
                member.len() as u64,
                traced(&member, &member_log, None),
                &projection,
            )))
        })
        .unwrap()
        .unwrap();
    // Identify actual frames visited in independent reconstruction by their decoded data.
    // Adjacent IRIs distinguish the unrelated dictionary leaf from a directory fence.
    let contains = |bytes: &[u8], key: &[u8]| bytes.windows(key.len()).any(|w| w == key);
    let unrelated = member_log
        .borrow()
        .iter()
        .find_map(|&(at, n)| {
            let page = &member[at as usize..at as usize + n];
            (contains(page, b"/s1701") && contains(page, b"/s1702")).then_some(at)
        })
        .unwrap();
    let blank_map = set_log
        .borrow()
        .iter()
        .find_map(|&(at, n)| {
            let page = &wire[at as usize..at as usize + n];
            contains(page, &[0x82, 2, 0x83, 3, 0, 0x81, 0x82, 0, 0]).then_some(at)
        })
        .unwrap();
    let terms = shard_set.dictionary(&certified).unwrap();
    let [subject, predicate, object, g1, g2] = ["s0000", "p", "o", "g1", "g2"].map(|s| {
        let iri = format!("https://example.org/{s}");
        let answer = terms
            .term_rank(&mut setup, NativeTermKey::Iri(&iri))
            .unwrap();
        NonZeroU64::new(answer.rows[0]).unwrap()
    });

    // The budget includes the independent member bootstrap and all set and member pages.
    let scan = |graph, deny: Option<u64>| {
        member_log.borrow_mut().clear();
        set_log.borrow_mut().clear();
        let mut cold = SnapshotReader::new(
            wire.len() as u64,
            SnapshotBounds {
                requests: 32,
                ..BOUNDS
            },
            traced(&wire, &set_log, Some(blank_map)),
        );
        let answer = shard_set
            .scan(
                &mut cold,
                &certified,
                NativePattern {
                    slots: [Some(subject), Some(predicate), Some(object)],
                    graph: NativeGraphScope::Named(graph),
                },
                QuadOrder::Spog,
                1,
                |_| {
                    Ok(Some((
                        member.len() as u64,
                        traced(&member, &member_log, deny),
                    )))
                },
            )
            .unwrap();
        let requests = cold.traffic().requests;
        assert_eq!(
            requests as usize,
            member_log.borrow().len() + set_log.borrow().len()
        );
        for log in [&member_log, &set_log] {
            let mut unique = log.borrow().clone();
            unique.sort_unstable();
            unique.dedup();
            assert_eq!(
                unique.len(),
                log.borrow().len(),
                "each deciding range is requested once"
            );
        }
        assert!(!set_log.borrow().iter().any(|&(at, _)| at == blank_map));
        answer
    };

    let hit = scan(g1, Some(unrelated));
    assert_eq!(hit.grade, NativeAnswerGrade::Exact);
    assert_eq!(
        hit.rows,
        [[subject.get(), predicate.get(), object.get(), g1.get()]]
    );
    assert!(!member_log.borrow().iter().any(|&(at, _)| at == unrelated));
    let deciding = member_log.borrow().last().unwrap().0;
    let absent = scan(g2, Some(unrelated));
    assert_eq!(absent.grade, NativeAnswerGrade::Absent);
    assert_eq!(absent.rows, [] as [[u64; 4]; 0]);
    for graph in [g1, g2] {
        let partial = scan(graph, Some(deciding));
        assert_eq!(partial.grade, NativeAnswerGrade::Incomplete);
        assert_eq!(partial.rows, [] as [[u64; 4]; 0]);
        assert_eq!(partial.missing.len(), 1);
        assert_eq!(partial.missing[0].block.unwrap().start, deciding);
    }
}

#[test]
fn streamed_shard_inventory_preserves_all_partition_fences_across_directory_levels() {
    let data = scalar_point_source();
    let empty = project_fold(&RdfFold::default());
    let member = |projection: &SnapshotProjection| {
        let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
        let layout = writer
            .write_native_layout(projection, NativePacking::default(), &[])
            .unwrap();
        let wire = writer.publish(&[offer(projection, layout)]).unwrap().0;
        selection(&wire)
    };
    let empty_member = member(&empty);
    let data_member = member(&data);
    let mut members: Vec<_> = (1..=512)
        .map(|n| ShardInput {
            source: &empty,
            selected: &empty_member,
            blank_map: &[],
            upper: ShardBound::Key([1, 1, n, 0]),
        })
        .collect();
    members.push(ShardInput {
        source: &data,
        selected: &data_member,
        blank_map: &[(0, 0)],
        upper: ShardBound::End,
    });
    let packing = NativePacking {
        page_records: 4,
        fanout: 4,
        inline: false,
        target_bytes: 4096,
    };
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let layout = writer
        .write_shard_set(&data, QuadOrder::Spog, &members, packing)
        .unwrap();
    let wire = writer.publish(&[offer(&data, layout)]).unwrap().0;
    let mut io = reader(&wire);
    let published = set(&mut io);
    let full = published
        .inventory(&mut io, NativePattern::default())
        .unwrap();
    assert_eq!(full.members.len(), members.len());
    let mut lower = ShardBound::First;
    for (found, input) in full.members.into_iter().zip(&members) {
        assert_eq!(found.interval.lower, lower);
        assert_eq!(found.interval.upper, input.upper);
        assert_eq!(found.publication, input.selected.publication());
        lower = input.upper;
    }
    let point = NativePattern {
        slots: [NonZeroU64::new(1), NonZeroU64::new(1), NonZeroU64::new(500)],
        graph: NativeGraphScope::Default,
    };
    let mut cold = reader(&wire);
    let found = published.inventory(&mut cold, point).unwrap();
    assert_eq!(found.members.len(), 1);
    assert_eq!(
        found.members[0].interval.lower,
        ShardBound::Key([1, 1, 500, 0])
    );
    assert_eq!(cold.traffic().requests, 5);
}

fn page_source() -> SnapshotProjection {
    use purrdf_gts::v2::{Line, Term};
    use purrdf_iri::vocab::rdfs;
    use purrdf_xsd::datatype::{XSD_INTEGER, XSD_STRING};
    let mut fold = RdfFold::default();
    let [label, a, b, c, p, q, number, string] = [
        rdfs::LABEL,
        "urn:a",
        "urn:b",
        "urn:c",
        "urn:p",
        "urn:q",
        XSD_INTEGER,
        XSD_STRING,
    ]
    .map(|iri| fold.intern_term(Term::Iri(iri.into())).unwrap());
    let [alias, seven, yak] =
        [("07", number), ("7", number), ("Yak", string)].map(|(lexical, datatype)| {
            fold.intern_term(Term::Typed {
                lexical: lexical.into(),
                datatype,
            })
            .unwrap()
        });
    for row in [
        [a, label, yak],
        [a, p, b],
        [a, q, seven],
        [b, label, yak],
        [b, p, a],
        [b, p, c],
        [b, q, alias],
    ] {
        fold.add_line(Line::Quad(row, None)).unwrap();
    }
    project_fold(&fold)
}

fn page_publication(projection: &SnapshotProjection, required: bool) -> Vec<u8> {
    use purrdf_gts::v2::snapshot::{PageFamily as F, PageRequest};
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let requests = [
        F::Labels,
        F::Tokens,
        F::Statistics(0, 5, 2),
        F::Domains(0, 5),
        F::Values(0, 6, 3),
        F::Paths(0, 5),
    ]
    .map(|family| PageRequest { family, required });
    let loc = writer
        .write_native_with_pages(
            projection,
            NativePacking {
                page_records: 1,
                ..NativePacking::default()
            },
            &[],
            &requests,
        )
        .unwrap();
    writer.publish(&[offer(projection, loc)]).unwrap().0
}

#[test]
fn paged_descriptors_match_the_complete_supplier_prefix_and_keep_value_residuals() {
    use purrdf_gts::v2::snapshot::{PageFamily as F, PageFilter as Filter, PageKey};
    let source = page_source();
    let wire = page_publication(&source, false);
    let frozen = include_bytes!("fixtures/v2/P10/paged-descriptors.bin");
    let selection = selection(&wire);
    let (mask, catalog) = selection.descriptor_catalog().unwrap();
    assert_eq!(mask, 0);
    // The standalone segment commits immediately after the catalog.
    // The native publication follows it with the selected core layout.
    let end = usize::try_from(catalog.start + catalog.encoded).unwrap();
    let (blocks, suffix) = frozen.split_at(end);
    let commit = purrdf_gts::v2::Item::first(suffix).unwrap().unwrap();
    assert_eq!(commit.bytes(), suffix);
    assert_eq!(
        commit
            .frame()
            .unwrap()
            .unwrap()
            .field(purrdf_gts::v2::FrameField::FrameType),
        &[14]
    );
    let ReadGraph::Second(graph) = read(frozen, ReadCapacity::default()).unwrap() else {
        panic!("expected the registry 3 descriptor segment");
    };
    graph.require_current_registry().unwrap();
    assert_eq!(graph.frame_failures.len(), 0);
    assert_eq!(
        wire[..end].iter().zip(blocks).position(|(a, b)| a != b),
        None
    );
    let mut input = reader(&wire);
    let mut check = |family, filter| {
        let proof = selection
            .certify_pages(&mut input, &source, family)
            .unwrap()
            .unwrap();
        let root = proof.entry().descriptor.read_payload(&mut input).unwrap();
        proof
            .scan(&mut input, &root, filter, 8)
            .unwrap()
            .into_iter()
            .map(|r| r.key)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        check(F::Labels, Filter::Prefix("ya")),
        [
            PageKey::Text("yak".into(), 2),
            PageKey::Text("yak".into(), 3)
        ]
    );
    assert_eq!(
        check(F::Statistics(0, 5, 2), Filter::All),
        [
            PageKey::Totals(3, 2, 3),
            PageKey::Frequency(2, 1),
            PageKey::Frequency(3, 1),
            PageKey::Predicates(vec![1, 5, 6], 2)
        ]
    );
    assert_eq!(
        check(F::Domains(0, 5), Filter::Domain(2, 6)),
        [] as [PageKey; 0]
    );
    let mut key = [0; 17];
    key[0] = 3;
    key[8] = 1;
    key[16] = 7;
    assert_eq!(
        check(F::Values(0, 6, 3), Filter::Values(key, key)),
        [PageKey::Value([0; 17], 3, 7), PageKey::Value(key, 2, 8)]
    );
    let proof = selection
        .certify_pages(&mut input, &source, F::Paths(0, 5))
        .unwrap()
        .unwrap();
    let root = proof.entry().descriptor.read_payload(&mut input).unwrap();
    for (from, to, expected) in [
        (2, 2, true),
        (4, 4, false),
        (2, 4, true),
        (4, 2, false),
        (2, 6, false),
    ] {
        assert_eq!(
            proof
                .positive_path_candidate(&mut input, &root, from, to, 5)
                .unwrap(),
            expected
        );
    }
    assert!(matches!(
        proof.positive_path_candidate(&mut input, &root, 4, 2, 4),
        Err(SnapshotError::DescriptorCapacity(_))
    ));
}

fn page_transport<'a>(
    export: &'a purrdf_gts::v2::snapshot::HttpObject<'_>,
    log: &'a Requests,
    deny: Option<u64>,
) -> SnapshotReader<impl SnapshotRangeInput + 'a> {
    use purrdf_gts::v2::snapshot::{HttpRead, HttpSnapshot};
    let metadata = export.reply(
        HttpRead {
            head: true,
            ..HttpRead::default()
        },
        0,
        |audience| audience == "public",
    );
    let tag = metadata.etag.unwrap();
    HttpSnapshot::reader(
        metadata.length as u64,
        tag.as_bytes(),
        BOUNDS,
        move |request| {
            let (first, last) = (request.first, request.last);
            let length = usize::try_from(last - first + 1).unwrap();
            log.borrow_mut().push((first, length));
            let reply = export.reply(
                HttpRead {
                    range: Some(&format!("bytes={first}-{last}")),
                    if_match: Some(str::from_utf8(request.if_match).unwrap()),
                    ..HttpRead::default()
                },
                length,
                |audience| audience == "public" && deny != Some(first),
            );
            let mut fields = vec![("Content-Length", reply.length.to_string())];
            if let Some(etag) = reply.etag {
                fields.push(("ETag", etag.into()));
            }
            if let Some(range) = reply.content_range {
                fields.push(("Content-Range", range.to_string()));
            }
            Ok(http_reply::Reply {
                status: reply.status,
                fields,
                body: (reply.status == 206).then_some(reply.body),
            })
        },
    )
    .unwrap()
}

#[test]
fn split_token_coverage_obeys_each_invocation_when_the_last_leaf_is_withheld() {
    use purrdf_gts::v2::snapshot::{
        DerivationScope, DescriptorEffect, DescriptorFinding, DescriptorInspection,
        DescriptorInvocation, DescriptorLimits, DescriptorOutcome, DescriptorQuery, PageFamily,
        PageFilter, PageKey, QueryClass, SelectedSnapshot, check_derivation,
    };
    use purrdf_gts::v2::{SignatureInputs, snapshot::native::NativeManifest};
    let source = page_source();
    for required in [false, true] {
        let wire = page_publication(&source, required);
        let selection = selection(&wire);
        let manifest = NativeManifest::open(&selection).unwrap();
        let selected = SelectedSnapshot {
            scope: DerivationScope {
                history: [77; 32],
                projection: source.variant(),
                layout_revision: 1,
                families: &[0, 1, 2, 3, 4, 5],
            },
            state: *source.state(),
            manifest: selection.binding().manifest.digest,
            dataset: *source.dataset_digest(),
            quad_count: source.quad_count() as u64,
        };
        let mut full = reader(&wire);
        let rebuilt = manifest.reconstruct(&mut full, selected, &source).unwrap();
        let authority = check_derivation(
            selected,
            Some(selection.manifest().payload()),
            4096,
            None,
            &SignatureInputs::default(),
            &[],
            Some(&rebuilt),
        )
        .unwrap();
        let core = manifest
            .scan(
                &mut full,
                &authority.accepted().unwrap(),
                QuadOrder::Ospg,
                NativePattern {
                    slots: [None, None, NonZeroU64::new(9)],
                    ..NativePattern::default()
                },
                8,
            )
            .unwrap();
        assert_eq!(core.rows, [[2, 1, 9, 0], [3, 1, 9, 0]]);
        let proof = selection
            .certify_pages(&mut full, &source, PageFamily::Tokens)
            .unwrap()
            .unwrap();
        let entries = [proof.entry()];
        let root = entries[0].descriptor.read_payload(&mut full).unwrap();
        let log = Requests::default();
        let export = purrdf_gts::v2::snapshot::HttpObject::new(&wire, "public");
        let cold = |deny| page_transport(&export, &log, deny);
        let results = proof
            .scan(&mut cold(None), &root, PageFilter::Token("yak"), 2)
            .unwrap();
        assert_eq!(
            results.into_iter().map(|r| r.key).collect::<Vec<_>>(),
            [
                PageKey::Text("yak".into(), 2),
                PageKey::Text("yak".into(), 3)
            ]
        );
        assert_eq!(log.borrow().len(), 3, "one index and both deciding leaves");
        let (deciding, length) = log.borrow()[2];
        let invocation = if required {
            DescriptorInvocation::Required {
                limits: DescriptorLimits {
                    primaries: 6,
                    matches: 1,
                },
                certificate: None,
            }
        } else {
            DescriptorInvocation::Accelerator(&entries)
        };
        for mode in [DescriptorInvocation::CoreOnly, invocation] {
            log.borrow_mut().clear();
            let mut effects = Vec::new();
            let decision = selection
                .judge_descriptors(
                    &mut cold(Some(deciding)),
                    &core,
                    DescriptorQuery {
                        class: QueryClass::Text,
                        audience: 1,
                        invocation: mode,
                    },
                    |reader, _, block| {
                        proof.scan(reader, block, PageFilter::Token("yak"), 2)?;
                        Ok(DescriptorInspection::Candidates(proof.scope()))
                    },
                    |_, effect| effects.push(effect),
                )
                .unwrap();
            if matches!(mode, DescriptorInvocation::CoreOnly) {
                assert!(log.borrow().is_empty());
                assert_eq!(effects, [] as [DescriptorEffect; 0]);
                assert_eq!(decision.outcome, DescriptorOutcome::Exact);
            } else {
                let [DescriptorEffect::Finding(DescriptorFinding::Withheld(at))] =
                    effects.as_slice()
                else {
                    panic!("expected the withheld token leaf, got {effects:?}");
                };
                assert_eq!((at.start, at.encoded), (deciding, length as u64));
                assert_eq!(log.borrow().last(), Some(&(deciding, length)));
                cold(None).read_block(*at, SnapshotRole::Block).unwrap();
                assert_eq!(
                    decision.outcome,
                    if required {
                        DescriptorOutcome::Incomplete
                    } else {
                        DescriptorOutcome::Exact
                    }
                );
            }
        }
    }
}

// A valid digest on every block does not establish descriptor completeness.
#[test]
fn rebuilt_label_catalog_requires_exact_fences_classes_and_coverage() {
    use purrdf_gts::v2::snapshot::PageFamily;
    let source = page_source();
    let wire = page_publication(&source, false);
    let original = selection(&wire);
    let (_, catalog) = original.descriptor_catalog().unwrap();
    let mut input = reader(&wire);
    let primary = original
        .lookup_descriptor(&mut input, 1, 2)
        .unwrap()
        .unwrap();
    let labels = primary.descriptor.read_payload(&mut input).unwrap();
    let page = input.read_block(catalog, SnapshotRole::Block).unwrap();
    for case in ["complete", "empty", "fence", "classes", "coverage"] {
        let mut writer = SnapshotWriter::new(wire.clone(), wire.len() as u64, 4096).unwrap();
        let mut root = decode(labels.body());
        let spans = root.as_array_mut().unwrap()[4].as_array_mut().unwrap();
        if case == "empty" {
            spans.clear();
        } else {
            let child = spans[0].as_array_mut().unwrap();
            if case == "fence" {
                child[1].as_array_mut().unwrap()[1] = 4_u64.into();
            }
            relocate(
                &mut child[2],
                primary.descriptor.payload.start,
                writer.position(),
            );
        }
        let payload = writer.append_block(&cbor::encode(&root)).unwrap();
        let mut directory = decode(page.body());
        let primaries = directory.as_array_mut().unwrap()[2].as_array_mut().unwrap();
        primaries.truncate(1);
        let target = primaries[0].as_array_mut().unwrap()[1]
            .as_array_mut()
            .unwrap();
        if case == "coverage" {
            target[1] = 2_u64.into();
        }
        if case == "classes" {
            target[2].as_array_mut().unwrap()[0] = 3_u64.into();
        }
        target[3] = location(payload, writer.position());
        let updated = writer.append_block(&cbor::encode(&directory)).unwrap();
        let mut manifest = decode(original.manifest().body());
        let fields = manifest.as_array_mut().unwrap();
        for entry in fields[6].as_array_mut().unwrap() {
            let root = &mut entry.as_array_mut().unwrap()[1];
            if root.as_array().unwrap().len() == 4 {
                relocate(root, original.binding().manifest.start, writer.position());
            }
        }
        fields[7].as_array_mut().unwrap()[1] = location(updated, writer.position());
        let manifest = writer.append_block(&cbor::encode(&manifest)).unwrap();
        let (file, _) = writer.publish(&[offer(&source, manifest)]).unwrap();
        let result =
            selection(&file).certify_pages(&mut reader(&file), &source, PageFamily::Labels);
        match case {
            "complete" => assert!(result.unwrap().is_some()),
            "empty" => assert!(result.unwrap().is_none()),
            _ => assert!(
                matches!(result, Err(SnapshotError::Structure)),
                "expected a structural refusal for {case}"
            ),
        }
    }
}
