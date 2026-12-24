// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native snapshot corpus interoperation and cumulative physical capacity.

use purrdf_gts::v2::ValueName;
use purrdf_gts::v2::snapshot::{
    BootstrapRead, DeclaredSnapshot, ObjectRead, ProjectionVariant, SnapshotBounds, SnapshotError,
    SnapshotLocation, SnapshotMember, SnapshotOccurrence, SnapshotOffer, SnapshotRangeInput,
    SnapshotReader, SnapshotRole, SnapshotSelector, SnapshotStorage, SnapshotTraffic,
    SnapshotWriter,
};
use std::io;

const FILE: &[u8] = include_bytes!("fixtures/v2/proposals/snapshot-publication/standalone.bin");
const PACK: &[u8] = include_bytes!("golden/snapshot/object-pack.bin");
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
fn range_replies_authorize_each_read_and_pin_the_physical_bytes() {
    use purrdf_gts::v2::snapshot::{HttpContentRange, HttpObject, HttpRead};
    let export = HttpObject::new(FILE, "reader");
    let granted = |audience: &str| audience == "reader";
    let metadata = export.reply(
        HttpRead {
            head: true,
            ..HttpRead::default()
        },
        0,
        granted,
    );
    assert_eq!(
        (metadata.status, metadata.length, metadata.body.len()),
        (200, FILE.len(), 0)
    );
    let reader = HttpRead {
        range: Some("bytes=255-344"),
        if_match: metadata.etag,
        ..HttpRead::default()
    };
    let hit = export.reply(reader, 90, granted);
    assert_eq!(hit.status, 206);
    assert_eq!(
        hit.content_range,
        Some(HttpContentRange::Slice(255, 344, FILE.len()))
    );
    assert_eq!(hit.body, &FILE[255..345]);
    assert_eq!(export.reply(reader, 89, granted).status, 503);
    let replacement = HttpObject::new(&FILE[..345], "reader");
    let stale = replacement.reply(reader, 90, granted);
    assert_eq!(stale.status, 412);
    assert_ne!(metadata.etag, stale.etag);
    assert_eq!(export.reply(reader, 90, granted).body, hit.body);
    let private = HttpObject::new(&FILE[..345], "private");
    let undeclared = HttpObject::new(FILE, "");
    let head = HttpRead {
        head: true,
        ..HttpRead::default()
    };
    for denied in [
        undeclared.reply(head, 0, |_| true),
        undeclared.reply(reader, 90, |_| true),
        private.reply(head, 0, granted),
        private.reply(reader, 90, granted),
        export.reply(reader, 90, |_| false),
        export.reply(head, 0, |_| false),
    ] {
        assert_eq!(
            (
                denied.status,
                denied.etag,
                denied.content_range,
                denied.length,
                denied.body.len()
            ),
            (404, None, None, 0, 0)
        );
    }
    let suffix = HttpRead {
        range: Some("bytes=-11"),
        if_range: metadata.etag,
        ..HttpRead::default()
    };
    assert_eq!(export.reply(suffix, 11, granted).body, &FILE[1800..]);
    let full = replacement.reply(suffix, 345, granted);
    assert_eq!(full.status, 200);
    assert_eq!(full.body, &FILE[..345]);
    assert_eq!(
        export
            .reply(
                HttpRead {
                    range: Some("bytes"),
                    ..reader
                },
                FILE.len(),
                granted
            )
            .status,
        416
    );
    assert_eq!(
        export
            .conditional_reply(reader, metadata.etag, 0, granted)
            .status,
        304
    );
    assert_eq!(
        export
            .conditional_reply(reader, metadata.etag, 0, |_| false)
            .status,
        404
    );
    let past = HttpRead {
        range: Some("bytes=1811-"),
        ..reader
    };
    let unsatisfied = export.reply(past, 90, granted);
    assert_eq!(unsatisfied.status, 416);
    assert_eq!(
        unsatisfied.content_range,
        Some(HttpContentRange::Unsatisfied(FILE.len()))
    );
    assert_eq!(
        export
            .reply(
                HttpRead {
                    range: Some("bytes=1810-"),
                    ..reader
                },
                1,
                granted
            )
            .body,
        &FILE[1810..]
    );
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
        predecessor: digest("5c2216fae2b497ee150b791298d8f05a44da828ce01bbef50ef0de41e730068d"),
        identifier: digest("a848dc6d5526c03703c7795be5807718bb6b1d8529a16c820c6593fb5a9c1403"),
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
    // The two complete publication segments relocate without their source prefix.
    let source = &include_bytes!("fixtures/v2/proposals/snapshot-publication/competing.bin")[346..];
    assert!(source.starts_with(FILE));
    let purrdf_gts::v2::ReadGraph::Second(graph) =
        purrdf_gts::v2::read(source, purrdf_gts::v2::ReadCapacity::default()).unwrap()
    else {
        panic!("generation two")
    };
    graph.require_current_registry().unwrap();
    assert_eq!(graph.snapshot_publications.len(), 2);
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

fn assert_object_reads<R: SnapshotRangeInput>(
    source: impl Fn(bool) -> R,
    row: SnapshotLocation,
    declaration: SnapshotMember,
    nested: Option<ObjectRead>,
) {
    let mut trace = Vec::new();
    let mut traffic = SnapshotTraffic::default();
    let result = source(true).range_recorded(
        row.start,
        row.encoded,
        BOUNDS,
        &mut traffic,
        Some(&mut trace),
    );
    assert!(matches!(result, Err(SnapshotError::Withheld)));
    assert_eq!(trace, [ObjectRead::Carrier(declaration, false)]);

    trace.clear();
    let bytes = source(false)
        .range_recorded(
            row.start,
            row.encoded,
            BOUNDS,
            &mut traffic,
            Some(&mut trace),
        )
        .unwrap();
    assert_eq!(bytes, FILE[255..345]);
    let mut expected = vec![ObjectRead::Carrier(declaration, true)];
    expected.extend(nested);
    assert_eq!(trace, expected);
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
                "5c2216fae2b497ee150b791298d8f05a44da828ce01bbef50ef0de41e730068d",
                "0dce7d4bee272a73fb49ae52579c918bc441bda2c334aacdd950d8f9e78c72fa",
            ),
        ),
        (
            digest("320dbae5095b8f43ca6265b91a31a34bd5aa8f22441e7ede2872b2ea51fc8fb7"),
            occurrence(
                1033,
                1023,
                906,
                1,
                "0dce7d4bee272a73fb49ae52579c918bc441bda2c334aacdd950d8f9e78c72fa",
                "e979de982a0e9e4d9e6a6cb18dd605ce645a8eb6e11d1bd4ad037683c1e53c3e",
            ),
        ),
    ];
    let row = SnapshotLocation {
        digest: digest("ddf601226c90ba6e5ba8e2c7e59bc4ff70a7440b2352aab705281700de7d0117"),
        start: 255,
        encoded: 90,
        decoded: 11,
    };
    for (carrier, declaration, per_request, requests, physical, decoded, nested) in [
        (
            include_bytes!("golden/snapshot/object-inline.bin").as_slice(),
            occurrence(
                11,
                1930,
                1811,
                0,
                "5c2216fae2b497ee150b791298d8f05a44da828ce01bbef50ef0de41e730068d",
                "705d903a7a63f2cbc3b92ab706b687966dac63cd0b8eedeec3cdf6481cecb5e6",
            ),
            1930,
            1,
            1930,
            2254,
            None,
        ),
        (
            include_bytes!("golden/snapshot/object-recipe.bin").as_slice(),
            occurrence(
                2056,
                198,
                77,
                2,
                "e979de982a0e9e4d9e6a6cb18dd605ce645a8eb6e11d1bd4ad037683c1e53c3e",
                "2e7204510052367ab30e7b221f848737000b2bdfb536b24bcbab68915b0d2add",
            ),
            1023,
            5,
            4288,
            4142,
            Some(ObjectRead::Carrier(units[0].1, true)),
        ),
        (
            include_bytes!("golden/snapshot/object-external.bin").as_slice(),
            occurrence(
                11,
                120,
                0,
                0,
                "5c2216fae2b497ee150b791298d8f05a44da828ce01bbef50ef0de41e730068d",
                "ed4c29c64c6a5bd6dada9c5d5f98574b281c56f9366989f5f0ea1aa788bd5889",
            ),
            420,
            5,
            942,
            443,
            Some(ObjectRead::External(object, 255, 90, true)),
        ),
    ] {
        let source = |withhold: bool| {
            DeclaredSnapshot::new(
                object,
                declaration,
                carrier.len() as u64,
                Some(object.length),
                move |storage, at, out: &mut [u8]| match storage {
                    _ if withhold => Ok(None),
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
            )
        };
        assert_object_reads(source, row, declaration, nested);
        let mut reader = SnapshotReader::new(
            object.length,
            SnapshotBounds {
                per_request,
                ..BOUNDS
            },
            source(false),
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
    let mut appended = include_bytes!("golden/snapshot/publication.bin").to_vec();
    let pin = digest("c4658f4342b3f9a5cce130cf5029243e05f4457e2fd581b62cf64ffdb02afcfe");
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
        graph.require_current_registry().unwrap();
        let state = digest("e1ee70b3e4998803c4da4c160166ea2863247382c3044283822de594ccd494a5");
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
                (end, pin)
            );
            assert_eq!(graph.index_storage_findings, []);
            assert!(graph.read_state(&pin).unwrap().is_some());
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

fn catalog_with_large_payload() -> (
    Vec<u8>,
    [u8; 32],
    SnapshotLocation,
    SnapshotLocation,
    Vec<u8>,
) {
    use purrdf_gts::v2::snapshot::SnapshotBinding;
    use purrdf_lex::cbor::head;
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 8192).unwrap();
    let mut body = Vec::new();
    head::write_bytes(&mut body, &[0; 4096]).unwrap();
    let payload = writer.append_block(&body).unwrap();
    // One required primary and its projection for class 64.
    let mut page = vec![
        0x83, 4, 0, 0x82, 0x82, 0x43, 1, 9, 1, 0x84, 1, 2, 0x81, 0x18, 64,
    ];
    payload
        .write_relative(&mut page, writer.position())
        .unwrap();
    page.extend([0x82, 0x44, 2, 64, 9, 1, 0x82, 2]);
    payload
        .write_relative(&mut page, writer.position())
        .unwrap();
    let leaf = writer.append_block(&page).unwrap();
    let mut offers = Vec::new();
    for level in [1, 2] {
        let mut root = vec![0x83, 4, level, 0x81, 0x82, 0x43, 1, 9, 1];
        leaf.write_relative(&mut root, writer.position()).unwrap();
        let catalog = writer.append_block(&root).unwrap();
        let mut manifest = vec![0x88, 0, 1, 0x58, 32];
        manifest.extend([0; 32]);
        manifest.extend([0, 0, 0, 0x86]);
        for family in 0..6 {
            manifest.extend([0x82, family, 0x82, 3, 0x80]);
        }
        manifest.push(0x82);
        head::push_head(&mut manifest, head::UNSIGNED, 1 << 63);
        catalog
            .write_relative(&mut manifest, writer.position())
            .unwrap();
        offers.push(SnapshotOffer {
            binding: SnapshotBinding {
                state: [level; 32],
                variant: ProjectionVariant::Visible,
                manifest: writer.append_block(&manifest).unwrap(),
                authority: None,
            },
            dataset: [0; 32],
            position: (0, u64::from(level)),
        });
    }
    let (bytes, pin) = writer.publish(&offers).unwrap();
    (bytes, pin, leaf, payload, body)
}

/// Only catalog pages have the page ceiling. A future class and a larger
/// opaque payload remain discoverable without implying support for either.
#[test]
fn catalog_capacity_reports_the_deciding_page_or_uncertified_root() {
    use purrdf_gts::v2::snapshot::{CatalogProblem, DescriptorLimits, native::NativeManifest};
    let (bytes, pin, leaf, payload, body) = catalog_with_large_payload();
    let reader = |requests| {
        SnapshotReader::new(
            bytes.len() as u64,
            SnapshotBounds { requests, ..BOUNDS },
            |at, out: &mut [u8]| transport(&bytes, at, out),
        )
    };
    let mut open = reader(16);
    let published = open.open(BootstrapRead::Exact, Some(pin)).unwrap();
    let select = |level| {
        reader(16)
            .select(
                &published,
                Some(SnapshotSelector::State(
                    ProjectionVariant::Visible,
                    [level; 32],
                )),
            )
            .unwrap()
            .unwrap()
    };
    let exact = DescriptorLimits {
        primaries: 1,
        matches: 1,
    };
    assert!(matches!(
        select(2).required_descriptors(&mut reader(2), 64, exact, None),
        Err(SnapshotError::Catalog(CatalogProblem::Fence))
    ));
    let selected = select(1);
    NativeManifest::open(&selected).unwrap();
    let (_, root) = selected.descriptor_catalog().unwrap();
    let found = selected
        .required_descriptors(&mut reader(2), 64, exact, None)
        .unwrap();
    assert_eq!(found.descriptors.len(), 1);
    assert_eq!(found.descriptors[0].payload, payload);
    let certificate = found.certificate.as_ref();
    assert!(matches!(selected.lookup_descriptor(&mut reader(1), 9, 1),
        Err(SnapshotError::DescriptorCapacity(loc)) if loc == leaf));
    for (limits, pin, cert, requests) in [
        (exact, root, None, 1),
        (exact, leaf, certificate, 1),
        (
            DescriptorLimits {
                primaries: 0,
                ..exact
            },
            root,
            None,
            2,
        ),
        (
            DescriptorLimits {
                matches: 0,
                ..exact
            },
            leaf,
            certificate,
            2,
        ),
    ] {
        assert!(matches!(
            selected.required_descriptors(&mut reader(requests), 64, limits, cert),
            Err(SnapshotError::DescriptorCapacity(loc)) if loc == pin
        ));
    }
    let primary = selected
        .lookup_descriptor(&mut reader(2), 9, 1)
        .unwrap()
        .unwrap();
    assert_eq!(primary.descriptor, found.descriptors[0]);
    let block = reader(1).read_block(payload, SnapshotRole::Block).unwrap();
    assert_eq!(block.body(), body);
}

/// Two references may follow a descriptor payload. A third spends no request.
#[test]
fn descriptor_nesting_counts_only_the_references_below_the_payload() {
    use purrdf_gts::v2::snapshot::DescriptorRef;
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let mut location = writer.append_block(&[0x80]).unwrap();
    for _ in 0..3 {
        let mut body = Vec::new();
        location
            .write_relative(&mut body, writer.position())
            .unwrap();
        location = writer.append_block(&body).unwrap();
    }
    let bytes = writer.into_inner();
    let mut reader = SnapshotReader::new(bytes.len() as u64, BOUNDS, |at, out: &mut [u8]| {
        transport(&bytes, at, out)
    });
    let entry = DescriptorRef {
        kind: 9,
        revision: 1,
        coverage: 2,
        payload: location,
    };
    let mut block = entry.read_payload(&mut reader).unwrap();
    let mut withheld = SnapshotReader::new(bytes.len() as u64, BOUNDS, |_, _: &mut [u8]| Ok(None));
    assert!(matches!(
        block.read_child(&mut withheld, 0..block.body().len()),
        Err(SnapshotError::DescriptorWithheld(loc)) if loc.start + loc.encoded == location.start
    ));
    for _ in 0..2 {
        block = block
            .read_child(&mut reader, 0..block.body().len())
            .unwrap();
    }
    assert_eq!(reader.traffic().requests, 3);
    assert!(matches!(
        block.read_child(&mut reader, 0..block.body().len()),
        Err(SnapshotError::Structure)
    ));
    assert_eq!(reader.traffic().requests, 3);
}

/// A later opener can prevent publication without changing the earlier run.
#[test]
fn snapshot_source_checks_every_opener_before_labelling() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::v2::snapshot::ProjectionError;
    use purrdf_gts::v2::{ReadCapacity, ReadError, ReadFailure, ReadGraph, SegmentWriter, read};

    let mut first = SegmentWriter::new(Vec::new()).unwrap();
    let state = first.add_commit().unwrap();
    let prefix = first.into_inner();
    let mut tail = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    for registry in [3, 4] {
        tail[3] = registry;
        let wire = [prefix.as_slice(), &tail].concat();
        let ReadGraph::Second(graph) = read(&wire, ReadCapacity::default()).unwrap() else {
            panic!("expected generation two");
        };
        let result = graph.snapshot_projection(
            state,
            ProjectionVariant::Visible,
            Limit::new(0),
            &mut LabellingCapacity::new(1, 0),
        );
        if registry == 3 {
            assert_eq!(result.unwrap().state(), &state);
        } else {
            assert!(matches!(
                result,
                Err(ProjectionError::Read(ReadError { offset, failure: ReadFailure::Registry(4) }))
                    if offset == prefix.len()
            ));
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
