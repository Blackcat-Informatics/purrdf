// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroUsize;
use core::ops::Range;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

use super::{DIGEST_LENGTH, SummaryGraphQuery, SummaryRead};
use crate::cose::{SigningKeyRef, composite::SigningKey};
use crate::v2::signature::key_identifier;
use crate::v2::{
    CompositeSigning, FrameField, HeldKey, Item, LiveLine, LiveTerm, PayloadReuse, RangeContent,
    RangeQuery, RangeTarget, ReadLimits, SegmentSummary, SegmentWriter, SignatureInputs,
    SummaryBound, SummaryLaw, SummaryTest, TermTableBound, TypedValue, ValueRange,
    read_range_with_limits,
};

const COVERED_ROWS: usize = 40;

fn fixture(
    key: &SigningKey,
    crossing_reference: bool,
) -> (Vec<u8>, [u8; DIGEST_LENGTH], [u8; DIGEST_LENGTH]) {
    let mut writer = SegmentWriter::new_structural_indexed_with_parity(Vec::new())
        .unwrap()
        .with_term_table(TermTableBound::new(
            NonZeroUsize::new(16).unwrap(),
            NonZeroUsize::new(4096).unwrap(),
        ))
        .unwrap();
    if crossing_reference {
        writer = writer
            .reusing_payloads(PayloadReuse::new(16, 4096))
            .unwrap();
    } else {
        // Complete a parity span before the terms and covered row frame.
        writer
            .add_blob(&vec![17; crate::v2::parity::SPAN_BYTES], None)
            .unwrap();
    }
    let subject = writer.intern_term(&LiveTerm::Iri("urn:s")).unwrap();
    let predicate = writer.intern_term(&LiveTerm::Iri("urn:p")).unwrap();
    let mut object = |value| {
        writer
            .intern_term(&LiveTerm::Value(TypedValue::Unsigned(value)))
            .unwrap()
    };
    let seven = object(7);
    let nine = object(9);
    let covering_rows = [LiveLine::Quad([subject, predicate, seven], None); COVERED_ROWS];
    writer.add_lines(&covering_rows).unwrap();
    writer
        .add_lines(&[LiveLine::Quad([subject, predicate, nine], None)])
        .unwrap();
    if crossing_reference {
        writer.add_lines(&covering_rows).unwrap();
    }
    let id = writer
        .add_summary(&SegmentSummary {
            first_frame: 1 + u64::from(!crossing_reference),
            frame_count: 1,
            value_range: Some(ValueRange {
                law: SummaryLaw::ExclusionAttested,
                predicate: predicate.id(),
                min: SummaryBound::Unsigned(7),
                max: SummaryBound::Unsigned(7),
            }),
            membership: None,
        })
        .unwrap();
    let unit = writer.add_blob(b"unit", None).unwrap();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(key)],
            CompositeSigning::Deterministic,
        )
        .unwrap();
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    (writer.into_inner(), id, unit)
}

fn payload_extent(bytes: &[u8], offset: u64) -> Range<u64> {
    let frame = Item::first(&bytes[offset as usize..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let field = FrameField::Payload;
    let end = offset + frame.start(field) as u64 + frame.field(field).len() as u64;
    end - frame.read_field(field).bytes().unwrap().len() as u64..end
}

/// Protects a production sparse scan's byte range, graph directory cursor
/// and reference dependency. A trusted negative skips its covered body
/// while both neighboring full scans read it. Ordinary answers keep their
/// results and range requests across the filtered scan.
#[test]
fn summary_scan_prunes_real_row_fetches_without_changing_ordinary_reads() {
    let key = SigningKey::from_bytes(&[29; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let signer = key_identifier(2, &public);
    let inputs = |trust: bool| {
        SignatureInputs::new(
            if trust { vec![signer] } else { Vec::new() },
            vec![HeldKey {
                key_id: signer,
                algorithm: 2,
                public_key: &public,
            }],
        )
    };
    let limits = ReadLimits::default();
    for crossing_reference in [false, true] {
        let (bytes, id, unit) = fixture(&key, crossing_reference);
        let segment_end = bytes.len() as u64;
        let query = SummaryGraphQuery {
            segment_end,
            segment: 0,
            summary_id: &id,
            graph: None,
            test: SummaryTest::Range {
                predicate: "urn:p",
                low: SummaryBound::Unsigned(8),
                high: SummaryBound::Unsigned(9),
            },
        };
        let ordinary = |target| {
            let mut ranges = Vec::new();
            let answer = read_range_with_limits(
                segment_end,
                RangeQuery {
                    segment_end,
                    target,
                    suppression: false,
                },
                limits,
                |offset, dest| {
                    ranges.push((offset, dest.len()));
                    dest.copy_from_slice(&bytes[offset as usize..][..dest.len()]);
                    Ok(())
                },
            )
            .unwrap();
            (answer.outcome.unwrap(), ranges)
        };
        let (RangeContent::Graph(graph), graph_ranges) = ordinary(RangeTarget::Graph(None)) else {
            panic!("the graph query answers rows");
        };
        let (RangeContent::Units(units), unit_ranges) = ordinary(RangeTarget::Unit(&unit)) else {
            panic!("the unit query answers blobs");
        };

        let trusted = SummaryRead::read(&bytes, limits, &inputs(true)).unwrap();
        let untrusted = SummaryRead::read(&bytes, limits, &inputs(false)).unwrap();
        assert!(trusted.summaries()[0].select(&query.test).unwrap().exclude);
        let covered = payload_extent(&bytes, trusted.rows[0].offset);
        assert!(!covered.is_empty());
        assert_eq!(
            trusted.rows.iter().any(|row| row.reference == Some(1)),
            crossing_reference
        );
        let scan = |read: &SummaryRead<'_>| {
            let mut body_bytes = 0;
            let result = read.scan_observed(query, |offset, length| {
                let start = offset.max(covered.start);
                let end = (offset + length).min(covered.end);
                body_bytes += end.saturating_sub(start);
            });
            (result.unwrap(), body_bytes)
        };
        let (excluded, excluded_bytes) = scan(&trusted);
        let (kept, kept_bytes) = scan(&untrusted);
        let rows = excluded.outcome.unwrap().rows;
        assert_eq!(kept.outcome.unwrap().rows, graph.rows);
        assert!(!kept.plan.exclude);
        assert!(kept_bytes > 0);
        if crossing_reference {
            assert!(!excluded.plan.exclude);
            assert_eq!(excluded_bytes, kept_bytes);
            assert_eq!(rows, graph.rows);
        } else {
            assert_eq!(excluded.plan.signer, Some(signer));
            assert!(excluded.plan.exclude);
            assert_eq!(excluded_bytes, 0);
            assert_eq!(rows, graph.rows[COVERED_ROWS..]);
            assert_eq!(rows.len(), 1);
            assert!(graph.rows[0].position > trusted.rows[0].position + 1);
            let forward = SummaryRead::read_forward(
                &bytes,
                NonZeroUsize::new(4093).unwrap(),
                limits,
                inputs(true),
            )
            .unwrap();
            let (forward, forward_bytes) = scan(&forward);
            assert_eq!(forward.plan, excluded.plan);
            assert_eq!(forward_bytes, 0);
            assert_eq!(forward.outcome.unwrap().rows, rows);
            let stale = trusted
                .scan(SummaryGraphQuery {
                    segment: 1,
                    ..query
                })
                .unwrap();
            assert_eq!(stale.plan, super::SummaryPlan::FULL_SCAN);
            assert_eq!(stale.outcome.unwrap().rows, graph.rows);
        }
        let (RangeContent::Graph(again), graph_again) = ordinary(RangeTarget::Graph(None)) else {
            panic!("the ordinary graph answer still verifies");
        };
        assert_eq!((again.rows, graph_again), (graph.rows, graph_ranges));
        let (RangeContent::Units(again), unit_again) = ordinary(RangeTarget::Unit(&unit)) else {
            panic!("the ordinary unit answer still verifies");
        };
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].bytes, b"unit");
        assert_eq!(again[0].bytes, units[0].bytes);
        assert_eq!(unit_again, unit_ranges);
    }
}
