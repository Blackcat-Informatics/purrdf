// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A production SPARQL join over the registry 3 public shard exchange.
use purrdf_gts::fixture::visible_snapshot_projection;
use std::sync::Mutex;

use purrdf_core::{DatasetView, GraphMatch, SparqlRequest, SparqlResult, TermValue, ViewTermId};
use purrdf_gts::v2::snapshot::native::{NativeShardSet, ShardBound};
use purrdf_gts::v2::snapshot::{
    BootstrapRead, SnapshotBinding, SnapshotBounds, SnapshotError, SnapshotLocation, SnapshotOffer,
    SnapshotProjection, SnapshotRangeInput, SnapshotReader, SnapshotSelector, SnapshotWriter,
};
use purrdf_hash::hex;
use purrdf_rdf::gts::{
    ShardDatasetView, ShardQueryError, ShardQueryLimits, StrictShardProjection,
    dataset_from_gts_v2_fold,
};
use purrdf_sparql_eval::{FallibleSparqlError, NativeSparqlEngine, QueryOptions};

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../gts/tests/golden/snapshot/", $name, ".bin")).as_slice()
    };
}
const LIMITS: ShardQueryLimits = ShardQueryLimits {
    transport: SnapshotBounds {
        blocks: 8192,
        requests: 8192,
        physical: 2_000_000,
        decoded: 2_000_000,
        per_frame: 4096,
        per_encoded_frame: 4096,
        per_request: 4096,
        range_output: 4096,
    },
    rows: 128,
    workspace: 16_000_000,
};
const JOIN: &str = "PREFIX e: <https://example.org/> SELECT ?x WHERE { ?s e:p ?x . ?x e:q e:tail }";
const EMPTY: &str = "PREFIX e: <https://example.org/> SELECT ?g WHERE { GRAPH ?g {} } ORDER BY ?g";
type Requests = Mutex<Vec<(u8, u64, usize)>>;

struct PinnedReconstruction<'a>(&'a [u8]);
impl purrdf_core::SegmentedReceiptAuthority for PinnedReconstruction<'_> {
    fn authenticate(&self, bytes: &[u8]) -> Result<(), purrdf_core::SegmentedError> {
        if bytes == self.0 {
            Ok(())
        } else {
            Err(purrdf_core::SegmentedError::SnapshotMismatch)
        }
    }
}

fn object<'a>(bytes: &'a [u8], tag: u8, log: &'a Requests) -> (u64, impl SnapshotRangeInput + 'a) {
    object_withheld(bytes, tag, log, [])
}

fn object_withheld<'a>(
    bytes: &'a [u8],
    tag: u8,
    log: &'a Requests,
    unavailable: impl AsRef<[u64]> + 'a,
) -> (u64, impl SnapshotRangeInput + 'a) {
    (bytes.len() as u64, move |pos: u64, target: &mut [u8]| {
        log.lock().unwrap().push((tag, pos, target.len()));
        if unavailable.as_ref().contains(&pos) {
            return Ok(None);
        }
        let start = usize::try_from(pos).unwrap();
        target.copy_from_slice(&bytes[start..start + target.len()]);
        Ok(Some(target.len()))
    })
}

// The public exchange uses plain snapshot payloads. Inspect the actual fetched
// frame to distinguish a role-2 occurrence from a locator or closing segment.
fn is_role_two((tag, start, length): (u8, u64, usize)) -> bool {
    use purrdf_gts::v2::{FrameField, Item};
    let object = match tag {
        0 => fixture!("set-complete"),
        1 => fixture!("left"),
        2 => fixture!("right"),
        _ => unreachable!(),
    };
    let start = usize::try_from(start).unwrap();
    let bytes = &object[start..start + length];
    let Some(item) = Item::first(bytes).unwrap() else {
        return false;
    };
    if item.bytes().len() != bytes.len() {
        return false;
    }
    let Some(frame) = item.frame().unwrap() else {
        return false;
    };
    let payload =
        purrdf_lex::cbor::head::read_bytes(&mut frame.field(FrameField::Payload)).unwrap();
    payload.starts_with(&[0x82, 2])
}

fn load_set<R: SnapshotRangeInput>(
    reader: &mut SnapshotReader<R>,
    history: [u8; 32],
) -> NativeShardSet {
    let catalog = reader.open(BootstrapRead::Exact, None).unwrap();
    NativeShardSet::open(&reader.select(&catalog, None).unwrap().unwrap(), history).unwrap()
}
fn request(query: &str) -> SparqlRequest<'_> {
    SparqlRequest {
        query,
        base_iri: None,
        substitutions: &[],
    }
}

fn offer(source: &SnapshotProjection, manifest: SnapshotLocation) -> SnapshotOffer {
    SnapshotOffer {
        binding: SnapshotBinding {
            manifest,
            state: *source.state(),
            variant: source.variant(),
            authority: None,
        },
        dataset: *source.dataset_digest(),
        position: (0, 1),
    }
}

// A resolver opens one immutable object even when two ranges use
// different source states from that publication.
fn shared_members(
    global: &SnapshotProjection,
    left: &SnapshotProjection,
    right: &SnapshotProjection,
) -> (Vec<u8>, Vec<u8>) {
    use purrdf_gts::v2::snapshot::native::{NativePacking, QuadOrder, ShardInput};

    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let offers = [left, right].map(|local| {
        let manifest = writer
            .write_native_layout(local, NativePacking::default(), &[])
            .unwrap();
        offer(local, manifest)
    });
    let (members, pin) = writer.publish(&offers).unwrap();
    let log = Requests::default();
    let (size, input) = object(&members, 0, &log);
    let mut reader = SnapshotReader::new(size, LIMITS.transport, input);
    let catalog = reader.open(BootstrapRead::Exact, Some(pin)).unwrap();
    let [a, b] = [left, right].map(|local| {
        let selector = SnapshotSelector::State(local.variant(), *local.state());
        reader.select(&catalog, Some(selector)).unwrap().unwrap()
    });
    drop(reader);
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let layout = writer
        .write_shard_set(
            global,
            QuadOrder::Spog,
            &[
                ShardInput {
                    source: left,
                    selected: &a,
                    upper: ShardBound::Key([1, 7, 12, 5]),
                    blank_map: &[(0, 0)],
                },
                ShardInput {
                    source: right,
                    selected: &b,
                    upper: ShardBound::End,
                    blank_map: &[(0, 1), (1, 0)],
                },
            ],
            NativePacking::default(),
        )
        .unwrap();
    (writer.publish(&[offer(global, layout)]).unwrap().0, members)
}

#[test]
fn public_join_keeps_two_solutions_for_one_global_blank_and_requires_both_members() {
    let source = visible_snapshot_projection(
        fixture!("source"),
        "9d48e70edd10babe11cd8a421fa810f636236aeb6a2a1f67bbf51b5dc8716d65",
    );
    let left = visible_snapshot_projection(
        fixture!("left-source"),
        "d70ee6755269e5085541181c6ef91db4bac677f16156598818cdff6694a6c0af",
    );
    let right = visible_snapshot_projection(
        fixture!("right-source"),
        "fa5165950af4f1e14a18483765b6f40658e6be308135619164d0b9b83e1c072e",
    );
    let wire = fixture!("set-complete");
    let certification = Requests::default();
    let (extent, ranges) = object(wire, 0, &certification);
    let mut reader = SnapshotReader::new(extent, LIMITS.transport, ranges);
    let set = load_set(&mut reader, [77; 32]);
    let certified = set
        .reconstruct(&mut reader, &source, |m| {
            let (data, src) = if m.state == *left.state() {
                (fixture!("left"), &left)
            } else {
                (fixture!("right"), &right)
            };
            let (size, input) = object(data, 1, &certification);
            Ok(Some((size, input, src)))
        })
        .unwrap()
        .unwrap();
    let proof = StrictShardProjection::certify(&set, certified, &source, &mut reader).unwrap();
    let resident = dataset_from_gts_v2_fold(source.import()).unwrap();
    let engine = NativeSparqlEngine::new();
    let expected = |query| {
        let plan = engine.prepare_query(query, None).unwrap();
        let SparqlResult::Solutions {
            variables, rows, ..
        } = engine
            .query_prepared(&resident, &plan, &[], &QueryOptions::EMPTY)
            .unwrap()
        else {
            panic!("SELECT returns solutions")
        };
        (variables, rows)
    };
    // A byte-buffer host receives its pins independently of the files.
    // Reconstruct the two local sources even when supplied in reverse order.
    let file = |bytes: &[u8], source: &[u8], state: &[u8; 32]| {
        let (extent, input) = object(bytes, 0, &certification);
        let mut io = SnapshotReader::new(extent, LIMITS.transport, input);
        let publication = io.open(BootstrapRead::Exact, None).unwrap().publication();
        purrdf_rdf::gts::ShardFile {
            publication,
            state: *state,
            bytes: bytes.to_vec(),
            source: source.to_vec(),
        }
    };
    let (combined, shared) = shared_members(&source, &left, &right);
    let archive = |mutate: &dyn Fn(&mut Vec<purrdf_rdf::gts::ShardFile>)| {
        let mut members = vec![
            file(&shared, fixture!("right-source"), right.state()),
            file(&shared, fixture!("left-source"), left.state()),
        ];
        mutate(&mut members);
        purrdf_rdf::gts::ShardArchive::certify(
            [77; 32],
            source.variant(),
            file(&combined, fixture!("source"), source.state()),
            members,
            &[],
            purrdf_gts::v2::ReadLimits::default(),
            LIMITS.transport,
        )
    };
    let checked = archive(&|_| {}).unwrap();
    assert_eq!(checked.identity().state, set.identity().state);
    let view = checked.view(LIMITS, None).unwrap();
    let repeated = "PREFIX e: <https://example.org/> SELECT ?v WHERE {
        VALUES ?v { e:tail UNDEF e:tail } ?s e:p ?x . ?x e:q ?v
        FILTER NOT EXISTS { ?x e:p ?v }
    }";
    let answer = engine
        .query_fallible_view(&view, request(repeated), &QueryOptions::EMPTY)
        .unwrap();
    let (variables, rows) = expected(repeated);
    assert_eq!(rows.len(), 6);
    assert_eq!(
        answer.result.solutions(),
        Some((variables.as_slice(), rows.as_slice()))
    );
    assert_eq!(answer.evidence.selection, checked.identity());
    assert!(answer.evidence.traffic.requests > 0);
    assert!(checked.certification_traffic().requests > 0);
    // The same blank joins across externally resolved members with no
    // resident sources. Neither a member pin nor a different history works.
    let receipt = checked.receipt(4096).unwrap();
    let reopen = |identity, bytes: &[u8]| {
        purrdf_rdf::gts::ShardArchive::reopen(
            combined.clone(),
            identity,
            bytes,
            &PinnedReconstruction(&receipt),
            combined.len() + receipt.len(),
            LIMITS.transport,
        )
    };
    let mut other = checked.identity();
    other.history[0] ^= 1;
    assert!(matches!(
        reopen(other, &receipt),
        Err(ShardQueryError::Receipt(_))
    ));
    assert!(matches!(
        reopen(checked.identity(), &checked.identity().publication),
        Err(ShardQueryError::Receipt(_))
    ));
    let reopened = reopen(checked.identity(), &receipt).unwrap();
    assert_eq!(reopened.receipt(receipt.len()).unwrap(), receipt);
    let remote = reopened
        .view_with_members(LIMITS, None, |_| {
            Ok(Some(object(&shared, 1, &certification)))
        })
        .unwrap();
    let resolved = engine
        .query_fallible_view(&remote, request(repeated), &QueryOptions::EMPTY)
        .unwrap();
    assert_eq!(resolved.result.solutions(), answer.result.solutions());
    assert!(matches!(
        archive(&|files| files[0].publication[0] ^= 1),
        Err(ShardQueryError::Native(e)) if matches!(&*e, SnapshotError::Withheld)
    ));
    assert!(matches!(
        archive(&|files| files[0].source = fixture!("left-source").to_vec()),
        Err(ShardQueryError::Rdf(_))
    ));
    assert!(matches!(
        archive(&|files| files[0].state[0] ^= 1),
        Err(ShardQueryError::Rdf(_))
    ));
    assert!(matches!(
        archive(&|files| files[1].bytes = [fixture!("source"), &shared].concat()),
        Err(ShardQueryError::Selection)
    ));
    for duplicate in [true, false] {
        assert!(matches!(
            archive(&|files| files.push(if duplicate {
                file(&shared, fixture!("left-source"), left.state())
            } else {
                file(wire, fixture!("source"), source.state())
            })),
            Err(ShardQueryError::Selection)
        ));
    }
    let query_log = Requests::default();
    let mut join_blocks = 0;
    for query in [JOIN, EMPTY] {
        query_log.lock().unwrap().clear();
        let (variables, rows) = expected(query);
        let view = ShardDatasetView::new(
            &set,
            &proof,
            object(wire, 0, &query_log),
            |m| {
                let (tag, bytes) = if m.state == *left.state() {
                    (1, fixture!("left"))
                } else {
                    (2, fixture!("right"))
                };
                Ok(Some(object(bytes, tag, &query_log)))
            },
            LIMITS,
        )
        .unwrap();
        let answer = engine
            .query_fallible_view(&view, request(query), &QueryOptions::EMPTY)
            .unwrap();
        let (actual_vars, actual_rows) = answer.result.solutions().unwrap();
        assert_eq!(actual_vars, variables);
        assert_eq!(actual_rows.len(), rows.len());
        if query == JOIN {
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0], rows[1]);
            assert_eq!(actual_rows[0], actual_rows[1]);
            assert!(matches!(rows[0][0], Some(TermValue::Blank { .. })));
            let Some(value @ TermValue::Blank { .. }) = &actual_rows[0][0] else {
                panic!("expected projected blank")
            };
            // The promoted exchange independently identifies the shared object
            // of the two source quads as global rank ten.
            assert_eq!(view.term_id_by_value(value).unwrap().unwrap().encode(), 10);
        } else {
            assert_eq!(actual_rows, rows);
            assert_eq!(rows.len(), 3);
            assert!(
                rows.iter()
                    .any(|r| r[0] == Some(TermValue::Iri("https://example.org/empty".into())))
            );
        }
        let mut requests = query_log.lock().unwrap().clone();
        assert_eq!(answer.evidence.traffic.requests, requests.len() as u64);
        assert_eq!(
            answer.evidence.traffic.physical,
            requests.iter().map(|r| r.2 as u64).sum::<u64>()
        );
        eprintln!(
            "{query}: rows={}, physical requests={}, physical bytes={}, decoded bytes={}, live workspace={}, peak workspace={}",
            actual_rows.len(),
            answer.evidence.traffic.requests,
            answer.evidence.traffic.physical,
            answer.evidence.traffic.decoded,
            answer.evidence.live_bytes,
            answer.evidence.peak_bytes
        );
        requests.sort_unstable();
        requests.dedup();
        assert_eq!(
            requests.len(),
            query_log.lock().unwrap().len(),
            "each deciding physical range is fetched once per transport"
        );
        let blocks = requests.iter().copied().filter(|r| is_role_two(*r)).count() as u64;
        assert_eq!(answer.evidence.traffic.blocks, blocks);
        if query == JOIN {
            join_blocks = blocks;
        }
        assert_eq!(answer.evidence.selection, set.identity());
        assert!(answer.evidence.peak_bytes <= LIMITS.workspace);
    }

    // The same real join succeeds at exactly the number of independently
    // identified role-2 occurrences. Rechecking cached bytes still costs decode work.
    let both = |m: &purrdf_gts::v2::snapshot::native::ShardMember| {
        let (tag, bytes) = if m.state == *left.state() {
            (1, fixture!("left"))
        } else {
            (2, fixture!("right"))
        };
        Ok(Some(object(bytes, tag, &query_log)))
    };
    // A missing blank-map block leaves one verified witness and names the
    // deciding extent. A transport failure invalidates the operation.
    {
        use purrdf_core::{FallibleDatasetView, ViewOperationStatus};
        use purrdf_gts::v2::snapshot::native::{
            NativeTermKey,
            compound::{Count, Driver, Limits, Pattern, Refusal, Scan, Slot, Step},
        };
        use purrdf_rdf::gts::ShardScans;
        let view = ShardDatasetView::new(
            &set,
            &proof,
            object_withheld(wire, 0, &query_log, [528]),
            both,
            LIMITS,
        )
        .unwrap();
        let pattern = Pattern {
            source: view.scan_source(),
            slots: [
                Slot::Variable("s"),
                Slot::Key(NativeTermKey::Iri("https://example.org/p")),
                Slot::Variable("x"),
                Slot::DefaultGraph,
            ],
        };
        let probe = Driver {
            pattern,
            values: None,
        };
        let limits = Limits {
            rows: 8,
            scans: 1,
            pairs: 0,
        };
        let partial = view.compose(probe, &[], limits).unwrap();
        let ViewOperationStatus::Ready { evidence } = view.operation_status() else {
            panic!("a withheld block yields an incomplete answer")
        };
        assert_eq!((evidence.scans.started, evidence.scans.rows), (1, 1));
        assert_eq!(partial.count(), Count::LowerBound(1));
        assert_eq!(partial.ask(), Some((true, &[0][..])));
        assert!(
            matches!(partial.scans(), [Scan::Shards(a)] if a.missing[0].block.unwrap().start==528)
        );
        let reads = partial.reads();
        assert!(
            reads
                .iter()
                .any(|read| read.publication == set.identity().publication
                    && read.start == 528
                    && !read.served
                    && !read.verified)
        );
        let [Scan::Shards(scan)] = partial.scans() else {
            panic!("expected one global scan")
        };
        let manifest = partial.manifest().unwrap();
        assert!(scan.verified.iter().all(|digest| digest == &manifest.digest
            || reads.iter().any(|read| {
                read.served
                    && read.verified
                    && read.expected.is_some_and(|pin| {
                        pin.digest == *digest
                            && pin.start == read.start
                            && pin.encoded == read.length
                    })
            })));
        // One less deciding block preserves a positive ASK witness and
        // the count lower bound. A composition ceiling still refuses.
        let bounded = |blocks| {
            let budget = ShardQueryLimits {
                transport: SnapshotBounds {
                    blocks,
                    ..LIMITS.transport
                },
                ..LIMITS
            };
            ShardDatasetView::new(&set, &proof, object(wire, 0, &query_log), both, budget)
                .unwrap()
                .compose(probe, &[], limits)
                .unwrap()
        };
        query_log.lock().unwrap().clear();
        let complete = bounded(LIMITS.transport.blocks);
        assert_eq!(complete.count(), Count::Exact(2));
        let blocks = query_log
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|r| is_role_two(*r))
            .count() as u64;
        assert_eq!(bounded(blocks).count(), Count::Exact(2));
        let short = bounded(blocks - 1);
        assert_eq!(short.count(), Count::LowerBound(1));
        assert_eq!(short.ask(), Some((true, &[0][..])));
        assert!(
            matches!(short.scans(), [Scan::Shards(a)] if a.missing.iter().any(|m|m.capacity && m.block.is_some_and(|pin| complete.reads().iter().any(|r|r.verified && r.expected==Some(pin)))))
        );
        let capped =
            ShardDatasetView::new(&set, &proof, object(wire, 0, &query_log), both, LIMITS).unwrap();
        let ViewOperationStatus::Ready { evidence } = capped.operation_status() else {
            panic!("fresh view")
        };
        let base = evidence.live_bytes;
        let mut second = pattern;
        second.slots[1] = Slot::Key(NativeTermKey::Iri("https://example.org/q"));
        assert!(matches!(
            capped.compose(probe, &[Step::Join(second)], limits),
            Err(ShardQueryError::Compound(failure))
                if matches!(&*failure,Refusal::Physical(cause, reads)
                    if matches!(**cause, Refusal::Evaluation(SnapshotError::Capacity))
                    && reads.iter().any(|read| read.verified)
                    && reads.iter().all(|read|read.consultation==0))
        ));
        let ViewOperationStatus::Failed { evidence, .. } = capped.operation_status() else {
            panic!("the refused join must keep the completed driver")
        };
        assert_eq!((evidence.scans.started, evidence.scans.rows), (1, 2));

        // The first dictionary callback returns its bytes, but no space
        // remains to retain them. Both error surfaces must name that read.
        let exhausted = ShardDatasetView::new(
            &set,
            &proof,
            object(wire, 0, &query_log),
            both,
            ShardQueryLimits {
                workspace: base,
                ..LIMITS
            },
        )
        .unwrap();
        query_log.lock().unwrap().clear();
        let returned = exhausted.compose(probe, &[], limits).unwrap_err();
        let ViewOperationStatus::Failed { error, evidence } = exhausted.operation_status() else {
            panic!("the refused read must remain visible")
        };
        assert_eq!(evidence.scans.started, 0);
        let requests = query_log.lock().unwrap();
        let &[(0, start, length)] = requests.as_slice() else {
            panic!("expected one callback")
        };
        for failure in [returned, error] {
            let ShardQueryError::Compound(ref cause) = failure else {
                panic!("expected the physical refusal, got {failure:?}")
            };
            let Refusal::Physical(cause, reads) = &**cause else {
                panic!("expected the attempted read, got {failure:?}")
            };
            assert!(matches!(
                **cause,
                Refusal::Failed(0, SnapshotError::Capacity)
            ));
            let [read] = reads.as_slice() else {
                panic!("expected one attempted read")
            };
            assert_eq!(
                (read.start, read.length, read.requests),
                (start, length as u64, 1)
            );
            assert!(!read.verified);
        }
        drop(requests);
        let broken = ShardDatasetView::new(
            &set,
            &proof,
            (wire.len() as u64, |_: u64, _: &mut [u8]| {
                Err(std::io::ErrorKind::UnexpectedEof.into())
            }),
            both,
            LIMITS,
        )
        .unwrap();
        assert!(matches!(
            broken.compose(probe, &[], limits),
            Err(ShardQueryError::Compound(failure)) if matches!(&*failure,Refusal::Physical(cause, failed) if matches!(**cause,Refusal::Failed(0,SnapshotError::Io(_))) && failed.len()==1 && !failed[0].served && !failed[0].verified && failed[0].expected.is_some())
        ));
    }
    for blocks in [join_blocks, join_blocks - 1] {
        let limits = ShardQueryLimits {
            transport: SnapshotBounds {
                blocks,
                ..LIMITS.transport
            },
            ..LIMITS
        };
        let view =
            ShardDatasetView::new(&set, &proof, object(wire, 0, &query_log), both, limits).unwrap();
        let result = engine.query_fallible_view(&view, request(JOIN), &QueryOptions::EMPTY);
        if blocks == join_blocks {
            let answer = result.unwrap();
            assert_eq!(answer.result.solutions().unwrap().1.len(), 2);
            assert!(answer.evidence.traffic.verified_frames > blocks);
        } else {
            assert!(matches!(
                result,
                Err(FallibleSparqlError::Operational { .. })
            ));
        }
    }
    // A broad planning question cannot spend the one-row allowance for a probe.
    // The selective first pattern binds the subject before its second scan.
    let selective = "PREFIX e:<https://example.org/> SELECT ?o WHERE { ?s e:q e:tail . ?s ?p ?o }";
    let planner = NativeSparqlEngine::new();
    for _ in 0..2 {
        query_log.lock().unwrap().clear();
        let limits = ShardQueryLimits { rows: 1, ..LIMITS };
        let view =
            ShardDatasetView::new(&set, &proof, object(wire, 0, &query_log), both, limits).unwrap();
        assert_eq!(
            view.cardinality_estimate(None, None, None, GraphMatch::Any),
            set.counts()[1]
        );
        assert_eq!(
            view.workspace_candidate_bound(None, None, None, GraphMatch::Any)
                .unwrap(),
            Some(set.counts()[1])
        );
        assert!(query_log.lock().unwrap().is_empty());
        let answer = planner
            .query_fallible_view(&view, request(selective), &QueryOptions::EMPTY)
            .unwrap();
        assert_eq!(answer.result.solutions().unwrap().1, expected(selective).1);
    }

    for row_limit in [1, 2] {
        let limits = ShardQueryLimits {
            rows: row_limit,
            ..LIMITS
        };
        let view = ShardDatasetView::new(
            &set,
            &proof,
            object(wire, 0, &query_log),
            |m| {
                let (tag, bytes) = if m.state == *left.state() {
                    (1, fixture!("left"))
                } else {
                    (2, fixture!("right"))
                };
                Ok(Some(object(bytes, tag, &query_log)))
            },
            limits,
        )
        .unwrap();
        let result = engine.query_fallible_view(&view, request(JOIN), &QueryOptions::EMPTY);
        if row_limit == 1 {
            assert!(matches!(
                result,
                Err(FallibleSparqlError::Operational {
                    error: ShardQueryError::Capacity,
                    ..
                })
            ));
        } else {
            assert_eq!(result.unwrap().result.solutions().unwrap().1.len(), 2);
        }
    }
    for mode in 0..3 {
        let view = ShardDatasetView::new(
            &set,
            &proof,
            object(wire, 0, &query_log),
            |m| {
                if m.state == *right.state() {
                    if mode == 0 {
                        return Ok(None);
                    }
                    if mode == 2 {
                        return Err(SnapshotError::Storage(
                            purrdf_lex::allocation::StorageError::AllocationFailed,
                        ));
                    }
                    return Err(SnapshotError::Identity);
                }
                Ok(Some(object(fixture!("left"), 1, &query_log)))
            },
            LIMITS,
        )
        .unwrap();
        let Err(FallibleSparqlError::Operational { error, evidence }) =
            engine.query_fallible_view(&view, request(JOIN), &QueryOptions::EMPTY)
        else {
            panic!("a missing or corrupt member cannot produce a complete SELECT")
        };
        assert_eq!(evidence.selection, set.identity());
        let details = purrdf_testkit::error_capture::Capture::read(&error);
        match &error {
            ShardQueryError::Incomplete(missing) if mode == 0 => {
                assert_eq!(missing.len(), 1);
                assert_eq!(missing[0].interval.lower, ShardBound::Key([1, 7, 12, 5]));
                let publication = missing[0].publication.unwrap();
                let record = &details.records("entries")[0];
                use purrdf_hash::error::ErrorValue;
                assert!(
                    matches!(record.field("publication"), ErrorValue::Bytes(pin) if pin == publication)
                );
                assert!(matches!(
                    record.field("capacity"),
                    ErrorValue::Boolean(false)
                ));
                assert_eq!(
                    record.child("interval").child("lower").code,
                    "gts-shard-bound-key"
                );
            }
            ShardQueryError::Native(e) if mode == 1 => {
                assert!(matches!(**e, SnapshotError::Identity));
            }
            ShardQueryError::Storage(purrdf_lex::allocation::StorageError::AllocationFailed)
                if mode == 2 =>
            {
                assert_eq!(details.child("cause").code, "storage-allocation-failed");
            }
            other => panic!("unexpected operational cause {other:?}"),
        }
        assert!(view.read_error().is_some());
    }
    let foreign = load_set(&mut reader, [78; 32]);
    assert!(matches!(
        ShardDatasetView::new(
            &foreign,
            &proof,
            object(wire, 0, &query_log),
            |_| Ok(Some(object(fixture!("left"), 1, &query_log))),
            LIMITS
        ),
        Err(ShardQueryError::Selection)
    ));
}

fn path_source() -> (SnapshotProjection, Vec<u8>) {
    use purrdf_gts::v2::{Line, RdfFold, SegmentWriter, Term};
    let mut fold = RdfFold::default();
    let [a, b, c, graph, p, q] = ["urn:a", "urn:b", "urn:c", "urn:g", "urn:p", "urn:q"]
        .map(|iri| fold.intern_term(Term::Iri(iri.into())).unwrap());
    for (from, to, g) in [
        (a, b, None),
        (b, a, None),
        (b, c, None),
        (c, a, Some(graph)),
    ] {
        fold.add_line(Line::Quad([from, p, to], g)).unwrap();
    }
    let datatype = fold
        .intern_term(Term::Iri(purrdf_xsd::datatype::XSD_INTEGER.into()))
        .unwrap();
    for (subject, lexical) in [(a, "07"), (b, "7"), (b, "8"), (c, "-2")] {
        let value = fold
            .intern_term(Term::Typed {
                lexical: lexical.into(),
                datatype,
            })
            .unwrap();
        fold.add_line(Line::Quad([subject, q, value], None))
            .unwrap();
    }
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&fold).unwrap();
    let state = writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    (
        visible_snapshot_projection(&bytes, &hex::encode(&state)),
        bytes,
    )
}

// A certified miss can avoid the member. A hit still needs its source edge.
#[test]
fn bound_paths_and_domains_require_the_selected_graph_and_keep_source_witnesses() {
    use purrdf_gts::v2::snapshot::native::{NativePacking, QuadOrder, ShardInput};
    use purrdf_gts::v2::snapshot::{DescriptorFinding, DescriptorLimits, PageFamily, PageRequest};
    use purrdf_rdf::gts::ShardPageMode;
    use purrdf_sparql_eval::QueryGovernors;

    let (source, original) = path_source();
    let resident = dataset_from_gts_v2_fold(source.import()).unwrap();
    let offer = |manifest| offer(&source, manifest);
    let log = Requests::default();
    let select = |wire: &[u8]| {
        let (size, input) = object(wire, 0, &log);
        let mut reader = SnapshotReader::new(size, LIMITS.transport, input);
        let catalog = reader.open(BootstrapRead::Exact, None).unwrap();
        reader.select(&catalog, None).unwrap().unwrap()
    };
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let layout = writer
        .write_native_layout(
            &source,
            NativePacking {
                page_records: 1,
                ..NativePacking::default()
            },
            &[],
        )
        .unwrap();
    let member = writer.publish(&[offer(layout)]).unwrap().0;
    let selected = select(&member);
    let engine = NativeSparqlEngine::new();
    // Datatypes inside literals have no separate wire rank.
    let families = [
        PageFamily::Paths(0, 5),
        PageFamily::Domains(0, 5),
        PageFamily::Values(0, 6, 3),
        PageFamily::Statistics(0, 6, 4),
    ];
    for required in [false, true] {
        let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
        let layout = writer
            .write_shard_set_with_pages(
                &source,
                QuadOrder::Spog,
                &[ShardInput {
                    source: &source,
                    selected: &selected,
                    upper: ShardBound::End,
                    blank_map: &[],
                }],
                NativePacking {
                    page_records: 1,
                    ..NativePacking::default()
                },
                &families.map(|family| PageRequest { family, required }),
            )
            .unwrap();
        let wire = writer.publish(&[offer(layout)]).unwrap().0;
        let selection = select(&wire);
        let pinned = |publication, bytes: &[u8]| purrdf_rdf::gts::ShardFile {
            publication,
            state: *source.state(),
            bytes: bytes.to_vec(),
            source: original.clone(),
        };
        let archive = purrdf_rdf::gts::ShardArchive::certify(
            [6; 32],
            source.variant(),
            pinned(selection.publication(), &wire),
            vec![pinned(selected.publication(), &member)],
            &families,
            purrdf_gts::v2::ReadLimits::default(),
            LIMITS.transport,
        )
        .unwrap();
        let set = NativeShardSet::open(&selection, [6; 32]).unwrap();
        let (size, input) = object(&wire, 0, &log);
        let mut reader = SnapshotReader::new(size, LIMITS.transport, input);
        let trust = set
            .reconstruct(&mut reader, &source, |_| {
                let (size, input) = object(&member, 1, &log);
                Ok(Some((size, input, &source)))
            })
            .unwrap()
            .unwrap();
        let proof = StrictShardProjection::certify(&set, trust, &source, &mut reader).unwrap();
        let pages = families.map(|family| {
            selection
                .certify_pages(&mut reader, &source, family)
                .unwrap()
                .unwrap()
        });
        let mode = if required {
            ShardPageMode::Required {
                limits: DescriptorLimits {
                    primaries: 4,
                    matches: 4,
                },
                certificate: None,
            }
        } else {
            ShardPageMode::Accelerator
        };
        let view = |deny, available: bool| {
            let (bytes, requests) = (&member, &log);
            ShardDatasetView::new(
                &set,
                &proof,
                object_withheld(&wire, 0, requests, deny),
                move |_| Ok(available.then(|| object(bytes, 1, requests))),
                LIMITS,
            )
            .unwrap()
        };
        let accelerated = |deny, available| {
            view(deny, available)
                .with_query_pages(&selection, &pages, mode)
                .unwrap()
        };
        let negative = "SELECT * WHERE { <urn:c> <urn:p>+ <urn:a> }";
        let positive = "SELECT * WHERE { <urn:a> <urn:p>+ <urn:c> }";
        let star = "SELECT ?s ?x WHERE { ?s <urn:q> ?x . ?s <urn:p> ?o } ORDER BY ?s ?x";
        let withheld_statistics = [pages[3].entry().descriptor.payload.start];
        if !required {
            let indexed = accelerated(&[][..], true);
            let iri = |name: &str| {
                indexed
                    .term_id_by_value(&TermValue::Iri(name.into()))
                    .unwrap()
                    .unwrap()
            };
            let (p, q) = (iri("urn:p"), iri("urn:q"));
            // Two of the three q subjects also have p. The estimate
            // rounds down and never replaces the manifest bound.
            assert_eq!(
                indexed.star_estimate(GraphMatch::Default, q, None, std::iter::once(p)),
                Some(2)
            );
            assert_eq!(
                indexed.star_estimate(GraphMatch::Named(iri("urn:g")), q, None, std::iter::once(p)),
                None
            );
            assert_eq!(
                indexed
                    .workspace_candidate_bound(None, Some(q), None, GraphMatch::Default)
                    .unwrap(),
                view(&[], true)
                    .workspace_candidate_bound(None, Some(q), None, GraphMatch::Default)
                    .unwrap()
            );
            // A retained arm cannot yield its remaining rows after a
            // different consumer exhausts the operation's live workspace.
            let mut arm = indexed
                .ordered_subject_quads(
                    purrdf_core::StatisticsStream::Asserted,
                    None,
                    None,
                    Some(p),
                    None,
                    GraphMatch::Default,
                )
                .unwrap();
            assert!(arm.next().is_some());
            assert!(matches!(
                indexed.reserve_workspace(u64::MAX),
                Err(ShardQueryError::Capacity)
            ));
            assert!(arm.next().is_none());
            assert!(matches!(
                indexed.read_error(),
                Some(ShardQueryError::Capacity)
            ));
            // A range callback can unwind while a prior cursor is live.
            // Resume that cursor before any status call can notice poison.
            let read = |pos: u64, target: &mut [u8]| {
                assert_ne!(
                    pos,
                    pages[1].entry().descriptor.payload.start,
                    "domain transport interrupted"
                );
                let at = usize::try_from(pos).unwrap();
                target.copy_from_slice(&wire[at..at + target.len()]);
                Ok(Some(target.len()))
            };
            let interrupted = ShardDatasetView::new(
                &set,
                &proof,
                (wire.len() as u64, read),
                |_| Ok(Some(object(&member, 1, &log))),
                LIMITS,
            )
            .unwrap()
            .with_query_pages(&selection, &pages, mode)
            .unwrap();
            let mut live = interrupted.quads_for_pattern(None, Some(p), None, GraphMatch::Default);
            let subject = live.next().unwrap().s;
            let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                interrupted
                    .quads_for_pattern(Some(subject), Some(p), None, GraphMatch::Default)
                    .next()
            }));
            assert!(failure.is_err());
            assert!(live.next().is_none());
            assert!(matches!(
                interrupted.read_error(),
                Some(ShardQueryError::Interrupted)
            ));
            let held = engine
                .query_fallible_view(
                    &accelerated(&withheld_statistics, true),
                    request(star),
                    &QueryOptions::EMPTY,
                )
                .unwrap();
            assert_eq!(held.result.solutions().unwrap().1.len(), 5);
            // Both arms have two rows for b, so the second arm replays once.
            assert_eq!(held.evidence.scans.ordered, 5);
            assert_eq!(held.evidence.scans.started, 3);
            assert_eq!(held.evidence.scans.reused, 1);
            assert_eq!(held.evidence.pages.characteristic_sets, 0);
            assert!(matches!(
                held.evidence.pages.first_finding,
                Some(DescriptorFinding::Withheld(_))
            ));

            // A point probe fits one row. Opening the unbound q arm
            // instead would exhaust the limit before the join.
            let narrow = "SELECT ?s ?x WHERE { ?s <urn:p> <urn:b> . ?s <urn:q> ?x }";
            let limited = ShardDatasetView::new(
                &set,
                &proof,
                object(&wire, 0, &log),
                |_| Ok(Some(object(&member, 1, &log))),
                ShardQueryLimits { rows: 1, ..LIMITS },
            )
            .unwrap()
            .with_query_pages(&selection, &[], mode)
            .unwrap();
            let one = engine
                .query_fallible_view(&limited, request(narrow), &QueryOptions::EMPTY)
                .unwrap();
            assert_eq!(one.result.solutions().unwrap().1.len(), 1);
            assert_eq!(one.evidence.scans.ordered, 0);

            // A wide star has a single solution. At the ordinary peak,
            // decline the cursor array before it can poison the view.
            let wide = "SELECT ?s WHERE {
                ?s <urn:p> <urn:b> .
                ?s <urn:q> ?a, ?b, ?c, ?d, ?e, ?f, ?g, ?h, ?i, ?j, ?k, ?l
            }";
            let run = |workspace, ordered| {
                let data = ShardDatasetView::new(
                    &set,
                    &proof,
                    object(&wire, 0, &log),
                    |_| Ok(Some(object(&member, 1, &log))),
                    ShardQueryLimits {
                        workspace,
                        ..LIMITS
                    },
                )
                .unwrap();
                let data = if ordered {
                    data.with_query_pages(&selection, &[], mode).unwrap()
                } else {
                    data
                };
                engine
                    .query_fallible_view(&data, request(wide), &QueryOptions::EMPTY)
                    .unwrap()
            };
            let ordinary = run(LIMITS.workspace, false);
            assert_eq!(ordinary.result.solutions().unwrap().1.len(), 1);
            let tight = run(ordinary.evidence.peak_bytes, true);
            assert_eq!(tight.result.solutions(), ordinary.result.solutions());
            assert_eq!(tight.evidence.scans.ordered, 0);
            let roomy = run(LIMITS.workspace, true);
            assert_eq!(roomy.result.solutions(), ordinary.result.solutions());
            assert!(roomy.evidence.scans.ordered > 0);

            // Certify the frequencies only when testing a change of driver.
            let selective = |deny: Option<u64>, stats: bool| {
                let requests = &log;
                let bytes = &member;
                ShardDatasetView::new(
                    &set,
                    &proof,
                    object(&wire, 0, requests),
                    move |_| {
                        Ok(Some(object_withheld(
                            bytes,
                            1,
                            requests,
                            deny.as_slice().to_vec(),
                        )))
                    },
                    LIMITS,
                )
                .unwrap()
                .with_query_pages(&selection, if stats { &pages[3..] } else { &[] }, mode)
                .unwrap()
            };
            // With certified frequencies the second arm of the reversed
            // query is cheaper. In either order, withholding an unrelated
            // member page must affect only the unbound dependent scan.
            let reversed = "SELECT ?s ?x WHERE { ?s <urn:p> ?x . ?s <urn:q> 7 } ORDER BY ?x";
            for (text, stats, dependent, count, matches) in
                [(narrow, false, q, 4, 1), (reversed, true, p, 3, 2)]
            {
                let query = |deny| {
                    engine
                        .query_fallible_view(
                            &selective(deny, stats),
                            request(text),
                            &QueryOptions::EMPTY,
                        )
                        .unwrap()
                };
                let expected = engine
                    .query_prepared(
                        &resident,
                        &engine.prepare_query(text, None).unwrap(),
                        &[],
                        &QueryOptions::EMPTY,
                    )
                    .unwrap();
                log.lock().unwrap().clear();
                let full = query(None);
                assert_eq!(full.result.solutions(), expected.solutions());
                assert_eq!(full.result.solutions().unwrap().1.len(), matches);
                assert_eq!(full.evidence.scans.ordered, 2);
                let needed = core::mem::take(&mut *log.lock().unwrap());
                let broad = |deny| {
                    let data = selective(deny, false);
                    let count = data
                        .quads_for_pattern(None, Some(dependent), None, GraphMatch::Default)
                        .count();
                    data.read_error().map_or(Ok(count), Err)
                };
                assert_eq!(broad(None).unwrap(), count);
                let unrelated = log
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|request| request.0 == 1 && !needed.contains(request))
                    .expect("the whole arm reads additional member pages")
                    .1;
                assert_eq!(
                    query(Some(unrelated)).result.solutions(),
                    expected.solutions()
                );
                assert!(matches!(
                    broad(Some(unrelated)),
                    Err(ShardQueryError::Incomplete(_))
                ));
            }

            // Each of the three arms has two rows for b. The third arm
            // must replay its equal-subject run for every preceding pair.
            let multiway = "SELECT ?s ?x ?o ?y WHERE {
                ?s <urn:q> ?x . ?s <urn:p> ?o . ?s <urn:q> ?y
            } ORDER BY ?s ?x ?o ?y LIMIT 5 OFFSET 2";
            // The named graph has independent absence evidence. UNDEF
            // needs a full scan and both occurrences of a must survive.
            let repeated = "SELECT ?s ?o WHERE {
                VALUES ?s { <urn:a> <urn:b> <urn:a> UNDEF }
                ?s <urn:p> ?o
                FILTER NOT EXISTS { GRAPH <urn:g> { ?s <urn:p> ?other } }
            } ORDER BY ?s ?o";
            // Both q arms need the same two-row run before either closes.
            let concurrent = "SELECT ?x ?y WHERE {
                ?s <urn:p> <urn:a> . ?s <urn:q> ?x, ?y
            } ORDER BY ?x ?y";
            for (query, count) in [(multiway, 5), (repeated, 7), (concurrent, 4)] {
                let plan = engine.prepare_query(query, None).unwrap();
                let expected = engine
                    .query_prepared(&resident, &plan, &[], &QueryOptions::EMPTY)
                    .unwrap();
                let run = |pages| {
                    engine
                        .query_prepared_fallible_view(
                            &archive.view(LIMITS, pages).unwrap(),
                            &plan,
                            &[],
                            &QueryOptions::EMPTY,
                        )
                        .unwrap()
                };
                let core = run(None);
                // Omit q statistics for the concurrent probes. The bound p
                // arm must drive both overlapping reads of q(b).
                let merged = if query == concurrent {
                    engine
                        .query_prepared_fallible_view(
                            &selective(None, false),
                            &plan,
                            &[],
                            &QueryOptions::EMPTY,
                        )
                        .unwrap()
                } else {
                    run(Some(mode))
                };
                assert_eq!(expected.solutions(), core.result.solutions());
                assert_eq!(merged.result.solutions(), core.result.solutions());
                assert_eq!(merged.result.solutions().unwrap().1.len(), count);
                let scans = merged.evidence.scans;
                assert_eq!(core.evidence.scans.ordered, 0);
                assert!(scans.reused > 0, "{query}: {scans:?}");
                if query == multiway {
                    assert!(scans.ordered >= 3);
                    assert_eq!(scans.started, 3);
                    assert_eq!(scans.rows, 7);
                } else if query == concurrent {
                    assert!(scans.ordered >= 3);
                    assert_eq!(scans.started, 2);
                    assert_eq!(scans.rows, 3);
                } else {
                    assert!(scans.started < core.evidence.scans.started);
                }
            }
            assert!(matches!(
                engine.query_fallible_view(
                    &accelerated(&[], false),
                    request(multiway),
                    &QueryOptions::EMPTY,
                ),
                Err(FallibleSparqlError::Operational {
                    error: ShardQueryError::Incomplete(_),
                    ..
                })
            ));
        }
        let range = "SELECT ?s ?x WHERE { ?s <urn:q> ?x FILTER(?x >= 7 && ?x <= 7) } ORDER BY ?s";
        let promoted = "SELECT ?s WHERE { ?s <urn:q> ?x FILTER(?x >= 7.0) } ORDER BY ?s LIMIT 2";
        for (query, excludes) in [
            (star, false),
            (range, false),
            (promoted, false),
            (negative, true),
            (positive, false),
            (
                "SELECT ?x WHERE { <urn:a> <urn:p>/<urn:p> ?x } ORDER BY ?x",
                false,
            ),
            (
                "SELECT ?x WHERE { <urn:a> (<urn:p>|<urn:p>) ?x } ORDER BY ?x",
                false,
            ),
            ("SELECT * WHERE { <urn:a> ^<urn:p>+ <urn:c> }", true),
            ("SELECT * WHERE { <urn:c> ^<urn:p>+ <urn:a> }", false),
            ("SELECT * WHERE { <urn:c> <urn:p>* <urn:c> }", false),
            ("SELECT * WHERE { <urn:c> <urn:p>+ <urn:c> }", true),
            ("SELECT * WHERE { <urn:a> <urn:p>+ <urn:a> }", false),
            (
                "SELECT * WHERE { GRAPH <urn:g> { <urn:c> <urn:p>+ <urn:a> } }",
                false,
            ),
            ("SELECT * WHERE { <urn:c> <urn:p> ?o }", true),
            (
                "SELECT ?s WHERE { VALUES ?s { <urn:a> <urn:a> UNDEF } ?s <urn:p> ?o } ORDER BY ?s",
                false,
            ),
        ] {
            let plan = engine.prepare_query(query, None).unwrap();
            let expected = engine
                .query_prepared(&resident, &plan, &[], &QueryOptions::EMPTY)
                .unwrap();
            let core = engine
                .query_prepared_fallible_view(
                    &archive.view(LIMITS, None).unwrap(),
                    &plan,
                    &[],
                    &QueryOptions::EMPTY,
                )
                .unwrap();
            assert_eq!(expected.solutions(), core.result.solutions(), "{query}");
            assert_eq!(core.evidence.pages.inspected, 0);
            log.lock().unwrap().clear();
            let answer = engine
                .query_prepared_governed_fallible_view(
                    &accelerated(&[], true),
                    &plan,
                    &[],
                    &QueryOptions::EMPTY,
                    &QueryGovernors::METERED,
                )
                .unwrap()
                .into_complete()
                .unwrap();
            assert_eq!(expected.solutions(), answer.result.solutions(), "{query}");
            if query == star && !required {
                assert_eq!(answer.evidence.view.pages.characteristic_sets, 2);
                assert_eq!(answer.result.solutions().unwrap().1.len(), 5);
            } else if query == range {
                assert_eq!(answer.evidence.view.pages.value_candidates, 2);
                assert_eq!(answer.result.solutions().unwrap().1.len(), 2);
                let indexed = engine
                    .query_fallible_view(
                        &archive.view(LIMITS, Some(mode)).unwrap(),
                        request(range),
                        &QueryOptions::EMPTY,
                    )
                    .unwrap();
                assert_eq!(indexed.result.solutions(), expected.solutions());
                assert_eq!(indexed.evidence.pages.value_candidates, 2);
            } else if query == promoted {
                assert_eq!(answer.evidence.view.pages.value_candidates, 0);
            }
            if excludes {
                assert_eq!(answer.evidence.view.pages.excluded, 1, "{query}");
                assert!(
                    log.lock().unwrap().iter().all(|&(tag, _, _)| tag == 0),
                    "{query}"
                );
            }
        }
        assert!(matches!(
            engine.query_fallible_view(
                &accelerated(&[], false),
                request(positive),
                &QueryOptions::EMPTY,
            ),
            Err(FallibleSparqlError::Operational {
                error: ShardQueryError::Incomplete(_),
                ..
            })
        ));
        let at = pages[0].entry().descriptor.payload.start;
        let denied = [at, pages[1].entry().descriptor.payload.start];
        {
            use purrdf_core::{FallibleDatasetView, ViewOperationStatus};
            use purrdf_gts::v2::snapshot::native::{
                NativeTermKey,
                compound::{
                    Count, DomainExclusion, Driver, Limits, Pattern, Probe, Refusal, Scan, Slot,
                    evaluate_shards,
                },
            };
            use purrdf_rdf::gts::ShardScans;

            let pattern = |subject| Driver {
                pattern: Pattern {
                    source: trust.into(),
                    slots: [
                        Slot::Key(NativeTermKey::Iri(subject)),
                        Slot::Key(NativeTermKey::Iri("urn:p")),
                        Slot::Variable("o"),
                        Slot::DefaultGraph,
                    ],
                },
                values: None,
            };
            let limits = Limits {
                rows: LIMITS.rows,
                pairs: 0,
                scans: 1,
            };
            let absent = pattern("urn:c");
            // A verified root and an absent rank cannot exclude another rank.
            let forged = evaluate_shards(
                pattern("urn:a"),
                &[],
                limits,
                &set,
                &trust,
                &mut reader,
                &mut purrdf_rdf::gts::ShardScanEvidence::default(),
                |io, resolved| {
                    let descriptor = pages[1].entry().descriptor;
                    let root = descriptor.read_payload(io)?;
                    let present = resolved.unwrap().slots[0].unwrap();
                    assert!(
                        DomainExclusion::check(&pages[1], io, &root, 1, present, limits.rows)?
                            .is_none()
                    );
                    let absent = DomainExclusion::check(
                        &pages[1],
                        io,
                        &root,
                        1,
                        std::num::NonZeroU64::new(3).unwrap(),
                        limits.rows,
                    )?
                    .unwrap();
                    Ok(Probe::Excluded(absent, descriptor))
                },
                |_| Ok(Some(object(&member, 1, &log))),
            );
            assert!(
                matches!(forged,Err(Refusal::Physical(cause,_)) if matches!(*cause,Refusal::Failed(0,SnapshotError::Selector)))
            );
            let baseline = view(&[], true).compose(absent, &[], limits).unwrap();
            assert_eq!(baseline.count(), Count::Exact(0));
            let fixed = if required {
                mode
            } else {
                ShardPageMode::FixedPlan
            };
            let indexed = view(&[], false)
                .with_query_pages(&selection, &pages, fixed)
                .unwrap();
            let proof = indexed.compose(absent, &[], limits).unwrap();
            assert_eq!(proof.count(), baseline.count());
            let [Scan::Domain(domain)] = proof.scans() else {
                panic!("expected a certified domain exclusion")
            };
            assert_eq!(domain.role, 1);
            assert_eq!(domain.scope, pages[1].scope());
            assert!(
                proof
                    .reads()
                    .iter()
                    .any(|read| read.verified && read.expected == Some(domain.entry.payload))
            );
            let ViewOperationStatus::Ready { evidence } = indexed.operation_status() else {
                panic!("unexpected read failure")
            };
            assert_eq!(evidence.scans.started, 0);
            assert_eq!(
                evidence.traffic.requests,
                proof.reads().iter().map(|read| read.requests).sum::<u64>()
            );
            let held = accelerated(&denied, true)
                .compose(absent, &[], limits)
                .unwrap();
            let miss = accelerated(&denied, true)
                .compose(pattern("urn:absent"), &[], limits)
                .unwrap();
            if required {
                for result in [held, miss] {
                    assert_eq!(result.count(), Count::LowerBound(0));
                    assert_eq!(result.ask(), None);
                    assert!(
                        result
                            .reads()
                            .iter()
                            .any(|read| !read.served && read.start == denied[1])
                    );
                }
            } else {
                assert_eq!(held.count(), baseline.count());
                assert!(matches!(held.scans(), [Scan::Shards(_)]));
                assert_eq!(miss.count(), Count::Exact(0));
            }
        }
        let held = engine.query_fallible_view(
            &accelerated(&denied, true),
            request(negative),
            &QueryOptions::EMPTY,
        );
        if required {
            // Without coverage proof, supported pages can neither exclude the
            // positive witness nor make a readable query unsupported.
            let answer = engine
                .query_fallible_view(
                    &view(&[], true)
                        .with_query_pages(&selection, &[], mode)
                        .unwrap(),
                    request(positive),
                    &QueryOptions::EMPTY,
                )
                .unwrap();
            assert_eq!(answer.result.solutions().unwrap().1.len(), 1);
            assert_eq!(answer.evidence.pages.excluded, 0);
            assert_eq!(
                answer.evidence.pages.first_finding,
                Some(DescriptorFinding::Unverified)
            );
            // A bad value page decides the outcome even after an unverified
            // or withheld domain page. Keep every missing extent as well.
            let mut damaged = wire.clone();
            let value = pages[2].entry().descriptor.payload;
            damaged[usize::try_from(value.start).unwrap()] ^= 1;
            let domain = pages[1].entry().descriptor.payload;
            for withheld in [false, true] {
                let unavailable = withheld.then_some(domain.start);
                let damaged_view = ShardDatasetView::new(
                    &set,
                    &proof,
                    object_withheld(&damaged, 0, &log, unavailable.as_slice()),
                    |_| Ok(Some(object(&member, 1, &log))),
                    LIMITS,
                )
                .unwrap()
                .with_query_pages(&selection, &[], mode)
                .unwrap();
                let Err(FallibleSparqlError::Operational {
                    error: ShardQueryError::UnsupportedDescriptor { finding, missing },
                    ..
                }) =
                    engine.query_fallible_view(&damaged_view, request(range), &QueryOptions::EMPTY)
                else {
                    panic!("damaged required value payload must prevent a core answer");
                };
                assert_eq!(finding, DescriptorFinding::Payload);
                assert_eq!(
                    missing.as_ref().map(|m| m[0].location),
                    withheld.then_some(domain)
                );
            }
            let Err(FallibleSparqlError::Operational {
                error: ShardQueryError::Missing(blocks),
                ..
            }) = held
            else {
                panic!("required path cannot be decided with both roots withheld");
            };
            assert_eq!(blocks.len(), denied.len());
            for start in denied {
                assert!(
                    blocks
                        .iter()
                        .any(|b| !b.capacity && b.location.start == start)
                );
            }
        } else {
            let answer = held.unwrap();
            assert_eq!(answer.result.solutions().unwrap().1.len(), 0);
            assert!(
                matches!(answer.evidence.pages.first_finding,Some(DescriptorFinding::Withheld(loc)) if loc.start==at)
            );
        }
    }
}

fn literal_source(language: &str) -> SnapshotProjection {
    use purrdf_gts::v2::{Line, LiteralDirection, RdfFold, SegmentWriter, Term};
    let mut fold = RdfFold::default();
    let [subject, predicate, wire_type, aux_type] = [
        "urn:subject",
        "urn:predicate",
        "urn:wire-type",
        "urn:aux-type",
    ]
    .map(|s| fold.intern_term(Term::Iri(s.into())).unwrap());
    let mut object = subject;
    for datatype in [wire_type, aux_type] {
        let value = fold
            .intern_term(Term::Typed {
                lexical: "lex".into(),
                datatype,
            })
            .unwrap();
        fold.add_line(Line::Quad([subject, predicate, value], None))
            .unwrap();
        object = fold
            .intern_term(Term::Triple([subject, predicate, object]))
            .unwrap();
    }
    let value = fold
        .intern_term(Term::Language {
            lexical: "abc".into(),
            language: language.into(),
            direction: Some(LiteralDirection::RightToLeft),
        })
        .unwrap();
    fold.add_line(Line::Quad([subject, predicate, value], Some(wire_type)))
        .unwrap();
    let quoted = fold
        .intern_term(Term::Triple([subject, predicate, value]))
        .unwrap();
    fold.add_line(Line::Quad([subject, predicate, quoted], None))
        .unwrap();
    fold.add_line(Line::Quad([subject, predicate, object], None))
        .unwrap();
    for name in [
        "urn:z-graph:a",
        "urn:z-graph:b",
        "urn:z-graph:c",
        "urn:z-graph:d",
    ] {
        let graph = fold.intern_term(Term::Iri(name.into())).unwrap();
        fold.add_line(Line::EmptyGraph(graph)).unwrap();
    }
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&fold).unwrap();
    let state = writer.add_commit().unwrap();
    visible_snapshot_projection(&writer.into_inner(), &hex::encode(&state))
}

#[test]
fn strict_shards_bind_datatypes_and_nested_terms_and_refuse_even_collision_free_folding() {
    use purrdf_core::TermRef;
    use purrdf_gts::v2::snapshot::native::{NativePacking, QuadOrder, ShardInput};
    use purrdf_gts::v2::snapshot::{
        SnapshotBinding, SnapshotLocation, SnapshotOffer, SnapshotWriter,
    };

    let log = Requests::default();
    for language in ["en", "EN"] {
        let source = literal_source(language);
        let offer = |manifest: SnapshotLocation| SnapshotOffer {
            binding: SnapshotBinding {
                manifest,
                state: *source.state(),
                variant: source.variant(),
                authority: None,
            },
            dataset: *source.dataset_digest(),
            position: (0, 1),
        };
        let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
        let layout = writer
            .write_native_layout(&source, NativePacking::default(), &[])
            .unwrap();
        let (member, _) = writer.publish(&[offer(layout)]).unwrap();
        let (size, input) = object(&member, 1, &log);
        let mut reader = SnapshotReader::new(size, LIMITS.transport, input);
        let cat = reader.open(BootstrapRead::Exact, None).unwrap();
        let selected = reader.select(&cat, None).unwrap().unwrap();
        let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
        let set = writer
            .write_shard_set(
                &source,
                QuadOrder::Spog,
                &[ShardInput {
                    source: &source,
                    selected: &selected,
                    upper: ShardBound::End,
                    blank_map: &[],
                }],
                NativePacking {
                    page_records: 2,
                    inline: false,
                    ..NativePacking::default()
                },
            )
            .unwrap();
        let (wire, _) = writer.publish(&[offer(set)]).unwrap();
        let (extent, transport) = object(&wire, 0, &log);
        let mut reader = SnapshotReader::new(extent, LIMITS.transport, transport);
        let set = load_set(&mut reader, [88; 32]);
        let certified = set
            .reconstruct(&mut reader, &source, |_| {
                let (size, ranges) = object(&member, 1, &log);
                Ok(Some((size, ranges, &source)))
            })
            .unwrap()
            .unwrap();
        let proof = StrictShardProjection::certify(&set, certified, &source, &mut reader);
        if language == "EN" {
            assert!(matches!(proof, Err(ShardQueryError::Normalization)));
            continue;
        }
        let proof = proof.unwrap();
        let view = ShardDatasetView::new(
            &set,
            &proof,
            object(&wire, 0, &log),
            |_| Ok(Some(object(&member, 1, &log))),
            LIMITS,
        )
        .unwrap();
        let dictionary = set.dictionary(&certified).unwrap();
        let mut leaf = |iri| {
            let answer = dictionary
                .term_rank(
                    &mut reader,
                    purrdf_gts::v2::snapshot::native::NativeTermKey::Iri(iri),
                )
                .unwrap();
            let rank = core::num::NonZeroU64::new(answer.rows[0]).unwrap();
            log.lock().unwrap().clear();
            let answer = dictionary
                .graph_inventory(&mut reader, Some(rank), 1)
                .unwrap();
            assert_eq!(answer.rows, [(rank.get(), 0)]);
            log.lock().unwrap().last().unwrap().1
        };
        let deciding = leaf("urn:z-graph:a");
        let unrelated = leaf("urn:z-graph:d");
        assert_ne!(deciding, unrelated);
        let engine = NativeSparqlEngine::new();
        for (iri, withheld, want) in [
            ("urn:z-graph:a", unrelated, Some(true)),
            // This IRI is in the dictionary but is not a named graph.
            ("urn:subject", unrelated, Some(false)),
            ("urn:z-graph:a", deciding, None),
        ] {
            let query = format!("ASK WHERE {{ GRAPH <{iri}> {{}} }}");
            let narrow = ShardDatasetView::new(
                &set,
                &proof,
                object_withheld(&wire, 0, &log, [withheld]),
                |_| Ok(Some(object(&member, 1, &log))),
                ShardQueryLimits { rows: 1, ..LIMITS },
            )
            .unwrap();
            let result = engine.query_fallible_view(&narrow, request(&query), &QueryOptions::EMPTY);
            if let Some(want) = want {
                assert_eq!(result.unwrap().result.boolean(), Some(want));
            } else {
                let Err(FallibleSparqlError::Operational {
                    error: ShardQueryError::Missing(missing),
                    ..
                }) = result
                else {
                    panic!("withheld named graph membership must be undecidable")
                };
                assert_eq!(missing[0].location.start, deciding);
            }
        }
        let resident = dataset_from_gts_v2_fold(source.import()).unwrap();
        assert_eq!(view.term_count(), resident.term_count() as u64);
        let caller = TermValue::Literal {
            lexical_form: "abc".into(),
            datatype: purrdf_iri::vocab::rdf::DIR_LANG_STRING.into(),
            language: Some("EN".into()),
            direction: Some(purrdf_core::RdfTextDirection::Rtl),
        };
        let quoted = TermValue::Triple {
            s: purrdf_core::ir::TermBox::new(TermValue::Iri("urn:subject".into())),
            p: purrdf_core::ir::TermBox::new(TermValue::Iri("urn:predicate".into())),
            o: purrdf_core::ir::TermBox::new(caller.clone()),
        };
        for term in [caller, quoted] {
            let expected = resident
                .term_value(resident.term_id_by_value(&term).unwrap().unwrap())
                .unwrap();
            let actual = view.term_id_by_value(&term).unwrap().unwrap();
            assert_eq!(view.term_value(actual).unwrap(), expected);
        }
        let mut terms = Vec::new();
        for q in resident.quads() {
            for id in [Some(q.s), Some(q.p), Some(q.o), q.g].into_iter().flatten() {
                terms.push(resident.term_value(id).unwrap());
            }
        }
        for term in terms {
            let id = view.term_id_by_value(&term).unwrap().unwrap();
            assert_eq!(view.term_value(id).unwrap(), term);
            if let TermValue::Literal { datatype, .. } = term {
                let type_id = view
                    .term_id_by_value(&TermValue::Iri(datatype.clone()))
                    .unwrap()
                    .unwrap();
                assert!(
                    view.with_term(
                        id,
                        |leaf| matches!(leaf,TermRef::Literal{datatype,..} if datatype==type_id)
                    )
                    .unwrap()
                );
                if datatype == "urn:wire-type" {
                    assert!(type_id.encode() <= u128::from(u64::MAX));
                    assert_eq!(view.named_graphs().next(), Some(type_id));
                } else {
                    assert!(type_id.encode() > u128::from(u64::MAX));
                }
            }
        }
    }
}
