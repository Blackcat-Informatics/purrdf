// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The persisted form of a page's seal metadata and of the shared dictionary.
//!
//! A part sealed when a page closes, written, read back and installed with
//! `PagedDataset::from_parts` must be exactly the part a fresh seal produces: the
//! re-derived summary of every page agrees with the decoded one field by field
//! (`verify_parts`), and the bytes round-trip. A damaged or truncated encoding is
//! refused instead of describing a page it does not match.

use std::sync::Arc;

use purrdf_core::{
    GlobalDictionary, InMemoryPageProvider, PageGeneration, PageId, PagePart, PageProvider,
    PagedDataset, PagedFreezeError, PartsCodecError, RdfDataset, RdfDatasetBuilder, RdfLiteral,
    RdfTextDirection,
};

fn rich_page(shift: u32) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let iri = |b: &mut RdfDatasetBuilder, name: &str| {
        b.intern_iri(&format!("http://example.org/{name}")).unwrap()
    };
    let alice = iri(&mut b, &format!("alice{shift}"));
    let bob = iri(&mut b, "bob");
    let knows = iri(&mut b, "knows");
    let claims = iri(&mut b, "claims");
    let certainty = iri(&mut b, "certainty");
    let r1 = iri(&mut b, &format!("r{shift}"));
    let g1 = iri(&mut b, "g1");
    let g2 = iri(&mut b, "g2");
    let label = b
        .intern_literal(RdfLiteral {
            lexical_form: "chat".to_owned(),
            datatype: None,
            language: Some("fr".to_owned()),
            direction: Some(RdfTextDirection::Rtl),
        })
        .unwrap();
    let number = b
        .intern_literal(RdfLiteral {
            lexical_form: format!("{shift}"),
            datatype: Some("http://www.w3.org/2001/XMLSchema#integer".to_owned()),
            language: None,
            direction: None,
        })
        .unwrap();
    b.push_quad(alice, knows, bob, None).unwrap();
    b.push_quad(bob, knows, alice, Some(g1)).unwrap();
    b.push_quad(alice, certainty, label, None).unwrap();
    b.push_quad(alice, certainty, number, Some(g1)).unwrap();
    b.declare_named_graph(g2).unwrap();
    let statement = b.intern_triple(alice, knows, bob).unwrap();
    b.push_quad(bob, claims, statement, None).unwrap();
    b.push_reifier_in_graph(r1, statement, Some(g1)).unwrap();
    b.push_annotation_in_graph(r1, certainty, number, Some(g1))
        .unwrap();
    b.freeze().unwrap()
}

fn sealed() -> (Vec<Arc<RdfDataset>>, GlobalDictionary, Vec<PagePart>) {
    let pages: Vec<_> = (0..3).map(rich_page).collect();
    let mut dictionary = GlobalDictionary::new();
    let parts = pages
        .iter()
        .enumerate()
        .map(|(i, page)| {
            PagePart::seal(PageId(i as u64), page, &mut dictionary, 100 + i as u64).unwrap()
        })
        .collect();
    (pages, dictionary, parts)
}

/// A dictionary and parts written and read back reconstitute a dataset whose every
/// page certifies against its decoded summary, and re-encode to identical bytes.
#[test]
fn persisted_parts_certify_and_round_trip_byte_for_byte() {
    let (pages, dictionary, parts) = sealed();
    let mut dict_bytes = Vec::new();
    dictionary.encode(&mut dict_bytes).unwrap();
    let (decoded, used) = GlobalDictionary::decode(&dict_bytes).unwrap();
    assert_eq!(used, dict_bytes.len());
    assert_eq!(decoded.len(), dictionary.len());

    let mut decoded_parts = Vec::new();
    for part in &parts {
        let mut bytes = Vec::new();
        part.encode(&mut bytes).unwrap();
        let (back, used) = PagePart::decode(&bytes, decoded.len() as u64).unwrap();
        assert_eq!(used, bytes.len());
        let mut again = Vec::new();
        back.encode(&mut again).unwrap();
        assert_eq!(again, bytes, "the encoding is a fixed point");
        decoded_parts.push(back);
    }

    let provider = Arc::new(InMemoryPageProvider::with_byte_lengths(
        pages
            .into_iter()
            .enumerate()
            .map(|(i, page)| (page, 100 + i as u64))
            .collect(),
        PageGeneration(7),
    ));
    let dataset = PagedDataset::from_parts(
        decoded,
        provider as Arc<dyn PageProvider>,
        PageGeneration(7),
        decoded_parts,
    )
    .unwrap();
    dataset
        .verify_parts()
        .expect("every decoded summary equals the summary re-derived from its page");
}

/// Every proper prefix of an encoding is refused, and a translation that names a
/// term beyond the dictionary is refused; neither panics.
#[test]
fn damaged_encodings_are_refused() {
    let (_, dictionary, parts) = sealed();
    let mut dict_bytes = Vec::new();
    dictionary.encode(&mut dict_bytes).unwrap();
    for cut in 0..dict_bytes.len() {
        assert!(
            GlobalDictionary::decode(&dict_bytes[..cut]).is_err(),
            "dictionary prefix {cut} must be refused"
        );
    }
    let mut bytes = Vec::new();
    parts[0].encode(&mut bytes).unwrap();
    for cut in 0..bytes.len() {
        assert!(
            PagePart::decode(&bytes[..cut], dictionary.len() as u64).is_err(),
            "part prefix {cut} must be refused"
        );
    }
    // A translation naming a term beyond the dictionary is refused.
    assert!(matches!(
        PagePart::decode(&bytes, 1),
        Err(PartsCodecError::Malformed(_))
    ));
    // The charge in this fixture is 100, so both suffix counters occupy one byte.
    let quad_count = bytes.len() - 2;
    assert_eq!(bytes[quad_count], 5);
    bytes[quad_count] = 0;
    assert!(matches!(
        PagePart::decode(&bytes, dictionary.len() as u64),
        Err(PartsCodecError::Malformed(
            "quad count differs from the summary"
        ))
    ));
}

/// Cold certification checks even an in-range translation with swapped terms.
#[test]
fn cold_verification_refuses_a_different_local_to_global_map() {
    let (mut pages, dictionary, parts) = sealed();
    let mut bytes = Vec::new();
    parts[0].encode(&mut bytes).unwrap();
    // In this small page the count and each dictionary id occupy one byte.
    assert!(bytes[0] < 128 && bytes[1] < 128 && bytes[2] < 128);
    let page = pages.remove(0);
    let generation = PageGeneration(7);
    let provider = Arc::new(InMemoryPageProvider::with_byte_lengths(
        vec![(page, 100)],
        generation,
    ));
    for intact in [true, false] {
        let (part, _) = PagePart::decode(&bytes, dictionary.len() as u64).unwrap();
        let dataset =
            PagedDataset::from_parts(dictionary.clone(), provider.clone(), generation, vec![part])
                .unwrap();
        if intact {
            dataset.verify_parts().unwrap();
        } else {
            assert!(matches!(
                dataset.verify_parts(),
                Err(PagedFreezeError::SummaryDrift {
                    page: PageId(0),
                    cause: purrdf_core::PageDrift::TermValue(0)
                })
            ));
        }
        bytes.swap(1, 2);
    }
}
