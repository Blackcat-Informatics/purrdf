// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native snapshot corpus interoperation and cumulative physical capacity.

use purrdf_gts::v2::ValueName;
use purrdf_gts::v2::snapshot::{
    BootstrapRead, DeclaredSnapshot, ProjectionVariant, SnapshotBounds, SnapshotError,
    SnapshotLocation, SnapshotMember, SnapshotOccurrence, SnapshotOffer, SnapshotReader,
    SnapshotRole, SnapshotSelector, SnapshotStorage, SnapshotTraffic, SnapshotWriter,
};
use std::io;

const FILE: &[u8] = include_bytes!("fixtures/v2/proposals/snapshot-publication/standalone.bin");
const PACK: &[u8] = include_bytes!("fixtures/v2/proposals/snapshot-publication/object-pack.bin");
const BOUNDS: SnapshotBounds = SnapshotBounds {
    blocks: 16,
    requests: 16,
    physical: 65536,
    per_request: 65536,
    range_output: 65536,
    decoded: 65536,
    per_encoded_frame: 65536,
    per_frame: 65536,
};
const PIN: &str = "a8ea776382458f27ddbe0fc3c0557692f585a6c05198076fc8e5dcd6b5da6ae6";
fn digest(s: &str) -> [u8; 32] {
    purrdf_hash::hex::decode_32(s).unwrap()
}
fn transport(file: &[u8], offset: u64, buffer: &mut [u8]) -> io::Result<Option<usize>> {
    let start = usize::try_from(offset).map_err(io::Error::other)?;
    if let Some(data) = file.get(start..start + buffer.len()) {
        buffer.copy_from_slice(data);
        Ok(Some(data.len()))
    } else {
        Ok(Some(0))
    }
}

#[test]
fn cold_and_forward_open_preserve_the_publication_during_relocation() {
    for (file, pin) in [
        (FILE, PIN),
        (
            include_bytes!("fixtures/v2/proposals/snapshot-publication/repacked.bin").as_slice(),
            "f096a99818a3787197a37286d3c925aaecd7eefcaf1da1dfbe25669b8b3b30c3",
        ),
    ] {
        let tail = file.len() - 11;
        let distance = u64::from_be_bytes(file[tail + 3..].try_into().unwrap()) as usize;
        for (padding, per_request) in [(0, 429), (1_u64 << 43, 428)] {
            let mut callbacks = Vec::new();
            let mut reader = SnapshotReader::new(
                padding + file.len() as u64,
                SnapshotBounds {
                    per_request,
                    ..BOUNDS
                },
                |at: u64, out: &mut [u8]| {
                    callbacks.push((at - padding, out.len()));
                    transport(
                        file,
                        at.checked_sub(padding)
                            .expect("all reads stay within the artifact"),
                        out,
                    )
                },
            );
            let catalog = reader
                .open(BootstrapRead::Prefetch, Some(digest(pin)))
                .unwrap();
            let expected = if per_request == 429 {
                vec![(file.len() as u64 - 429, 429)]
            } else {
                vec![(tail as u64, 11), ((tail - distance) as u64, distance)]
            };
            assert_eq!(reader.traffic().requests, expected.len() as u64);
            assert_eq!(
                reader.traffic().physical,
                expected.iter().map(|(_, n)| *n as u64).sum::<u64>()
            );
            let selection = reader.select(&catalog, None).unwrap().unwrap();
            assert_eq!(selection.counts(), [3, 1, 0]);
            assert_eq!(
                selection.dataset(),
                digest("eced74c6dc666e94bd25ed060c0e85cf168e5bd9b849b3a33b09a18d8f54abcc")
            );
            assert_eq!(
                reader
                    .check_segment(
                        padding + (tail - distance) as u64,
                        &file[tail - distance..tail],
                        &file[tail..],
                        Some(digest(pin))
                    )
                    .unwrap(),
                catalog
            );
            assert_eq!(&callbacks[..expected.len()], &expected);
        }
    }
}

/// Public discovery reads only the terminal locator of a sealed publication.
#[test]
fn cold_discovery_leaves_the_private_publication_unavailable() {
    let file = include_bytes!("fixtures/v2/P8/snapshot-recipient/publication.bin");
    let mut requests = Vec::new();
    let mut reader = SnapshotReader::new(file.len() as u64, BOUNDS, |at: u64, out: &mut [u8]| {
        requests.push((at, out.len()));
        transport(file, at, out)
    });
    assert!(matches!(
        reader.open(BootstrapRead::Exact, None),
        Err(SnapshotError::NotPublished)
    ));
    assert_eq!(requests, [(file.len() as u64 - 11, 11)]);
}

#[test]
fn native_writer_reproduces_the_reference_close_from_existing_layout_receipts() {
    let mut read = SnapshotReader::new(FILE.len() as u64, BOUNDS, |at: u64, out: &mut [u8]| {
        transport(FILE, at, out)
    });
    let catalog = read.open(BootstrapRead::Exact, Some(digest(PIN))).unwrap();
    let selection = read.select(&catalog, None).unwrap().unwrap();
    let prefix =
        (selection.binding().manifest.start + selection.binding().manifest.encoded) as usize;
    let offer = SnapshotOffer {
        binding: selection.binding(),
        dataset: selection.dataset(),
        position: (0, 2),
    };
    let writer = SnapshotWriter::new(Vec::new(), prefix as u64, 4096).unwrap();
    let (bytes, pin) = writer.publish(&[offer]).unwrap();
    assert_eq!(&bytes[..4], &[0x87, 1, 2, 3]);
    assert_eq!(pin, digest(PIN));
    assert_eq!(&FILE[prefix..], bytes);
    // Read the explicit candidate as well as the direct default through the
    // same bounded source and repeat with a withheld deciding catalog page.
    let selector = Some(SnapshotSelector::State(
        ProjectionVariant::Visible,
        selection.binding().state,
    ));
    assert_eq!(
        read.select(&catalog, selector).unwrap().unwrap().dataset(),
        selection.dataset()
    );
    let mut missing = SnapshotReader::new(FILE.len() as u64, BOUNDS, |at: u64, out: &mut [u8]| {
        if at == catalog.directory().start {
            Ok(None)
        } else {
            transport(FILE, at, out)
        }
    });
    assert!(matches!(
        missing.select(&catalog, selector),
        Err(SnapshotError::Withheld)
    ));
    assert!(
        read.select(
            &catalog,
            Some(SnapshotSelector::State(ProjectionVariant::Visible, [0; 32]))
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn packed_native_reads_share_the_decode_allowance_and_reuse_one_physical_read() {
    let occurrence = SnapshotOccurrence {
        start: 11,
        encoded: 1357,
        decoded: 2018,
        segment: 0,
        position: 0,
        predecessor: digest("e9dc54662899695160ab279ede7b16ce9807b2d696e097645943288916e3fedc"),
        identifier: digest("e49263fee5ea3e8187a4b41ee82c7ae27b19048921b43163aca382ae8614d998"),
    };
    for (limit, encoded_limit, expected_requests) in [
        (2017, 1357, 0),
        (2450, 1356, 0),
        (2449, 1357, 1),
        (2450, 1357, 1),
    ] {
        let name = ValueName::of(FILE);
        let callbacks = std::cell::Cell::new(0);
        let first = ValueName::of(&FILE[..FILE.len() / 2]);
        let second = ValueName::of(&FILE[FILE.len() / 2..]);
        let source = DeclaredSnapshot::new(
            name,
            SnapshotMember {
                frame: occurrence,
                member: Some(0),
            },
            PACK.len() as u64,
            None,
            |object, at: u64, out: &mut [u8]| {
                callbacks.set(callbacks.get() + 1);
                assert_eq!(object, SnapshotStorage::Carrier);
                transport(PACK, at, out)
            },
            |unit| {
                [first, second]
                    .iter()
                    .position(|n| *n == unit)
                    .map(|member| SnapshotMember {
                        frame: occurrence,
                        member: Some(member + 1),
                    })
            },
        );
        let mut reader = SnapshotReader::new(
            FILE.len() as u64,
            SnapshotBounds {
                decoded: limit,
                per_encoded_frame: encoded_limit,
                ..BOUNDS
            },
            source,
        );
        // Reject an oversized logical native extent before reading the containing
        // pack, even though the pack's physical and decoded sizes are admitted.
        let refused = reader.read_block(
            SnapshotLocation {
                digest: [0; 32],
                start: 0,
                encoded: encoded_limit + 1,
                decoded: 2,
            },
            SnapshotRole::Block,
        );
        assert!(matches!(refused, Err(SnapshotError::Capacity)));
        assert_eq!(reader.traffic(), SnapshotTraffic::default());
        assert_eq!(callbacks.get(), 0);
        let selected = reader
            .open(BootstrapRead::Prefetch, Some(digest(PIN)))
            .and_then(|c| reader.select(&c, None));
        if limit == 2450 && encoded_limit == 1357 {
            assert_eq!(selected.unwrap().unwrap().counts(), [3, 1, 0]);
        } else {
            assert!(matches!(selected, Err(SnapshotError::Capacity)));
        }
        assert_eq!(reader.traffic().requests, expected_requests);
        assert_eq!(callbacks.get(), expected_requests);
    }
}

#[test]
fn competing_offers_reopen_by_selector_within_the_publication_page_budget() {
    let source = include_bytes!("fixtures/v2/proposals/snapshot-publication/competing.bin");
    let mut reader = SnapshotReader::new(source.len() as u64, BOUNDS, |at, out: &mut [u8]| {
        transport(source, at, out)
    });
    let catalog = reader
        .open(
            BootstrapRead::Exact,
            Some(digest(
                "b7e01ebe8f5b0dd49a59d1633e7bbc9bc368b9598b635fb866c510d65a4e1b6f",
            )),
        )
        .unwrap();
    let mut offers = Vec::new();
    for hex in [
        "3682d4a2b41a8b66f0e0e0dddd45e3dea4ee568677e326b65c3f3a60a9843f65",
        "a5d927ed93eeea5ac28979c48eae15251037197d082507b44f5a53d85c3f37cc",
    ] {
        let selected = reader
            .select(
                &catalog,
                Some(SnapshotSelector::Manifest(
                    ProjectionVariant::Visible,
                    digest(hex),
                )),
            )
            .unwrap()
            .unwrap();
        assert_eq!(selected.binding().manifest.digest, digest(hex));
        assert_eq!(selected.counts(), [3, 1, 0]);
        for variant in [ProjectionVariant::Visible, ProjectionVariant::Whole] {
            let mut binding = selected.binding();
            binding.variant = variant;
            offers.push(SnapshotOffer {
                binding,
                dataset: selected.dataset(),
                position: (0, 2),
            });
        }
    }
    // Four competing offers produce eight distinct keys. A 171-byte cap
    // admits binary branches for this inventory; 170 cannot reduce its level.
    for limit in [512, 171, 170] {
        let mut file = source.to_vec();
        let writer = SnapshotWriter::new(&mut file, source.len() as u64, limit).unwrap();
        let start = writer.position() as usize;
        let result = writer.publish(&offers);
        if limit == 170 {
            assert!(matches!(result, Err(SnapshotError::Capacity)));
            assert_eq!(file.len(), start);
            continue;
        }
        let (_, pin) = result.unwrap();
        let mut remaining = &file[start..];
        while let Some(item) = purrdf_gts::v2::Item::first(remaining).unwrap() {
            let Some(frame) = item.frame().unwrap() else {
                break;
            };
            let mut field = frame.field(purrdf_gts::v2::FrameField::Payload);
            assert!(
                purrdf_lex::cbor::head::read_bytes(&mut field)
                    .unwrap()
                    .len() as u64
                    <= limit
            );
            remaining = &remaining[item.bytes().len()..];
        }
        for offer in &offers {
            let b = offer.binding;
            let preferred = offers
                .iter()
                .find(|o| o.binding.variant == b.variant)
                .unwrap()
                .binding;
            for (selector, binding) in [
                (SnapshotSelector::Manifest(b.variant, b.manifest.digest), b),
                (
                    SnapshotSelector::Dataset(b.variant, offer.dataset),
                    preferred,
                ),
                (SnapshotSelector::State(b.variant, b.state), preferred),
            ] {
                let mut reader =
                    SnapshotReader::new(file.len() as u64, BOUNDS, |at, out: &mut [u8]| {
                        transport(&file, at, out)
                    });
                let catalog = reader.open(BootstrapRead::Exact, Some(pin)).unwrap();
                assert_eq!(catalog.default_binding(), Some(offers[0].binding));
                assert_eq!(
                    reader
                        .select(&catalog, Some(selector))
                        .unwrap()
                        .unwrap()
                        .binding(),
                    binding
                );
            }
        }
    }
}

#[test]
fn a_rejected_manifest_spends_no_block_or_decode_capacity_without_a_read() {
    let callbacks = std::cell::Cell::new(0);
    let source = |at: u64, out: &mut [u8]| {
        callbacks.set(callbacks.get() + 1);
        transport(FILE, at, out)
    };
    // The root is 213 encoded bytes, and its following commit is 114 bytes.
    // Cold discovery learns both lengths only after fetching the closing segment.
    for encoded in [212, 213] {
        let mut reader = SnapshotReader::new(
            FILE.len() as u64,
            SnapshotBounds {
                per_encoded_frame: encoded,
                ..BOUNDS
            },
            source,
        );
        let close = reader.open(BootstrapRead::Exact, Some(digest(PIN)));
        assert_eq!(reader.traffic().requests, 2);
        if encoded == 212 {
            assert!(matches!(close, Err(SnapshotError::Capacity)));
            assert_eq!(reader.traffic().decoded, 0);
        } else {
            assert_eq!(close.unwrap().publication(), digest(PIN));
        }
    }
    let mut opener = SnapshotReader::new(FILE.len() as u64, BOUNDS, source);
    let catalog = opener
        .open(BootstrapRead::Exact, Some(digest(PIN)))
        .unwrap();
    let location = catalog.default_binding().unwrap().manifest;
    callbacks.set(0);
    for limits in [
        SnapshotBounds {
            blocks: 0,
            ..BOUNDS
        },
        SnapshotBounds {
            physical: location.encoded - 1,
            ..BOUNDS
        },
        SnapshotBounds {
            per_frame: location.decoded - 1,
            ..BOUNDS
        },
    ] {
        let mut reader = SnapshotReader::new(FILE.len() as u64, limits, source);
        let result = reader.select(&catalog, None);
        assert!(matches!(result, Err(SnapshotError::Capacity)));
        assert_eq!(reader.traffic(), SnapshotTraffic::default());
        assert_eq!(callbacks.get(), 0);
    }
    let mut reader = SnapshotReader::new(
        FILE.len() as u64,
        SnapshotBounds {
            blocks: 1,
            requests: 1,
            physical: location.encoded,
            decoded: location.decoded,
            ..BOUNDS
        },
        source,
    );
    assert!(matches!(
        reader.read_block(
            SnapshotLocation {
                encoded: 0,
                ..location
            },
            SnapshotRole::Block
        ),
        Err(SnapshotError::Extent)
    ));
    assert_eq!(reader.traffic(), SnapshotTraffic::default());
    assert_eq!(callbacks.get(), 0);
    assert_eq!(
        reader.select(&catalog, None).unwrap().unwrap().counts(),
        [3, 1, 0]
    );
    assert_eq!(reader.traffic().blocks, 1);
    assert_eq!(callbacks.get(), 1);
}

#[test]
fn block_extent_and_terminal_capacity_refusals_preserve_the_sink() {
    let mut reference = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let block = reference.append_block(&[0x80]).unwrap();
    let opener = block.start;
    for extra in [0, 1] {
        let start = u64::MAX - opener - block.encoded + extra;
        let mut writer = SnapshotWriter::new(Vec::new(), start, 4096).unwrap();
        let result = writer.append_block(&[0x80]);
        if extra == 0 {
            assert_eq!(result.unwrap().encoded, block.encoded);
            assert_eq!(writer.position(), u64::MAX);
        } else {
            assert!(matches!(result, Err(SnapshotError::Extent)));
            assert_eq!(writer.into_inner().len() as u64, opener);
        }
    }

    let (published, _) = SnapshotWriter::new(Vec::new(), 0, 4096)
        .unwrap()
        .publish(&[])
        .unwrap();
    let marker = published.len() - 11;
    let distance = u64::from_be_bytes(published[marker + 3..].try_into().unwrap()) as usize;
    let root = purrdf_gts::v2::Item::first(&published[marker - distance + opener as usize..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let decoded =
        purrdf_lex::cbor::head::read_bytes(&mut root.field(purrdf_gts::v2::FrameField::Payload))
            .unwrap()
            .len() as u64;
    for limit in [13, decoded - 1, decoded] {
        let mut sink = Vec::new();
        let writer = SnapshotWriter::new(&mut sink, 0, limit).unwrap();
        let result = writer.publish(&[]);
        if limit == decoded {
            assert_eq!(*result.unwrap().0, published);
        } else {
            assert!(matches!(result, Err(SnapshotError::Capacity)));
            assert_eq!(sink.len() as u64, opener);
        }
    }
}

fn occurrence(
    start: u64,
    encoded: u64,
    decoded: u64,
    position: u64,
    predecessor: &str,
    id: &str,
) -> SnapshotMember {
    SnapshotMember {
        frame: SnapshotOccurrence {
            start,
            encoded,
            decoded,
            segment: 0,
            position,
            predecessor: digest(predecessor),
            identifier: digest(id),
        },
        member: None,
    }
}

#[test]
fn loose_recipe_and_external_transports_recover_the_same_frozen_row() {
    let object = ValueName::of(FILE);
    let units = [
        (
            digest("19880d57b5026d8a9e5f28a0b3fbeb99b4fa8858bb8c735227574939812f056f"),
            occurrence(
                11,
                1022,
                905,
                0,
                "e9dc54662899695160ab279ede7b16ce9807b2d696e097645943288916e3fedc",
                "6a647beb3d29b768c315cbac4436b44b3c2651af7acf95df2341836acdeaf6e6",
            ),
        ),
        (
            digest("320dbae5095b8f43ca6265b91a31a34bd5aa8f22441e7ede2872b2ea51fc8fb7"),
            occurrence(
                1033,
                1023,
                906,
                1,
                "6a647beb3d29b768c315cbac4436b44b3c2651af7acf95df2341836acdeaf6e6",
                "a360648371a5c2a489182b5ae0126ce698b82ff454e018b48484f7e8509d7afc",
            ),
        ),
    ];
    let row = SnapshotLocation {
        digest: digest("ddf601226c90ba6e5ba8e2c7e59bc4ff70a7440b2352aab705281700de7d0117"),
        start: 255,
        encoded: 90,
        decoded: 11,
    };
    for (carrier, declaration, per_request, requests, physical, decoded) in [
        (
            include_bytes!("fixtures/v2/proposals/snapshot-publication/object-inline.bin")
                .as_slice(),
            occurrence(
                11,
                1930,
                1811,
                0,
                "e9dc54662899695160ab279ede7b16ce9807b2d696e097645943288916e3fedc",
                "c803b4ba27c786f964d66dc1faeaa0711fc4bb06440fa39897296259e86d7f51",
            ),
            1930,
            1,
            1930,
            2254,
        ),
        (
            include_bytes!("fixtures/v2/proposals/snapshot-publication/object-recipe.bin")
                .as_slice(),
            occurrence(
                2056,
                198,
                77,
                2,
                "a360648371a5c2a489182b5ae0126ce698b82ff454e018b48484f7e8509d7afc",
                "bfabe433318251f71150b6e148751a44b3756ef34177dd780435ca5886519587",
            ),
            1023,
            5,
            4288,
            4142,
        ),
        (
            include_bytes!("fixtures/v2/proposals/snapshot-publication/object-external.bin")
                .as_slice(),
            occurrence(
                11,
                120,
                0,
                0,
                "e9dc54662899695160ab279ede7b16ce9807b2d696e097645943288916e3fedc",
                "bb74a9fb595cb5117e5ac1c230c90c2cb92200c4a57df04fac5117ca68eda3e1",
            ),
            420,
            5,
            942,
            443,
        ),
    ] {
        let source = DeclaredSnapshot::new(
            object,
            declaration,
            carrier.len() as u64,
            Some(object.length),
            |storage, at, out: &mut [u8]| match storage {
                SnapshotStorage::Carrier => transport(carrier, at, out),
                SnapshotStorage::External(name) => {
                    assert_eq!(name, object);
                    transport(FILE, at, out)
                }
            },
            |unit| {
                units
                    .iter()
                    .find(|(d, _)| *d == unit.digest)
                    .map(|(_, m)| *m)
            },
        );
        let mut reader = SnapshotReader::new(
            object.length,
            SnapshotBounds {
                per_request,
                ..BOUNDS
            },
            source,
        );
        let catalog = reader
            .open(BootstrapRead::Prefetch, Some(digest(PIN)))
            .unwrap();
        let selected = reader.select(&catalog, None).unwrap().unwrap();
        assert_eq!(
            selected.binding().manifest.digest,
            digest("a5d927ed93eeea5ac28979c48eae15251037197d082507b44f5a53d85c3f37cc")
        );
        let block = reader.read_block(row, SnapshotRole::Block).unwrap();
        assert_eq!(block.body(), [0x83, 3, 2, 0x81, 0x84, 3, 2, 1, 0]);
        let usage = reader.traffic();
        assert_eq!(
            (usage.requests, usage.physical, usage.decoded),
            (requests, physical, decoded)
        );
    }
}

#[test]
fn whole_and_incremental_reads_keep_source_states_and_validate_the_observed_close() {
    use purrdf_gts::v2::forward::{Event, Stream};
    use purrdf_gts::v2::{IndexStorageItem, IndexStorageProblem, ReadCapacity, ReadGraph, read};
    let source = include_bytes!("fixtures/v2/proposals/snapshot-publication/source.bin");
    let mut appended = [source.as_slice(), FILE].concat();
    let end = appended.len() as u64;
    // The distinct trailing segment contributes a blob and cannot recreate the original state.
    let mut trailing = purrdf_gts::v2::SegmentWriter::new(&mut appended).unwrap();
    trailing.add_blob(b"after publication", None).unwrap();
    let last_state = trailing.add_commit().unwrap();
    for valid in [true, false] {
        if !valid {
            appended[end as usize - 1] ^= 1;
        }
        let ReadGraph::Second(graph) = read(&appended, ReadCapacity::default()).unwrap() else {
            panic!("generation two");
        };
        let state = digest("554eb5e79a31d24a6e915dd0a32568bce2d3b950dd8da4f014ffb36fba1a1d62");
        assert_eq!(
            graph
                .read_state(&state)
                .unwrap()
                .unwrap()
                .rdf
                .lines()
                .count(),
            1
        );
        assert_eq!(graph.rdf.lines().count(), 1);
        assert!(graph.read_state(&last_state).unwrap().is_some());
        assert!(
            graph
                .blobs
                .iter()
                .any(|blob| blob.bytes.as_ref() == b"after publication")
        );
        assert_eq!(graph.left_out, 0);
        let mut publications = Vec::new();
        let mut stream = Stream::new(ReadCapacity::default());
        for part in appended.chunks(13) {
            stream
                .feed(part, |event| {
                    if let Event::SnapshotPublication { end, catalog, .. } = event {
                        publications.push((end, catalog));
                    }
                })
                .unwrap();
        }
        assert_eq!(graph.snapshot_publications, publications);
        if valid {
            assert_eq!(publications.len(), 1);
            assert_eq!(
                (publications[0].0, publications[0].1.publication()),
                (end, digest(PIN))
            );
            assert_eq!(graph.index_storage_findings, []);
            assert!(graph.read_state(&digest(PIN)).unwrap().is_some());
        } else {
            assert_eq!(publications, []);
            assert!(
                graph
                    .index_storage_findings
                    .iter()
                    .any(|f| f.item == IndexStorageItem::SnapshotLocator
                        && f.problem == IndexStorageProblem::ClaimMismatch)
            );
        }
    }
}

#[test]
fn locator_placement_follows_the_current_extent_and_each_locators_kind() {
    use purrdf_gts::v2::IndexStorageItem::{Locator, Offsets, SnapshotLocator};
    use purrdf_gts::v2::IndexStorageProblem::{ClaimMismatch, Misplaced};
    use purrdf_gts::v2::forward::{Event, Stream};
    use purrdf_gts::v2::{ReadCapacity, ReadGraph, read};
    let snapshot = [0x82, 6, 0x1b, 0, 0, 0, 0, 0, 0, 0, 11];
    let mut locator = snapshot;
    locator[1] = 3;
    let offsets: &[u8] = &[0x82, 4, 0x81, 11];
    for (complete, extra, expected) in [
        (
            false,
            vec![snapshot.as_slice()],
            vec![(1, SnapshotLocator, Misplaced)],
        ),
        (
            false,
            vec![&snapshot, &locator],
            vec![(1, SnapshotLocator, Misplaced), (2, Locator, Misplaced)],
        ),
        (
            false,
            vec![&locator, &snapshot],
            vec![(1, Locator, Misplaced), (2, SnapshotLocator, Misplaced)],
        ),
        (
            true,
            vec![&locator],
            vec![(3, SnapshotLocator, Misplaced), (4, Locator, Misplaced)],
        ),
        (
            true,
            vec![offsets],
            vec![(3, SnapshotLocator, Misplaced), (4, Offsets, Misplaced)],
        ),
        (
            false,
            vec![offsets, &locator],
            vec![(2, Locator, ClaimMismatch)],
        ),
    ] {
        let mut file = if complete { FILE } else { &FILE[..11] }.to_vec();
        for item in extra {
            file.extend_from_slice(item);
        }
        file.extend_from_slice(&FILE[..11]);
        let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
            panic!("generation two");
        };
        assert_eq!(graph.snapshot_publications.first().map(|p| p.0), None);
        let whole: Vec<_> = graph
            .index_storage_findings
            .iter()
            .map(|f| (f.position, f.item, f.problem))
            .collect();
        assert_eq!(whole, expected);
        let mut live = Vec::new();
        let mut publications = Vec::new();
        let mut stream = Stream::new(ReadCapacity::default());
        for part in file.chunks(7) {
            stream
                .feed(part, |e| match e {
                    Event::Storage { finding, .. } => {
                        live.push((finding.position, finding.item, finding.problem));
                    }
                    Event::SnapshotPublication { end, .. } => publications.push(end),
                    _ => {}
                })
                .unwrap();
        }
        assert_eq!(
            publications.as_slice(),
            complete.then_some(FILE.len() as u64).as_slice()
        );
        assert_eq!(live, expected);
    }
}

#[test]
fn an_incomplete_snapshot_locator_only_contributes_a_torn_tail() {
    use purrdf_gts::v2::forward::{Event, PointChange, ResultCursor, Stream, Tail};
    use purrdf_gts::v2::{FramingDamage, ReadCapacity, ReadGraph, read};
    let marker = FILE.len() - 11;
    for length in 1..11 {
        let prefix = &FILE[..marker + length];
        let ReadGraph::Second(graph) = read(prefix, ReadCapacity::default()).unwrap() else {
            panic!("generation two");
        };
        assert_eq!(
            graph.framing_tail,
            Some(FramingDamage::TornTail {
                offset: marker,
                length
            })
        );
        assert_eq!(graph.index_storage_findings, []);
        assert_eq!(graph.snapshot_publications.first().map(|p| p.0), None);
        let mut stream = Stream::new(ReadCapacity::default());
        for part in prefix.chunks(7) {
            stream
                .feed(part, |event| {
                    assert!(!matches!(
                        event,
                        Event::SnapshotPublication { .. } | Event::Storage { .. }
                    ));
                })
                .unwrap();
        }
        let end = stream
            .result_delta(true, &mut ResultCursor::default(), |_| {})
            .unwrap();
        assert!(end.iter().any(|change| change
            == PointChange::Tail(Some(Tail::Torn {
                offset: marker as u64,
                length: length as u64
            }))));
        assert!(!end.iter().any(|change| matches!(
            change,
            PointChange::ProjectedStorage {
                finding: Some(_),
                ..
            }
        )));
    }
}

#[test]
fn a_locator_with_an_unchecked_root_reports_only_observed_disagreements() {
    use purrdf_gts::v2::forward::{Event, Stream};
    use purrdf_gts::v2::{
        FrameField, IndexStorageItem, IndexStorageProblem, Item, ReadCapacity, ReadGraph, read,
    };
    let marker = FILE.len() - 11;
    let distance = u64::from_be_bytes(FILE[marker + 3..].try_into().unwrap()) as usize;
    let root = Item::first(&FILE[marker - distance + 11..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let size = purrdf_lex::cbor::head::read_bytes(&mut root.field(FrameField::Payload))
        .unwrap()
        .len() as u64;
    for (stored, decoded) in [(1024, size), (1024, size - 1), (0, 1024)] {
        let mut limits = ReadCapacity::default();
        limits.payload.stored_bytes_per_frame = stored;
        limits.payload.decoded_bytes_per_frame = decoded;
        for correct_target in [true, false] {
            let mut file = FILE.to_vec();
            if !correct_target {
                file[marker + 10] ^= 1;
            }
            file.extend_from_slice(&FILE[..11]); // Settle the preceding segment.
            let ReadGraph::Second(graph) = read(&file, limits).unwrap() else {
                panic!("generation two");
            };
            let expected: Vec<_> = (!correct_target)
                .then_some((3, IndexStorageProblem::ClaimMismatch))
                .into_iter()
                .collect();
            let problems: Vec<_> = graph
                .index_storage_findings
                .iter()
                .filter(|f| f.item == IndexStorageItem::SnapshotLocator)
                .map(|f| (f.position, f.problem))
                .collect();
            assert_eq!(
                problems, expected,
                "whole {stored} {decoded} {correct_target}"
            );
            let published = usize::from(correct_target && stored >= size && decoded >= size);
            assert_eq!(graph.snapshot_publications.len(), published);
            let mut stream = Stream::new(limits);
            let mut problems = Vec::new();
            let mut publications = 0;
            for part in file.chunks(13) {
                stream
                    .feed(part, |event| match event {
                        Event::SnapshotPublication { .. } => publications += 1,
                        Event::Storage { finding, .. }
                            if finding.item == IndexStorageItem::SnapshotLocator =>
                        {
                            problems.push((finding.position, finding.problem));
                        }
                        _ => {}
                    })
                    .unwrap();
            }
            assert_eq!(
                problems, expected,
                "stream {stored} {decoded} {correct_target}"
            );
            assert_eq!(publications, published);
        }
    }
}

#[test]
fn registry_controls_the_native_type_and_critical_flag() {
    use core::num::NonZeroU64;
    use purrdf_gts::v2::{
        FrameType, Header, Item, MalformedReason, PayloadBudget, PayloadCapacity,
    };
    let opener = Item::first(FILE).unwrap().unwrap();
    let predecessor = Header::decode(opener).unwrap().identifier().unwrap();
    let item = Item::first(&FILE[opener.bytes().len()..]).unwrap().unwrap();
    for (registry, critical, kind, malformed) in [
        (3, false, Some(FrameType::Snapshot), None),
        (4, false, Some(FrameType::Snapshot), None),
        (
            3,
            true,
            Some(FrameType::Snapshot),
            Some(MalformedReason::ForbiddenCombination),
        ),
        (2, false, None, Some(MalformedReason::ForbiddenCombination)),
        (2, true, None, Some(MalformedReason::ForbiddenCombination)),
    ] {
        let mut bytes = item.bytes().to_vec();
        bytes[3] = if critical { 0xf5 } else { 0xf4 };
        // Setting the critical bit also changes the identifier. This assertion
        // concerns the registered envelope and unknown-type findings before linking.
        let frame = Item::first(&bytes)
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let mut budget = PayloadBudget::new(PayloadCapacity {
            stored_bytes_per_frame: 4096,
            decoded_bytes_per_frame: 4096,
            decoded_bytes_per_read: 4096,
        });
        let check = frame
            .check(
                &predecessor,
                None,
                NonZeroU64::new(registry).unwrap(),
                &mut budget,
            )
            .unwrap();
        assert_eq!(check.kind, kind);
        assert_eq!(check.unknown_type, None);
        assert_eq!(check.malformed.map(|cause| cause.reason), malformed);
    }
}
