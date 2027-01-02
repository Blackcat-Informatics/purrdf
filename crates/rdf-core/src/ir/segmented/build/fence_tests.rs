// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Term lookup through page fences: answers, pages read and refused forgeries.

use std::sync::Arc;

use purrdf_lex::allocation::{Memory, Resident};

use super::{encode_prepared_dataset, make_tree};
use crate::backend::TermFactory as _;
use crate::ir::segmented::format::{self, Header, Stream};
use crate::{
    BlankScope, DatasetView, RdfDataset, RdfDatasetBuilder, RdfTextDirection, SegmentedBuildLimits,
    SegmentedBytes, SegmentedError, SegmentedImage, SegmentedReadLimits, SegmentedReceipt,
    SegmentedSession, TermBox, TermValue,
};

const LIMITS: SegmentedReadLimits = SegmentedReadLimits::new(8_000_000, 4, 100_000, 100_000_000, 4);

fn encode(dataset: &RdfDataset, version: u32) -> Vec<u8> {
    let limits = SegmentedBuildLimits::new(1000, 200_000, 1, 512, 8)
        .unwrap()
        .with_first_term_index(41)
        .unwrap();
    dataset
        .with_prepared_statistics(&mut Memory::new(&mut Resident), |statistics, _| {
            encode_prepared_dataset(dataset, statistics, limits, version)
        })
        .unwrap()
}

fn dataset(values: &[TermValue]) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    for value in values {
        builder.intern_value(value).unwrap();
    }
    builder.freeze().unwrap()
}

/// Unequal lengths, so dictionary pages hold unequal numbers of terms. Every
/// other term shares a path of 80 bytes with the rest and has the same length.
fn names() -> Vec<TermValue> {
    (0..400_usize)
        .map(|index| {
            let scrambled = index * 7919 % 9973;
            TermValue::iri(if index % 2 == 0 {
                format!("http://example.org/{}/{scrambled:04}", "a".repeat(80))
            } else {
                format!(
                    "http://example.org/{scrambled:04}/{}",
                    "x".repeat(scrambled % 150)
                )
            })
        })
        .collect()
}

fn triple(s: &TermValue, p: &TermValue, o: &TermValue) -> TermValue {
    TermValue::Triple {
        s: TermBox::new(s.clone()),
        p: TermBox::new(p.clone()),
        o: TermBox::new(o.clone()),
    }
}

/// INVARIANT: the profile of an image never changes which identifier a value
/// has, for stored and absent terms of every kind. Two terms here occupy
/// overflow pages.
#[test]
fn every_profile_gives_the_same_identifier_for_every_term() {
    let node = |scope| TermValue::Blank {
        label: "node".into(),
        scope: BlankScope(scope),
    };
    let tied = |index| TermValue::iri(format!("urn:{}:{index:03}", "t".repeat(60)));
    let long = |end| TermValue::iri(format!("urn:{}{end}", "o".repeat(1500)));
    let mut stored = vec![
        TermValue::iri("urn:s"),
        TermValue::iri("urn:p"),
        long('a'),
        long('c'),
        node(1),
        node(2),
        TermValue::simple_literal(""),
        TermValue::simple_literal("l".repeat(90)),
        TermValue::lang_literal("label", "en"),
        TermValue::Literal {
            lexical_form: "label".into(),
            datatype: purrdf_iri::vocab::rdf::DIR_LANG_STRING.into(),
            language: Some("en".into()),
            direction: Some(RdfTextDirection::Rtl),
        },
    ];
    stored.extend((0..80).step_by(2).map(tied));
    stored.extend(names());
    let inner = triple(&stored[0], &stored[1], &stored[8]);
    let outer = triple(&stored[0], &stored[1], &inner);
    stored.extend([inner.clone(), outer]);
    let mut absent: Vec<_> = (1..82).step_by(2).map(tied).collect();
    absent.extend([
        TermValue::iri("urn:"),
        TermValue::iri("urn:absent"),
        long('b'),
        TermValue::iri(format!("urn:{}", "z".repeat(1600))),
        node(3),
        TermValue::simple_literal("l".repeat(91)),
        TermValue::lang_literal("label", "fr"),
        triple(&stored[1], &stored[1], &inner),
    ]);

    let dataset = dataset(&stored);
    let [nodes, indexed, fenced] = [
        format::VERSION,
        format::INDEXED_VERSION,
        format::FENCED_VERSION,
    ]
    .map(|version| {
        let image = SegmentedImage::certify(encode(&dataset, version)).unwrap();
        assert_eq!(Header::decode(image.bytes()).unwrap().version, version);
        image.open_session(LIMITS).unwrap()
    });
    for value in &stored {
        let id = indexed.term_id_by_value(value).unwrap();
        assert!(id.is_some());
        assert_eq!(nodes.term_id_by_value(value).unwrap(), id);
        assert_eq!(fenced.term_id_by_value(value).unwrap(), id);
        assert_eq!(fenced.term_value(id.unwrap()).unwrap(), *value);
    }
    for value in &absent {
        for session in [&nodes, &indexed, &fenced] {
            assert_eq!(session.term_id_by_value(value).unwrap(), None);
        }
    }
}

/// Pages that `read` requests in a new session of `image`, without the opening.
fn pages(image: &SegmentedImage, read: &dyn Fn(&SegmentedSession)) -> usize {
    let session = image.open_session(LIMITS).unwrap();
    let opened = session.evidence().request_count();
    read(&session);
    session.evidence().with_requests(|requests| {
        requests[opened..]
            .iter()
            .filter(|request| request.bytes() == image.receipt().block_bytes)
            .count()
    })
}

/// INVARIANT: a cold lookup of a term that fits a page reads at most two pages,
/// whatever its length and whatever text other terms share with it. An absent
/// term reads one, or none where its digest is above every stored one. An
/// identifier reads one.
#[test]
fn a_cold_lookup_reads_at_most_two_pages() {
    let values = names();
    let image = SegmentedImage::certify(encode(&dataset(&values), format::FENCED_VERSION)).unwrap();
    let header = Header::decode(image.bytes()).unwrap();
    assert!(header.reverse.blocks > 8 && header.dictionary.blocks > 8);
    let mut most_missed = 0;
    for value in &values {
        let absent = TermValue::iri(format!("{}~", value.as_iri().unwrap()));
        let id = image
            .open_session(LIMITS)
            .unwrap()
            .term_id_by_value(value)
            .unwrap()
            .unwrap();
        let found = |session: &SegmentedSession| {
            assert_eq!(session.term_id_by_value(value).unwrap(), Some(id));
        };
        assert!(pages(&image, &found) <= 2);
        let missed = |session: &SegmentedSession| {
            assert_eq!(session.term_id_by_value(&absent).unwrap(), None);
        };
        most_missed = pages(&image, &missed).max(most_missed);
        assert_eq!(
            pages(&image, &|session| drop(session.term_value(id).unwrap())),
            1
        );
    }
    assert_eq!(most_missed, 1);
}

/// INVARIANT: a lookup pays two pages for a term and the bound of each part that
/// its key names, and no more. The parts of each triple term lie on pages apart,
/// so the greatest count of every kind is its documented bound.
#[test]
fn each_kind_of_term_meets_its_page_bound() {
    const EACH: usize = 24;
    let parts = names();
    let datatype = "http://example.org/datatype";
    let blank = |index, end: &str| TermValue::Blank {
        label: format!("b{index}{end}"),
        scope: BlankScope(1),
    };
    let typed = |index, end: &str| TermValue::typed_literal(format!("t{index}{end}"), datatype);
    let triple_of = |index: usize, end: &str, object: TermValue| {
        let (s, p) = (&parts[index], &parts[index + 130]);
        // The absent neighbour exchanges subject and predicate.
        if end.is_empty() {
            triple(s, p, &object)
        } else {
            triple(p, s, &object)
        }
    };
    type Kind<'a> = (&'a dyn Fn(usize, &str) -> TermValue, [usize; 3]);
    // Pages by value, by value when absent, and by identifier for the full value.
    let kinds: [Kind<'_>; 6] = [
        (&blank, [2, 1, 1]),
        (
            &|index, end| TermValue::simple_literal(format!("p{index}{end}")),
            [4, 3, 2],
        ),
        (&typed, [4, 3, 2]),
        (
            &|index, end| TermValue::lang_literal(format!("l{index}{end}"), "en"),
            [4, 3, 2],
        ),
        (
            &|index, end| triple_of(index, end, parts[index + 260].clone()),
            [8, 7, 4],
        ),
        (
            &|index, end| triple_of(index, end, typed(index, "")),
            [10, 9, 5],
        ),
    ];
    let mut stored = parts.clone();
    stored.push(TermValue::iri(datatype));
    for (value, _) in &kinds {
        stored.extend((0..EACH).map(|index| value(index, "")));
    }
    let image = SegmentedImage::certify(encode(&dataset(&stored), format::FENCED_VERSION)).unwrap();
    for (kind, (value, bounds)) in kinds.iter().enumerate() {
        let mut greatest = [0; 3];
        for index in 0..EACH {
            let (present, absent) = (value(index, ""), value(index, "~"));
            let id = image
                .open_session(LIMITS)
                .unwrap()
                .term_id_by_value(&present)
                .unwrap()
                .unwrap();
            let counts = [
                pages(&image, &|session| {
                    assert_eq!(session.term_id_by_value(&present).unwrap(), Some(id));
                }),
                pages(&image, &|session| {
                    assert_eq!(session.term_id_by_value(&absent).unwrap(), None);
                }),
                pages(&image, &|session| {
                    assert_eq!(session.term_value(id).unwrap(), present);
                }),
            ];
            for (greatest, count) in greatest.iter_mut().zip(counts) {
                *greatest = count.max(*greatest);
            }
        }
        assert_eq!(greatest, *bounds, "kind {kind}");
    }
}

/// Recompute the whole hash tree of `bytes` and name its root in a receipt that
/// no certification produced.
fn reroot(bytes: &mut [u8], receipt: &SegmentedReceipt) -> SegmentedReceipt {
    let width = receipt.block_bytes as usize;
    let data = usize::try_from(receipt.block_count).unwrap() * width;
    let tree = make_tree(
        &bytes[..data],
        width,
        receipt.block_count,
        receipt.leaf_count,
    )
    .unwrap();
    bytes[data..].copy_from_slice(&tree);
    let root = tree[32..64].try_into().unwrap();
    SegmentedReceipt {
        snapshot: format::snapshot_digest(&root, receipt.block_bytes, receipt.block_count),
        root,
        ..receipt.clone()
    }
}

type Forgery<'a> = &'a dyn Fn(&mut [u8]);

/// INVARIANT: under a certified receipt a false slot or fence is corruption,
/// never a miss. Certification refuses it even under a rebuilt hash tree. A root
/// that nothing certified carries no such promise, but a lookup that reaches a
/// false slot still fails, and a page is compared with its fences before it
/// proves an absence.
#[test]
fn false_slots_and_fences_are_corruption_and_never_a_miss() {
    let values = names();
    let image = SegmentedImage::certify(encode(&dataset(&values), format::FENCED_VERSION)).unwrap();
    let header = Header::decode(image.bytes()).unwrap();
    let [index_fences, dictionary_fences] = header.fence_sections().unwrap().unwrap();
    let width = header.block_bytes as usize;
    let record = |stream: Stream| usize::try_from(stream.first).unwrap() * width + 9;

    let open = |bytes: &[u8], receipt: &SegmentedReceipt| {
        let provider = SegmentedBytes::new(Arc::from(bytes), receipt.snapshot());
        SegmentedSession::open(Arc::new(provider), receipt, LIMITS)
    };
    let swap = |bytes: &mut [u8], at: usize, width: usize| {
        let (first, second) = bytes[at..at + 2 * width].split_at_mut(width);
        first.swap_with_slice(second);
    };
    let table = record(header.reverse);
    let slot = |at: usize| &image.bytes()[at..at + 16];
    let position = |wanted: &dyn Fn(&[u8], &[u8]) -> bool| {
        (0..header.reverse.blocks as usize)
            .flat_map(|page| (0..30).map(move |at| table + page * width + at * 16))
            .find(|&at| slot(at) != [0; 16] && wanted(slot(at), slot(at + 16)))
            .unwrap()
    };
    // Two entries side by side, and an entry before an empty slot.
    let pair = position(&|_, next| next != [0; 16]);
    let last = position(&|_, next| next == [0; 16]);
    let fence = record(index_fences);
    let page = record(dictionary_fences);
    let slot_error = "term index slot disagrees with the dictionary";
    let fence_error = "fence disagrees with its page";
    let forgeries: [(Forgery<'_>, _); 7] = [
        // A digest out of order, two exchanged identifiers, and a displaced entry.
        (&|bytes| bytes[pair + 7] ^= 0x80, slot_error),
        (
            &|bytes| {
                for at in pair + 8..pair + 16 {
                    bytes.swap(at, at + 16);
                }
            },
            slot_error,
        ),
        (&|bytes| swap(bytes, last, 16), slot_error),
        (&|bytes| bytes[fence] ^= 1, fence_error),
        (&|bytes| swap(bytes, fence, 8), fence_error),
        (&|bytes| bytes[page + 8] ^= 1, fence_error),
        (&|bytes| swap(bytes, page, 8), fence_error),
    ];
    let true_ids: Vec<_> = {
        let session = open(image.bytes(), image.receipt()).unwrap();
        values
            .iter()
            .map(|value| session.term_id_by_value(value).unwrap())
            .collect()
    };
    assert!(true_ids.iter().all(Option::is_some));
    for (index, (forge, refusal)) in forgeries.into_iter().enumerate() {
        let mut forged = image.bytes().to_vec();
        forge(&mut forged);
        // The original receipt: the block that holds the forgery is refused.
        let outcome = open(&forged, image.receipt()).and_then(|session| {
            for value in &values {
                assert!(
                    session
                        .term_id_by_value(value)
                        .map_err(|_| session.read_error().unwrap())?
                        .is_some()
                );
            }
            Ok(())
        });
        assert_eq!(
            outcome,
            Err(SegmentedError::Corrupt("block/index authentication failed")),
            "forgery {index}"
        );
        let receipt = reroot(&mut forged, image.receipt());
        let refused = values.iter().zip(&true_ids).filter(|(value, id)| {
            let session = open(&forged, &receipt).unwrap();
            match session.term_id_by_value(value) {
                Ok(found) => {
                    // A false fence can send a digest to the page after its own.
                    assert!(
                        found == **id || (found.is_none() && matches!(index, 3 | 4)),
                        "forgery {index} hides {value:?}"
                    );
                    false
                }
                Err(_) => {
                    assert!(matches!(
                        session.read_error(),
                        Some(SegmentedError::Corrupt(_))
                    ));
                    true
                }
            }
        });
        // A displaced entry keeps the order of its page, so it still answers.
        assert_eq!(refused.count() == 0, index == 2, "forgery {index}");
        assert_eq!(
            SegmentedImage::certify(forged).unwrap_err(),
            SegmentedError::Corrupt(refusal),
            "forgery {index}"
        );
    }
}
