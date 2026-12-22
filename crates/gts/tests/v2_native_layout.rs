// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native family writing, independent source reconstruction and bounded range scans.

use core::num::NonZeroU64;
use purrdf_gts::fixture::visible_snapshot_projection;
use std::io;

use purrdf_gts::v2::SignatureInputs;
use purrdf_gts::v2::snapshot::native::{
    NativeAnswerGrade, NativeGraphScope, NativeManifest, NativePacking, NativePattern,
    NativeTermKey, QuadOrder,
};
use purrdf_gts::v2::snapshot::{
    BootstrapRead, Derivation, DerivationScope, ProjectionVariant, SelectedSnapshot,
    SnapshotBinding, SnapshotBounds, SnapshotError, SnapshotLocation, SnapshotOffer,
    SnapshotProjection, SnapshotRangeInput, SnapshotReader, SnapshotWriter, check_derivation,
};
use purrdf_hash::hex;

const SEVEN: &[u8] = include_bytes!("fixtures/v2/P10/snapshot-native-layout/snapshot.bin");
const SIX: &[u8] = include_bytes!("fixtures/v2/P10/snapshot-native-layout/graph-scoped.bin");
const FALSE: &[u8] = include_bytes!("fixtures/v2/P10/snapshot-native-layout/false-order.bin");
const BOUNDS: SnapshotBounds = SnapshotBounds {
    blocks: 2048,
    requests: 2048,
    physical: 2_000_000,
    decoded: 2_000_000,
    per_request: 65_536,
    range_output: 65_536,
    per_frame: 65_536,
    per_encoded_frame: 65_536,
};

fn source() -> SnapshotProjection {
    visible_snapshot_projection(
        include_bytes!("golden/snapshot/layout-source.bin"),
        "69fedf84769c3f157be56b95bb0004d0546cb406071bb81da942f95794275c5b",
    )
}

#[test]
fn http_discovery_checks_the_immutable_extent_and_tag_before_reading_each_body() {
    use purrdf_gts::v2::snapshot::{HttpRangeResponse, HttpSnapshot};

    struct Reply<'a> {
        status: u16,
        fields: Vec<(&'static str, String)>,
        body: Option<&'a [u8]>,
    }
    impl io::Read for Reply<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.body.as_mut().expect("unadmitted HTTP body").read(out)
        }
    }
    impl HttpRangeResponse for Reply<'_> {
        fn status(&self) -> u16 {
            self.status
        }
        fn headers(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
            self.fields
                .iter()
                .map(|(k, v)| (k.as_bytes(), v.as_bytes()))
        }
    }

    let (bytes, pin) = SnapshotWriter::new(Vec::new(), 0, 4096)
        .unwrap()
        .publish(&[])
        .unwrap();
    let base = (1_u64 << 53) + 1;
    let extent = base + bytes.len() as u64;
    let tag = r#""fixed""#;
    for case in [
        "ok",
        "ignored",
        "moved",
        "extent",
        "short",
        "duplicate",
        "encoded",
        "multipart",
        "withheld",
        "limit",
        "weak",
    ] {
        let limits = SnapshotBounds {
            requests: if case == "limit" { 1 } else { 2 },
            ..BOUNDS
        };
        let requested = if case == "weak" { r#"W/"fixed""# } else { tag };
        let reader = HttpSnapshot::reader(extent, requested.as_bytes(), limits, |request| {
            assert_eq!(request.if_match, tag.as_bytes());
            let (first, last) = (request.first, request.last);
            let slice = &bytes
                [usize::try_from(first - base).unwrap()..=usize::try_from(last - base).unwrap()];
            let mut response = Reply {
                status: 206,
                fields: vec![
                    ("ETag", tag.into()),
                    ("content-range", format!("Bytes {first}-{last}/{extent}")),
                    ("Content-Length", slice.len().to_string()),
                    ("Content-Type", "application/octet-stream".into()),
                ],
                body: None,
            };
            if last == extent - 1 {
                assert_eq!(first, extent - 11);
                response.body = Some(slice);
            } else {
                match case {
                    "ignored" => response.status = 200,
                    "moved" => response.fields[0].1 = r#""changed""#.into(),
                    "extent" => {
                        response.fields[1].1 = format!("bytes {first}-{last}/{}", extent - 1);
                    }
                    "short" => response.body = Some(&slice[..2]),
                    "duplicate" => response
                        .fields
                        .push(("Content-Range", response.fields[1].1.clone())),
                    "encoded" => response.fields.push(("Content-Encoding", "gzip".into())),
                    "multipart" => {
                        response.fields[3].1 = "Multipart/ByteRanges ; boundary=x".into();
                    }
                    "withheld" => response.status = 503,
                    "ok" => response.body = Some(slice),
                    _ => panic!("unadmitted HTTP request"),
                }
            }
            Ok(response)
        });
        if case == "weak" {
            assert!(matches!(reader, Err(SnapshotError::Identity)));
            continue;
        }
        let mut reader = reader.unwrap();
        let result = reader.open(BootstrapRead::Exact, Some(pin));
        assert_eq!(reader.traffic().requests, limits.requests);
        match case {
            "ok" => assert_eq!(result.unwrap().publication(), pin),
            "ignored" => assert!(matches!(result, Err(SnapshotError::HttpStatus(200)))),
            "moved" => assert!(matches!(result, Err(SnapshotError::Identity))),
            "short" => assert!(matches!(
                result,
                Err(SnapshotError::ResponseLength { received: 2, .. })
            )),
            "withheld" => assert!(matches!(result, Err(SnapshotError::Withheld))),
            "limit" => assert!(matches!(result, Err(SnapshotError::Capacity))),
            _ => assert!(matches!(result, Err(SnapshotError::HttpHeaders))),
        }
    }
}

fn range(data: &[u8], deny: Option<u64>) -> SnapshotReader<impl SnapshotRangeInput + '_> {
    bounded_range(data, BOUNDS, deny, |_| {})
}

fn bounded_range<'a>(
    data: &'a [u8],
    bounds: SnapshotBounds,
    deny: Option<u64>,
    mut observed: impl FnMut(u64) + 'a,
) -> SnapshotReader<impl SnapshotRangeInput + 'a> {
    SnapshotReader::new(
        data.len() as u64,
        bounds,
        move |pos: u64, buf: &mut [u8]| -> io::Result<Option<usize>> {
            observed(pos);
            if deny == Some(pos) {
                return Ok(None);
            }
            let at = usize::try_from(pos).unwrap();
            buf.copy_from_slice(&data[at..at + buf.len()]);
            Ok(Some(buf.len()))
        },
    )
}

fn close(data: &[u8], p: &SnapshotProjection, loc: SnapshotLocation) -> (Vec<u8>, [u8; 32]) {
    let out = data.to_vec();
    SnapshotWriter::new(out, data.len() as u64, 4096)
        .unwrap()
        .publish(&[SnapshotOffer {
            binding: SnapshotBinding {
                variant: p.variant(),
                state: *p.state(),
                manifest: loc,
                authority: None,
            },
            dataset: *p.dataset_digest(),
            position: (0, 1),
        }])
        .unwrap()
}

#[test]
fn withheld_descriptor_catalog_allows_certified_core_rows() {
    let source = visible_snapshot_projection(
        include_bytes!("golden/snapshot/counts-source.bin"),
        "6c1ac2a0f3833d1e8201bd88ee126204b9a95270b12ac75659a100508185da91",
    );
    let layout = include_bytes!("fixtures/v2/P10/snapshot-descriptors/scoped-counts.bin");
    let loc = SnapshotLocation {
        start: 2004,
        encoded: 509,
        decoded: 426,
        digest: hex::decode_32("5e8a0119c4007a1f27246c4ca33b134086bc4f4aa7ef5d7ee60f6950c2501f03")
            .unwrap(),
    };
    let (file, pin) = close(layout, &source, loc);
    let catalog_start = loc.start - 197;
    let mut reader = SnapshotReader::new(file.len() as u64, BOUNDS, |at, buf: &mut [u8]| {
        assert!(
            at >= loc.start || at + buf.len() as u64 <= catalog_start,
            "core query read the withheld descriptor catalog"
        );
        let start = usize::try_from(at).unwrap();
        buf.copy_from_slice(&file[start..start + buf.len()]);
        Ok(Some(buf.len()))
    });
    let catalog = reader.open(BootstrapRead::Exact, Some(pin)).unwrap();
    let selection = reader.select(&catalog, None).unwrap().unwrap();
    let (mask, address) = selection.descriptor_catalog().unwrap();
    assert_eq!(
        (mask, address.start, address.encoded, address.decoded),
        (0, catalog_start, 197, 116)
    );
    let manifest = NativeManifest::open(&selection).unwrap();
    let selected = SelectedSnapshot {
        scope: DerivationScope {
            history: [77; 32],
            projection: source.variant(),
            layout_revision: 1,
            families: &[0, 1, 2, 3, 4, 5],
        },
        state: *source.state(),
        manifest: loc.digest,
        dataset: *source.dataset_digest(),
        quad_count: source.quad_count() as u64,
    };
    let rebuilt = manifest
        .reconstruct(&mut reader, selected, &source)
        .unwrap();
    let evidence = check_derivation(
        selected,
        Some(selection.manifest().payload()),
        4096,
        None,
        &SignatureInputs::default(),
        &[],
        Some(&rebuilt),
    )
    .unwrap();
    let result = manifest
        .scan(
            &mut reader,
            &evidence.accepted().unwrap(),
            QuadOrder::Spog,
            NativePattern::default(),
            4,
        )
        .unwrap();
    assert_eq!(result.grade, NativeAnswerGrade::Exact);
    assert_eq!(result.rows.len(), 4);
    check_descriptor_evidence(&file, &selection, address, &result);

    // At zero output the scan has already verified the first matching
    // quad. With one row retained, it verifies a second before stopping.
    for limit in [0, 1] {
        let limited = manifest
            .scan(
                &mut reader,
                &evidence.accepted().unwrap(),
                QuadOrder::Spog,
                NativePattern::default(),
                limit,
            )
            .unwrap();
        assert!(limited.evidence.output_limited);
        assert_eq!(limited.rows.len(), limit);
        check_limited_scan(&file, &selection, &limited, limit as u64 + 1);
    }
}

fn check_descriptor_evidence(
    file: &[u8],
    selection: &purrdf_gts::v2::snapshot::SnapshotSelection,
    address: SnapshotLocation,
    result: &purrdf_gts::v2::snapshot::native::NativeAnswer<[u64; 4]>,
) {
    use purrdf_gts::v2::snapshot::{
        DescriptorEffect, DescriptorFinding, DescriptorInvocation, DescriptorLimits,
        DescriptorOutcome, DescriptorQuery, QueryClass,
    };
    // The same withheld catalog matters only when required discovery has
    // no certificate for the selected manifest and catalog.
    let limits = DescriptorLimits {
        primaries: 0,
        matches: 0,
    };
    let mut available = range(file, None);
    let proof = selection
        .required_descriptors(&mut available, 4, limits, None)
        .unwrap();
    let summary = selection
        .lookup_descriptor(&mut available, 4, 1)
        .unwrap()
        .unwrap();
    let advisory = [summary];
    for (invocation, missing) in [
        (DescriptorInvocation::CoreOnly, None),
        (
            DescriptorInvocation::Required {
                limits,
                certificate: None,
            },
            Some(address),
        ),
        (
            DescriptorInvocation::Required {
                limits,
                certificate: proof.certificate.as_ref(),
            },
            None,
        ),
        (
            DescriptorInvocation::Accelerator(&advisory),
            Some(summary.descriptor.payload),
        ),
    ] {
        let mut denied = range(file, missing.map(|loc| loc.start));
        let mut findings = Vec::new();
        let decision = selection
            .judge_descriptors(
                &mut denied,
                result,
                DescriptorQuery {
                    class: QueryClass::Count,
                    audience: 1,
                    invocation,
                },
                |_, _, _| panic!("no payload is available"),
                |_, effect| findings.push(effect),
            )
            .unwrap();
        assert_eq!(denied.traffic().requests, u64::from(missing.is_some()));
        assert_eq!(
            decision.lower_bound,
            (missing == Some(address)).then_some(4)
        );
        assert_eq!(
            decision.outcome,
            if missing == Some(address) {
                DescriptorOutcome::Incomplete
            } else {
                DescriptorOutcome::Exact
            }
        );
        assert_eq!(
            findings,
            missing
                .map(|loc| DescriptorEffect::Finding(DescriptorFinding::Withheld(loc)))
                .as_slice()
        );
    }
    let mut refused = bounded_range(
        file,
        SnapshotBounds {
            blocks: 0,
            ..BOUNDS
        },
        None,
        |_| {},
    );
    let mut findings = Vec::new();
    let fallback = selection
        .judge_descriptors(
            &mut refused,
            result,
            DescriptorQuery {
                class: QueryClass::Count,
                audience: 1,
                invocation: DescriptorInvocation::Accelerator(&advisory),
            },
            |_, _, _| panic!("the block was refused before reading"),
            |_, effect| findings.push(effect),
        )
        .unwrap();
    assert_eq!(refused.traffic().requests, 0);
    assert_eq!(fallback.outcome, DescriptorOutcome::Exact);
    assert_eq!(
        findings,
        [DescriptorEffect::Finding(DescriptorFinding::Capacity(
            summary.descriptor.payload
        ))]
    );
}

fn check_limited_scan(
    file: &[u8],
    selection: &purrdf_gts::v2::snapshot::SnapshotSelection,
    result: &purrdf_gts::v2::snapshot::native::NativeAnswer<[u64; 4]>,
    minimum: u64,
) {
    use purrdf_gts::v2::snapshot::{
        DescriptorEffect, DescriptorFinding, DescriptorInspection, DescriptorInvocation,
        DescriptorOutcome, DescriptorQuery, DescriptorScope, QueryClass,
    };
    let mut available = range(file, None);
    let exists = selection
        .judge_descriptors(
            &mut available,
            result,
            DescriptorQuery {
                class: QueryClass::Exists,
                audience: 1,
                invocation: DescriptorInvocation::CoreOnly,
            },
            |_, _, _| panic!("core-only query"),
            |_, _| panic!("core-only query"),
        )
        .unwrap();
    assert_eq!(exists.outcome, DescriptorOutcome::Exact);

    let summary = selection
        .lookup_descriptor(&mut available, 4, 1)
        .unwrap()
        .unwrap();
    let advisory = [summary];
    let binding = selection.binding();
    let descriptor = summary.descriptor;
    let scope = DescriptorScope {
        state: binding.state,
        variant: binding.variant,
        audience: 1,
        dataset: selection.dataset(),
        manifest: binding.manifest.digest,
        kind: descriptor.kind,
        revision: descriptor.revision,
        payload: descriptor.payload.digest,
        coverage: descriptor.coverage,
    };
    // A bound incompatible with verified rows fails only under its own binding.
    for (audience, upper, outcome) in [
        (1, minimum, DescriptorOutcome::Incomplete),
        (1, minimum - 1, DescriptorOutcome::Failed),
        (2, minimum - 1, DescriptorOutcome::Incomplete),
    ] {
        let query = DescriptorQuery {
            class: QueryClass::Count,
            audience,
            invocation: DescriptorInvocation::Accelerator(&advisory),
        };
        let decision = selection
            .judge_descriptors(
                &mut available,
                result,
                query,
                |_, _, _| Ok(DescriptorInspection::CountInterval(scope, 0, upper)),
                |_, effect| {
                    assert_eq!(
                        effect,
                        if audience == 1 {
                            DescriptorEffect::Bound
                        } else {
                            DescriptorEffect::Finding(DescriptorFinding::Unverified)
                        }
                    );
                },
            )
            .unwrap();
        assert_eq!(decision.outcome, outcome);
        if outcome == DescriptorOutcome::Incomplete {
            assert_eq!(decision.lower_bound, Some(minimum));
            assert_eq!(decision.upper_bound, (audience == 1).then_some(upper));
        }
    }
}

#[test]
fn forward_writer_reproduces_inline_and_located_single_page_families() {
    let p = visible_snapshot_projection(
        include_bytes!("golden/snapshot/tiny-source.bin"),
        "e8ad330592f8044c0d4fd7901efa79c90853881fb265ab8fae0730b93308cd59",
    );
    for (inline, expected) in [
        (
            true,
            include_bytes!("fixtures/v2/P10/snapshot-native-layout/tiny-inline.bin").as_slice(),
        ),
        (
            false,
            include_bytes!("fixtures/v2/P10/snapshot-native-layout/tiny-located.bin").as_slice(),
        ),
    ] {
        let mut sink = SnapshotWriter::new(Vec::new(), 0, 65536).unwrap();
        let loc = sink
            .write_native_layout(
                &p,
                NativePacking {
                    inline,
                    ..NativePacking::default()
                },
                &[],
            )
            .unwrap();
        let written = sink.into_inner();
        assert_eq!(written.len(), expected.len());
        assert_eq!(written, expected);
        assert_eq!(loc.start + loc.encoded, written.len() as u64);
    }
}

#[test]
fn certified_scans_distinguish_a_verified_continuation_from_missing_and_false_pages() {
    let p = source();
    let keys = SignatureInputs::new(vec![], vec![]);
    for (prefix, families, start, encoded, decoded, digest) in [
        (
            SEVEN,
            &[0, 1, 2, 3, 4, 5, 6, 7, 8][..],
            41_355,
            523,
            440,
            "4837f5e1337b0a7afd91a7454a81e19642f97c2c04847ce0246e292a6f755bdf",
        ),
        (
            FALSE,
            &[0, 1, 2, 3, 4, 5, 6, 7, 8][..],
            41_359,
            523,
            440,
            "2fea1ad593ecd70f65a16d31ded794fa250207264a11494531e08955672f2b04",
        ),
        (
            SIX,
            &[0, 1, 2, 3, 4, 5, 9, 10][..],
            39_226,
            479,
            396,
            "2f47736e00e922413b188f45cc3134d737ccf4a0bb0b7d4f599ca7697dac8e68",
        ),
    ] {
        let loc = SnapshotLocation {
            start,
            encoded,
            decoded,
            digest: hex::decode_32(digest).unwrap(),
        };
        let (file, pin) = close(prefix, &p, loc);
        let mut reader = range(&file, None);
        let catalog = reader.open(BootstrapRead::Exact, Some(pin)).unwrap();
        let candidate = reader.select(&catalog, None).unwrap().unwrap();
        let native = NativeManifest::open(&candidate).unwrap();
        let expected = SelectedSnapshot {
            scope: DerivationScope {
                history: [77; 32],
                projection: ProjectionVariant::Visible,
                layout_revision: 1,
                families,
            },
            state: *p.state(),
            manifest: loc.digest,
            dataset: candidate.dataset(),
            quad_count: candidate.counts()[1],
        };
        let checked = native.reconstruct(&mut reader, expected, &p).unwrap();
        let trust = check_derivation(
            expected,
            Some(candidate.manifest().payload()),
            4096,
            None,
            &keys,
            &[],
            Some(&checked),
        )
        .unwrap();
        if prefix == FALSE {
            assert!(matches!(trust.derivation, Derivation::Contradicted));
            continue;
        }
        let accepted = trust.accepted().unwrap();
        let dictionary = native.dictionary(&accepted).unwrap();
        let term = NativeTermKey::Iri("https://example.org/shared");
        let found = dictionary.term_rank(&mut reader, term).unwrap();
        assert_eq!(found.rows, [118]);
        let id = NonZeroU64::new(118).unwrap();
        let expanded = dictionary.resolve_term(&mut reader, id, 64).unwrap();
        let mut raw = &expanded.rows[0][2..];
        assert_eq!(
            purrdf_lex::cbor::head::read_text(&mut raw).unwrap(),
            "https://example.org/shared"
        );
        let quoted = b"\x84\x04\x82\x01\x75https://example.org/z\x82\x01\x75https://example.org/p\x82\x01\x75https://example.org/a";
        if prefix == SEVEN {
            // Each direction touches the same twenty distinct immutable frame extents.
            // The last leaf in the forward operation is also required in reverse.
            let cap = SnapshotBounds {
                requests: 20,
                ..BOUNDS
            };
            let last = std::cell::Cell::new(None);
            for deny in [false, true] {
                let withheld = deny.then(|| last.get().unwrap());
                let mut forward = bounded_range(&file, cap, withheld, |at| last.set(Some(at)));
                let resolved = dictionary.lookup_term(&mut forward, quoted).unwrap();
                let mut reverse = bounded_range(&file, cap, withheld, |_| {});
                let expanded = dictionary
                    .resolve_term(&mut reverse, NonZeroU64::new(121).unwrap(), quoted.len())
                    .unwrap();
                if let Some(at) = withheld {
                    for (grade, evidence) in [
                        (resolved.grade, resolved.evidence),
                        (expanded.grade, expanded.evidence),
                    ] {
                        assert_eq!(grade, NativeAnswerGrade::Incomplete);
                        assert!(
                            evidence
                                .missing
                                .iter()
                                .any(|m| m.location.start == at && !m.capacity)
                        );
                    }
                    assert_eq!(resolved.rows, [] as [u64; 0]);
                    assert_eq!(expanded.rows, [] as [Vec<u8>; 0]);
                } else {
                    assert_eq!(resolved.rows, [121]);
                    assert_eq!(expanded.rows, [quoted]);
                    for traffic in [forward.traffic(), reverse.traffic()] {
                        assert_eq!((traffic.requests, traffic.physical), (20, 3936));
                    }
                }
            }
        }
        let limited = dictionary
            .resolve_term(&mut reader, NonZeroU64::new(121).unwrap(), quoted.len() - 1)
            .unwrap();
        assert!(limited.evidence.output_limited && limited.rows.is_empty());
        let empty = NativePattern {
            graph: NativeGraphScope::Named(NonZeroU64::new(3).unwrap()),
            ..NativePattern::default()
        };
        let inventory = dictionary
            .graph_inventory(&mut reader, NonZeroU64::new(3), 1)
            .unwrap();
        assert_eq!(inventory.rows, [(3, 0)]);
        let absence = native
            .scan(&mut reader, &accepted, QuadOrder::Gspo, empty, 0)
            .unwrap();
        assert_eq!(absence.grade, NativeAnswerGrade::Absent);
        assert_eq!(absence.evidence.verified, inventory.evidence.verified);
        let graph = NonZeroU64::new(99).unwrap();
        let pattern = NativePattern {
            slots: [None, None, Some(id)],
            graph: NativeGraphScope::Named(graph),
        };
        if prefix == SIX {
            let order = native.preferred_order(pattern);
            assert_eq!(order, QuadOrder::Gosp);
            let result = native
                .scan(&mut reader, &accepted, order, pattern, 10)
                .unwrap();
            assert_eq!(result.grade, NativeAnswerGrade::Exact);
            assert_eq!(result.rows.len(), 5);
            let gp = NativePattern {
                slots: [None, NonZeroU64::new(101), None],
                graph: NativeGraphScope::Named(graph),
            };
            assert_eq!(native.preferred_order(gp), QuadOrder::Gpos);
        } else {
            let any = NativePattern {
                graph: NativeGraphScope::Any,
                ..pattern
            };
            let mut withheld = range(&file, Some(31_191));
            let result = native
                .scan(&mut withheld, &accepted, QuadOrder::Ospg, any, 20)
                .unwrap();
            assert_eq!(result.grade, NativeAnswerGrade::Incomplete);
            assert_eq!(result.rows.len(), 12);
            assert_eq!(result.evidence.missing[0].location.start, 31_191);
            let mut tiny = range(&file, None);
            let limited = native
                .scan(&mut tiny, &accepted, QuadOrder::Ospg, any, 1)
                .unwrap();
            assert_eq!(limited.grade, NativeAnswerGrade::Incomplete);
            assert!(limited.evidence.output_limited && limited.rows.len() == 1);
            assert!(tiny.traffic().requests < withheld.traffic().requests);
        }
    }
}

#[test]
fn selection_reads_the_layout_revision_before_its_revision_specific_fields() {
    let source = source();
    for revision in [1, 2, 3] {
        let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
        let layout = writer.append_block(&[0x82, 0, revision]).unwrap();
        let (file, pin) = close(&writer.into_inner(), &source, layout);
        let mut reader = range(&file, None);
        let catalog = reader.open(BootstrapRead::Exact, Some(pin)).unwrap();
        let result = reader.select(&catalog, None);
        if revision == 3 {
            assert!(matches!(result, Err(SnapshotError::UnsupportedLayout(3))));
        } else {
            assert!(matches!(result, Err(SnapshotError::Structure)));
        }
    }
}
