// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Companion fields of the P3 lowering examples.

use super::{
    Evidence, Fields, Json, array, content, digest, graph, hex_text, limits, prefix, registry,
    render, uint,
};
use crate::v2::{
    BudgetResource, FrameCompression, Line, RdfFold, RdfGraph, ReadLimits, ReadStopped,
    ReferenceFold, Term, TermId, write_canonical_segment, writer::CANONICAL_LEVEL,
};
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_lex::cbor;

fn canonical(read: &RdfGraph<'_>, case: &Json) -> Json {
    // P3 §12.8 defines this construction independently of the input
    // segment. Write the seven terms with the current registry only.
    let mut fold = RdfFold::default();
    let [a, p, b, q, c] = ["a", "p", "b", "q", "c"].map(|part| {
        fold.intern_term(Term::Iri(format!("http://e/{part}").into()))
            .unwrap()
    });
    let x = fold.intern_term(Term::Triple([b, q, c])).unwrap();
    let t = fold.intern_term(Term::Triple([a, p, x])).unwrap();
    fold.add_line(Line::Quad([a, p, t], None)).unwrap();
    let (second_generation, work, labelling) = limits(&case["capacity"]);
    let mut capacity = LabellingCapacity::new(labelling.lines_per_fold, labelling.bytes_per_read);
    let encoded = write_canonical_segment(
        &fold,
        &ReferenceFold::default(),
        &[],
        FrameCompression::level(CANONICAL_LEVEL).unwrap(),
        Limit::ENGINE,
        &mut capacity,
        Vec::new(),
    )
    .unwrap();
    let output = super::super::storage::reference_bytes(
        &encoded,
        ReadLimits {
            second_generation,
            work,
            labelling: Some(labelling),
            ..ReadLimits::default()
        },
    );
    registry::with_read(case, &output, |file| {
        let canonical = graph(file);
        canonical.require_current_registry().unwrap();
        assert_eq!(content(read), content(canonical));
        assert_eq!(canonical.rdf.terms().len(), fold.terms().len());
        assert!(
            canonical
                .rdf
                .terms()
                .all(|term| !matches!(term, Term::Blank { .. }))
        );
    })
    .unwrap();
    Json::String(digest(&output))
}

fn component(evidence: &Evidence, index: usize, slot: usize) -> Vec<u8> {
    let preimage = &evidence.inputs[&evidence.nodes[index].1];
    let value = cbor::decode_deterministic(preimage, cbor::Limits::DEFAULT).unwrap();
    prefix::array(&value)[slot].as_bytes().unwrap().to_owned()
}

fn literal(fields: &mut Fields, evidence: &Evidence) {
    let mut sources = Vec::new();
    for (index, (_, d)) in evidence.nodes.iter().enumerate() {
        let k = component(evidence, index, 2);
        let bytes = cbor::decode_deterministic(&k, cbor::Limits::DEFAULT).unwrap();
        let bytes = bytes.as_bytes().unwrap();
        let value = cbor::decode_deterministic(bytes, cbor::Limits::DEFAULT).unwrap();
        let (name, digest_name) = match prefix::uint(&prefix::array(&value)[2]) {
            1 => ("typed", "Dtyped"),
            3 => ("language", "Dlang"),
            _ => panic!("literal source form"),
        };
        fields.push((digest_name, hex_text(d)));
        sources.push((format!("E(v) {name}"), hex_text(bytes)));
        sources.push((format!("K {name}"), hex_text(&k)));
        sources.push((format!("preimage {name}"), hex_text(&evidence.inputs[d])));
    }
    fields.push(("sources", Json::object(sources)));
}

fn by_name(evidence: &Evidence) -> Json {
    let mut positions = Vec::new();
    for &id in &evidence.blanks {
        let source = evidence.fold.lines.source(id);
        let decoded = cbor::decode_deterministic(source, cbor::Limits::DEFAULT).unwrap();
        let label = str::from_utf8(prefix::array(&decoded)[1].as_bytes().unwrap()).unwrap();
        let pos = evidence.fold.labelled.placements[id].position;
        positions.push((label.to_owned(), pos));
        let (hash, _) = evidence
            .inputs
            .iter()
            .find(|(_, bytes)| bytes.as_slice() == source)
            .unwrap();
        let (term, _) = evidence
            .nodes
            .iter()
            .enumerate()
            .find(|(index, _)| {
                let k = component(evidence, *index, 0);
                let k = cbor::decode_deterministic(&k, cbor::Limits::DEFAULT).unwrap();
                prefix::array(&k)[1].as_bytes().unwrap() == hash
            })
            .unwrap();
        positions.push((
            format!("n_{label}"),
            evidence.fold.labelled.placements[evidence.nodes[term].0].position,
        ));
    }
    Json::object(positions)
}

fn transposition(rdf: &RdfFold) -> bool {
    let blanks: Vec<_> = rdf
        .terms()
        .filter(|t| matches!(t, Term::Blank { .. }))
        .map(|t| rdf.find_term(t).unwrap())
        .collect();
    let [u, w] = blanks.as_slice() else {
        panic!("two input blanks")
    };
    let mut images: Vec<TermId> = Vec::new();
    for term in rdf.terms() {
        let id = rdf.find_term(term).unwrap();
        let image = match term {
            Term::Blank { .. } if id == *u => *w,
            Term::Blank { .. } => *u,
            Term::Triple(ids) => {
                let Some(found) = rdf.find_term(&Term::Triple(ids.map(|id| images[id.index()])))
                else {
                    return false;
                };
                found
            }
            _ => id,
        };
        images.push(image);
    }
    rdf.lines().all(|line| {
        let Line::Quad(ids, None) = line else {
            panic!("default quad")
        };
        rdf.contains_line(Line::Quad(ids.map(|id: TermId| images[id.index()]), None))
    })
}

fn grants(case: &Json, input: &[u8], expected_content: &Json) -> Json {
    assert!(array(&case["capacities_read"]).contains(&case["capacity"]));
    Json::object(array(&case["capacities_read"]).iter().map(|grant| {
        let mut request = case.clone();
        request["capacity"] = grant.clone();
        let result = registry::with_read(&request, input, |file| {
            assert_eq!(&content(graph(file)), expected_content);
        });
        let status = match result {
            Ok(()) => Json::from("labelled"),
            Err(ReadStopped::Budget {
                resource: BudgetResource::Labelling,
                stage,
            }) => Json::String(format!("budget labelling stage {}", stage.code())),
            Err(other) => panic!("unexpected stop {other:?}"),
        };
        (uint(&grant["labelling_units"]).to_string(), status)
    }))
}

fn joined(
    fields: &mut Fields,
    evidence: &Evidence,
    read: &RdfGraph<'_>,
    case: &Json,
    input: &[u8],
) {
    let stats = &evidence.fold.labelled.record;
    let [cells] = evidence.fold.fresh_cells.as_slice() else {
        panic!("one connected component")
    };
    let blanks = cells
        .iter()
        .find(|ids| {
            ids.len() == evidence.blanks.len() && evidence.blanks.iter().all(|id| ids.contains(id))
        })
        .unwrap();
    let first = blanks
        .iter()
        .map(|&id| evidence.fold.lines.source(id))
        .min()
        .unwrap();
    let linked = evidence.fold.labelled.diagnostic.iter().any(|failure| {
        failure.record.path_position == 0
            && failure.record.tied_cell == blanks.len() as u64
            && &*failure.cell_source == first
    });
    assert_eq!(stats.calls.branch, 1);
    let cells = Json::array(cells.iter().map(|ids| {
        let mut ids = ids.clone();
        ids.sort_unstable_by_key(|&id| evidence.fold.lines.source(id));
        Json::array(ids.into_iter().map(|id| evidence.names[id].as_str()))
    }));
    fields.extend([
        ("Gtwin1", Json::from(stats.guaranteed)),
        ("Ptwin1", by_name(evidence)),
        (
            "reads_by_labelling_units",
            grants(case, input, &content(read)),
        ),
        (
            "transposition_before_lowering_maps_the_lines_onto_themselves",
            Json::from(transposition(&read.rdf)),
        ),
        (
            "u_and_w_are_twins_in_the_lowered_set_by_the_twin_test",
            Json::from(!linked),
        ),
        ("twin_test_failure_broken_by", render::failures(evidence)),
        ("rule_3_calls", Json::from(stats.calls.branch)),
        ("top_components", Json::from(stats.top_components)),
        ("fresh_refine_cells", cells),
    ]);
}

// This example has a single clear dictionary and no reference frames.
// Read the dictionary candidates before union, then label the RDF lines
// directly to check the case where lowering must be the identity.
fn unlowered(fields: &mut Fields, read: &RdfGraph<'_>, case: &Json, input: &[u8]) {
    use crate::v2::{
        FormedBudget, FrameField, FrameType, Header, Item, TermDefinition, forward::FrameFold,
        terms::reserve_verified,
    };
    use purrdf_core::canonical_labelling::{Line as L, Term as T, label_reference};
    assert_eq!(read.segment_extents().count(), 1);
    assert!(read.frame_failures.is_empty() && read.opaque_items.is_empty());
    let header = Header::decode(Item::first(input).unwrap().unwrap()).unwrap();
    let mut frames = read
        .frame_wire
        .iter()
        .filter(|frame| frame.frame_type == Some(FrameType::Terms as u64));
    let frame = frames.next().unwrap();
    assert!(frames.next().is_none());
    assert_eq!(frame.fold, FrameFold::Folded);
    let envelope = Item::first(&input[frame.offset..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let reservation = reserve_verified(
        envelope.read_field(FrameField::Content),
        0,
        header.registry_version(),
    )
    .unwrap();
    let payload =
        cbor::decode_deterministic(envelope.field(FrameField::Payload), cbor::Limits::DEFAULT)
            .unwrap();
    let mut budget = FormedBudget::new(limits(&case["capacity"]).0.formed_bytes);
    let decoded = reservation
        .content
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap()
        .decode(payload.as_bytes().unwrap(), &mut budget)
        .unwrap();
    assert!(decoded.terms.iter().all(|v| matches!(
        v,
        TermDefinition::Iri(_) | TermDefinition::Triple(_) | TermDefinition::Blank(_)
    )));
    let terms = RdfGraph::single_dictionary_candidates(&reservation, &decoded);
    assert!(
        read.frame_wire
            .iter()
            .all(|f| f.frame_type != Some(FrameType::Bindings as u64)
                && f.frame_type != Some(FrameType::Suppress as u64)
                && f.frame_type != Some(FrameType::Sealed as u64))
    );
    let leaves = 0_u64;
    fields.push((
        "nested_candidates",
        Json::array([u64::try_from(terms).unwrap(), leaves]),
    ));
    let leaf = |id| match read.rdf.term(id).unwrap() {
        Term::Iri(iri) => T::iri(iri.as_bytes()),
        Term::Blank { segment, label } => T::blank(&cbor::encode(&cbor::Value::Array(vec![
            cbor::Value::from(*segment),
            cbor::Value::Bytes(label.to_vec()),
        ]))),
        _ => panic!("depth-one component"),
    };
    let triple = |id| {
        let Term::Triple(ids) = read.rdf.term(id).unwrap() else {
            panic!("triple term")
        };
        let [s, p, o] = ids.map(leaf);
        T::triple(s, p, o)
    };
    let lines: Vec<_> = read
        .rdf
        .lines()
        .map(|line| match line {
            Line::Quad([s, p, o], None) => L::Quad {
                subject: leaf(s),
                predicate: leaf(p),
                object: triple(o),
                graph: None,
            },
            Line::ReifierBinding([r, t], None) => L::ReifierBinding {
                reifier: leaf(r),
                triple: triple(t),
                graph: None,
            },
            Line::Annotation([r, p, o], count, None) => L::Annotation {
                count: count.get(),
                reifier: leaf(r),
                predicate: leaf(p),
                object: leaf(o),
                graph: None,
            },
            _ => panic!("unexpected line in depth-one input"),
        })
        .collect();
    let (_, direct) = label_reference(&lines).unwrap();
    let file = read
        .read_labelling()
        .unwrap()
        .file
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap();
    assert_eq!(direct.lines, file.canonical_lines());
    assert_eq!(Some(direct.digest), file.content_digest);
    fields.push(("digest_without_6_2a", hex_text(&direct.digest)));
}

pub(super) fn extend(
    fields: &mut Fields,
    name: &str,
    evidence: &Evidence,
    read: &RdfGraph<'_>,
    case: &Json,
    input: &[u8],
) {
    let tag = match name {
        "nested-term" => {
            fields.push(("Dx", hex_text(&evidence.nodes[0].1)));
            fields.push(("canonical_file_sha256", canonical(read, case)));
            "Dlowered"
        }
        "shared-nested-term" => "Dshared",
        "two-depths" => "content_digest_of_two_depths",
        "literal-source" => {
            literal(fields, evidence);
            "Dlit"
        }
        "twins" => {
            fields.push(("positions_by_name", by_name(evidence)));
            "Dtwins"
        }
        "twins-one-component" => {
            joined(fields, evidence, read, case, input);
            "Dtwin1"
        }
        "none" => {
            assert!(evidence.inputs.is_empty() && evidence.nodes.is_empty());
            unlowered(fields, read, case, input);
            "Dnone"
        }
        _ => panic!("unknown lowering example {name}"),
    };
    fields.push((tag, content(read)));
}
