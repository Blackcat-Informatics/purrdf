// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native PF-container listing order, including partially malformed metadata.

use purrdf_gts::v2::{
    Line, OrderedContent, RdfFold, RdfGraph, ReadGraph, ReadLabellingLimits, ReadLimits,
    ResolvedLeaf, Suppression, Term, TermId, rdf_segment_bytes, read_with_limits,
};

const LEXICAL_ORDER: &[u8] = include_bytes!("fixtures/v2/PF-container/container-listing-order.bin");
// The labelled and refused descriptors use identical frozen bytes.
const BLANK_TIES: &[u8] =
    include_bytes!("fixtures/v2/PF-container/container-listing-order-refused.bin");
const RESOURCE: &str = "https://w3id.org/gts/pf/container#resource";
const OBSERVATION: &str = "https://w3id.org/gts/pf/container#Observation";
const RDF_TYPE: &str = purrdf_iri::vocab::rdf::TYPE;

fn graph(input: &[u8], lines_per_fold: u64) -> RdfGraph<'_> {
    let mut limits = ReadLimits::default();
    limits.labelling = Some(ReadLabellingLimits {
        lines_per_fold,
        ..ReadLabellingLimits::default()
    });
    let ReadGraph::Second(graph) = read_with_limits(input, limits).unwrap() else {
        panic!("the listing input uses generation 2");
    };
    graph
}

fn lexical<'g>(order: &OrderedContent<'g, '_>, id: TermId) -> &'g str {
    match order.term(id).unwrap() {
        Term::Iri(text) | Term::Typed { lexical: text, .. } => text,
        _ => panic!("the listed term has lexical text"),
    }
}

fn named<'g>(order: &OrderedContent<'g, '_>, terms: &[TermId]) -> Vec<&'g str> {
    terms.iter().map(|&id| lexical(order, id)).collect()
}

fn object(order: &OrderedContent<'_, '_>, subject: TermId, predicate: &str) -> TermId {
    order
        .visible_lines()
        .find_map(|line| match line {
            Line::Quad([s, p, o], None) if s == subject && lexical(order, p) == predicate => {
                Some(o)
            }
            _ => None,
        })
        .expect("the observation has this property")
}

#[test]
fn frozen_listings_use_bytewise_resource_and_contains_order() {
    let graph = graph(LEXICAL_ORDER, ReadLabellingLimits::default().lines_per_fold);
    let order = graph.ordered_content().unwrap().unwrap();
    let listing = order.container_listing().unwrap();
    let [export] = *listing.exports() else {
        panic!("one export in the vector");
    };
    assert_eq!(lexical(&order, export), "https://agent.example/x/1");
    let observations = listing.observations(export).unwrap();
    let resources: Vec<_> = observations
        .iter()
        .map(|&id| lexical(&order, object(&order, id, RESOURCE)))
        .collect();
    assert_eq!(
        resources,
        [
            "https://pod.example/",
            "https://pod.example/a",
            "https://pod.example/ab",
            "https://pod.example/z",
        ]
    );
    assert_eq!(
        named(&order, listing.contains_objects(observations[0]).unwrap()),
        [
            "https://pod.example/a",
            "https://pod.example/ab",
            "https://pod.example/z",
        ]
    );
}

#[test]
fn frozen_duplicate_observations_use_the_dictionary_of_the_same_read() {
    let blank_label = |graph: &RdfGraph<'_>, id| match graph.rdf.term(id).unwrap() {
        Term::Blank { label, .. } => label.to_vec(),
        _ => panic!("the two observations have source blank names"),
    };
    let refused_graph = graph(BLANK_TIES, 1);
    assert!(refused_graph.read_labelling().unwrap().file.is_err());
    let order = refused_graph.ordered_content().unwrap().unwrap();
    let listing = order.container_listing().unwrap();
    let [export] = *listing.exports() else {
        panic!("one export in the vector");
    };
    let [first, second] = *listing.observations(export).unwrap() else {
        panic!("both malformed duplicate observations must be retained");
    };
    assert_eq!(
        [
            blank_label(&refused_graph, first),
            blank_label(&refused_graph, second)
        ],
        [b"x".to_vec(), b"y".to_vec()]
    );

    let labelled_graph = graph(BLANK_TIES, ReadLabellingLimits::default().lines_per_fold);
    assert!(matches!(
        &labelled_graph.read_labelling().unwrap().file,
        Ok(Some(_))
    ));
    let order = labelled_graph.ordered_content().unwrap().unwrap();
    let listing = order.container_listing().unwrap();
    let [export] = *listing.exports() else {
        panic!("one export in the vector");
    };
    let mut expected: Vec<_> = order
        .visible_lines()
        .filter_map(|line| match line {
            Line::Quad([s, p, o], None)
                if lexical(&order, p) == RDF_TYPE && lexical(&order, o) == OBSERVATION =>
            {
                Some(s)
            }
            _ => None,
        })
        .collect();
    expected.sort_unstable_by_key(|&id| order.term_place(id).unwrap());
    assert_eq!(expected.len(), 2);
    assert_eq!(listing.observations(export).unwrap(), expected.as_slice());
}

fn iri(fold: &mut RdfFold, text: &str) -> TermId {
    fold.intern_term(Term::Iri(text.into())).unwrap()
}

fn vocabulary(fold: &mut RdfFold, suffix: &str) -> TermId {
    iri(fold, &format!("https://w3id.org/gts/pf/container#{suffix}"))
}

fn quad(fold: &mut RdfFold, s: TermId, p: TermId, o: TermId) {
    fold.add_line(Line::Quad([s, p, o], None)).unwrap();
}

#[test]
fn listing_uses_visible_default_graph_metadata() {
    let mut bytes = include_bytes!("fixtures/v2/PF-container/container-suppress.bin").to_vec();
    let mut extra = RdfFold::default();
    let ty = iri(&mut extra, RDF_TYPE);
    let export = vocabulary(&mut extra, "Export");
    let named_graph = iri(&mut extra, "https://example.org/graph");
    let named_export = iri(&mut extra, "https://example.org/named-export");
    let visible_export = iri(&mut extra, "https://example.org/visible-export");
    extra
        .add_line(Line::Quad([named_export, ty, export], Some(named_graph)))
        .unwrap();
    quad(&mut extra, visible_export, ty, export);
    bytes.extend(rdf_segment_bytes(&extra).unwrap());

    let graph = graph(&bytes, ReadLabellingLimits::default().lines_per_fold);
    let order = graph.ordered_content().unwrap().unwrap();
    let listing = order.container_listing().unwrap();
    let Some(Suppression::Term(ResolvedLeaf::Named(tombstone))) = order.suppressions().next()
    else {
        panic!("the frozen segment suppresses a tombstone observation");
    };
    assert!(listing.contains_objects(*tombstone).is_none());
    let exports = named(&order, listing.exports());
    assert_eq!(exports.len(), 3);
    assert!(exports.contains(&"https://example.org/visible-export"));
    assert!(!exports.contains(&"https://example.org/named-export"));
}

fn asymmetric_tie_input(reversed: bool) -> Vec<u8> {
    let mut fold = RdfFold::default();
    let ty = iri(&mut fold, RDF_TYPE);
    let export_type = vocabulary(&mut fold, "Export");
    let obs_type = iri(&mut fold, OBSERVATION);
    let export_property = vocabulary(&mut fold, "export");
    let resource_property = iri(&mut fold, RESOURCE);
    let retrieved = vocabulary(&mut fold, "retrievedIri");
    let export = iri(&mut fold, "https://example.org/export");
    let shared = iri(&mut fold, "https://example.org/resource");
    quad(&mut fold, export, ty, export_type);
    let mut markers = ["https://example.org/left", "https://example.org/right"];
    if reversed {
        markers.reverse();
    }
    for marker in markers {
        // The segment writer assigns fresh labels in input term order. Keep
        // the RDF structure fixed while reversing which blank has each label.
        let subject = fold
            .intern_term(Term::Blank {
                segment: 0,
                label: marker.as_bytes().into(),
            })
            .unwrap();
        let marker = iri(&mut fold, marker);
        quad(&mut fold, subject, ty, obs_type);
        quad(&mut fold, subject, export_property, export);
        quad(&mut fold, subject, resource_property, shared);
        quad(&mut fold, subject, retrieved, marker);
    }
    rdf_segment_bytes(&fold).unwrap()
}

#[test]
fn asymmetric_ties_follow_source_labels_only_after_labelling_refusal() {
    let markers = |bytes: &[u8], lines_per_fold| {
        let graph = graph(bytes, lines_per_fold);
        let order = graph.ordered_content().unwrap().unwrap();
        let listing = order.container_listing().unwrap();
        let [export] = *listing.exports() else {
            panic!("one export");
        };
        let [first, second] = *listing.observations(export).unwrap() else {
            panic!("both observations share the same resource");
        };
        [first, second].map(|observation| {
            match lexical(
                &order,
                object(
                    &order,
                    observation,
                    "https://w3id.org/gts/pf/container#retrievedIri",
                ),
            ) {
                "https://example.org/left" => "left",
                "https://example.org/right" => "right",
                _ => panic!("one of the two asymmetric markers"),
            }
        })
    };
    let forward = asymmetric_tie_input(false);
    let reversed = asymmetric_tie_input(true);
    let sufficient = ReadLabellingLimits::default().lines_per_fold;
    assert_eq!(
        markers(&forward, sufficient),
        markers(&reversed, sufficient)
    );
    assert_eq!(markers(&forward, 1), ["left", "right"]);
    assert_eq!(markers(&reversed, 1), ["right", "left"]);
}

fn malformed_listing_input(broken_chain: bool) -> Vec<u8> {
    let mut fold = RdfFold::default();
    let ty = iri(&mut fold, RDF_TYPE);
    let export_type = vocabulary(&mut fold, "Export");
    let obs_type = iri(&mut fold, OBSERVATION);
    let previous = vocabulary(&mut fold, "previousExport");
    let export = vocabulary(&mut fold, "export");
    let resource = iri(&mut fold, RESOURCE);
    let contains = vocabulary(&mut fold, "contains");
    let managed = vocabulary(&mut fold, "managedPredicate");
    let z = iri(&mut fold, "https://example.org/z-export");
    let a = iri(&mut fold, "https://example.org/a-export");
    quad(&mut fold, z, ty, export_type);
    quad(&mut fold, a, ty, export_type);
    quad(&mut fold, a, previous, z);
    if broken_chain {
        quad(&mut fold, a, previous, a);
    }

    let several = iri(&mut fold, "https://example.org/several");
    let normal = iri(&mut fold, "https://example.org/normal");
    let missing = iri(&mut fold, "https://example.org/missing");
    let ra = iri(&mut fold, "https://example.org/a");
    let rab = iri(&mut fold, "https://example.org/ab");
    let rz = iri(&mut fold, "https://example.org/z");
    let datatype = iri(&mut fold, purrdf_xsd::datatype::XSD_STRING);
    let text_a = fold
        .intern_term(Term::Typed {
            lexical: "literal a".into(),
            datatype,
        })
        .unwrap();
    let text_b = fold
        .intern_term(Term::Typed {
            lexical: "literal b".into(),
            datatype,
        })
        .unwrap();
    for subject in [normal, several, missing] {
        quad(&mut fold, subject, ty, obs_type);
        quad(&mut fold, subject, export, z);
    }
    quad(&mut fold, several, export, a);
    for object in [rz, text_b, ra] {
        quad(&mut fold, several, resource, object);
    }
    quad(&mut fold, missing, resource, text_b);
    quad(&mut fold, normal, resource, rab);
    for predicate in [contains, managed] {
        for object in [text_b, rab, text_a, ra] {
            quad(&mut fold, several, predicate, object);
        }
    }
    rdf_segment_bytes(&fold).unwrap()
}

#[test]
fn invalid_metadata_still_lists_all_members_in_the_correct_order() {
    const FIRST: &str = "https://example.org/z-export";
    const SECOND: &str = "https://example.org/a-export";
    for (broken, expected_exports) in [(false, [FIRST, SECOND]), (true, [SECOND, FIRST])] {
        let bytes = malformed_listing_input(broken);
        let graph = graph(&bytes, ReadLabellingLimits::default().lines_per_fold);
        let order = graph.ordered_content().unwrap().unwrap();
        let listing = order.container_listing().unwrap();
        assert_eq!(named(&order, listing.exports()), expected_exports);
        let z = listing
            .exports()
            .iter()
            .copied()
            .find(|&id| lexical(&order, id) == FIRST)
            .unwrap();
        let a = listing
            .exports()
            .iter()
            .copied()
            .find(|&id| lexical(&order, id) == SECOND)
            .unwrap();
        let [missing, several, normal] = *listing.observations(z).unwrap() else {
            panic!("all observations with a visible export statement are listed");
        };
        assert_eq!(
            named(&order, &[missing, several, normal]),
            [
                "https://example.org/missing",
                "https://example.org/several",
                "https://example.org/normal",
            ]
        );
        assert_eq!(listing.observations(a).unwrap(), [several]);
        let expected = [
            "https://example.org/a",
            "https://example.org/ab",
            "literal a",
            "literal b",
        ];
        assert_eq!(
            named(&order, listing.contains_objects(several).unwrap()),
            expected
        );
        assert_eq!(
            named(&order, listing.managed_predicate_objects(several).unwrap()),
            expected
        );
    }
}
