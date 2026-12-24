// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! P1-86 and P1-89. Write the supplied quad and unit under the current
//! registry, once with intermediate flushes and once as a single request.

use std::io::Write as _;
use std::num::NonZeroUsize;

use crate::v2::canonical::{BlankSource, label_constructed_rdf};
use crate::v2::{Line, LiveLine, LiveTerm, RdfFold, SegmentWriter, Term, TermTableBound};
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

use super::{Recorder, index::IndexObservations, unit_digest};

pub(in crate::v2) fn continued(fold: &RdfFold, chunk: &[u8]) -> (Vec<u8>, Vec<usize>) {
    let mut lines = fold.lines();
    let Some(Line::Quad(slots, None)) = lines.next() else {
        panic!("one default quad")
    };
    assert!(lines.next().is_none());
    let labels = label_constructed_rdf(
        fold,
        BlankSource::Writer,
        Limit::ENGINE,
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
    )
    .unwrap();
    let write = |split: bool| {
        let mut writer = SegmentWriter::open(
            Vec::new(),
            Some(Box::new(Recorder::new_closing().unwrap())),
            Some(Box::<IndexObservations>::default()),
            None,
            None,
        )
        .unwrap()
        .with_term_table(TermTableBound::new(
            NonZeroUsize::new(slots.len()).unwrap(),
            NonZeroUsize::MAX,
        ))
        .unwrap();
        let mut ends = Vec::new();
        let mut request = |writer: &mut SegmentWriter<Vec<u8>>| {
            if split {
                writer.sink.flush().unwrap();
                ends.push(writer.sink.len());
            }
        };
        request(&mut writer);
        let handles = slots.map(|id| {
            let Term::Iri(text) = fold.term(id).unwrap() else {
                panic!("IRI input")
            };
            writer.intern_term(&LiveTerm::Iri(text)).unwrap()
        });
        if split {
            writer.flush_terms().unwrap();
            request(&mut writer);
        }
        // On the single request this call emits both the terms and the row.
        writer.add_lines(&[LiveLine::Quad(handles, None)]).unwrap();
        request(&mut writer);
        writer.add_commit().unwrap();
        request(&mut writer);
        writer.append_chunk(chunk, &unit_digest(chunk)).unwrap();
        request(&mut writer);
        let written = writer
            .finish_indexed(labels.index_counts(), labels.content_digest.as_ref())
            .unwrap();
        ends.push(written.len());
        (written, ends)
    };
    let (joined, requests) = write(true);
    let (single, once) = write(false);
    assert_eq!(once, [joined.len()]);
    assert_eq!(single, joined);
    assert!(requests.windows(2).all(|pair| pair[0] < pair[1]));
    (joined, requests)
}
