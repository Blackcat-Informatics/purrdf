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
    BootstrapRead, ProjectionVariant, SnapshotBounds, SnapshotError, SnapshotProjection,
    SnapshotRangeInput, SnapshotReader,
};
use purrdf_gts::v2::snapshot::{SnapshotBinding, SnapshotOffer, SnapshotSelection, SnapshotWriter};
use purrdf_gts::v2::{RdfFold, ReadCapacity, ReadGraph, SegmentWriter, read};
use std::io;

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
    use purrdf_lex::cbor::{self, Value};

    let base = bytes!("set-complete");
    let original = selection(base);
    for (back, encoded, decoded) in [(32_u64, 32_u64, 16_u64), (31, 32, 16), (32, 32, 4097)] {
        let mut writer = SnapshotWriter::new(base.to_vec(), base.len() as u64, 4096).unwrap();
        let parent = writer.position();
        let mut body = cbor::decode(original.manifest().body(), cbor::Limits::DEFAULT).unwrap();
        let fields = body.as_array_mut().unwrap();
        // Preserve the three old roots when appending the new manifest.
        for root in &mut fields[6].as_array_mut().unwrap()[1..] {
            let distance = &mut root.as_array_mut().unwrap()[1];
            let old = u64::try_from(distance.as_integer().unwrap().get()).unwrap();
            *distance = (old + (parent - original.binding().manifest.start)).into();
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

#[test]
fn verified_shards_preserve_global_terms_and_reject_uncovered_partitions() {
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
    let p = NativePattern {
        slots: [None, NonZeroU64::new(7), None],
        graph: NativeGraphScope::Default,
    };
    let q = NativePattern {
        slots: [None, NonZeroU64::new(8), NonZeroU64::new(9)],
        graph: NativeGraphScope::Default,
    };
    let first = valid
        .scan(&mut io, &certified, p, QuadOrder::Posg, 10, both)
        .unwrap();
    let second = valid
        .scan(&mut io, &certified, q, QuadOrder::Posg, 10, both)
        .unwrap();
    assert_eq!(
        (first.grade, second.grade),
        (NativeAnswerGrade::Exact, NativeAnswerGrade::Exact)
    );
    let projected: Vec<_> = first
        .rows
        .iter()
        .flat_map(|left| {
            second
                .rows
                .iter()
                .filter_map(move |right| (left[2] == right[0]).then_some(left[2]))
        })
        .collect();
    assert_eq!(projected, [10, 10]);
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

fn offer(
    projection: &SnapshotProjection,
    manifest: purrdf_gts::v2::snapshot::SnapshotLocation,
) -> SnapshotOffer {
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
