// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The export boundary of a published dataset to the rete dump: what it carries,
//! what it refuses and what a projection reports.

use std::path::Path;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::snapshot::{ProjectionVariant, SnapshotProjection};
use purrdf_gts::v2::{ReadCapacity, ReadGraph, read};
use purrdf_lex::json::Value;
use purrdf_rdf::gts::dataset_from_gts_v2_snapshot;
use purrdf_rdf::projections::GraphSelection;
use purrdf_rdf::rete_export::{
    RETE_MAPPING_VERSION, ReteBinding, ReteExportError, ReteExportRequest, ReteLossClass,
    ReteLossPolicy, export_rete_dump,
};

fn corpus() -> (std::path::PathBuf, Vec<Value>) {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../gts/tests/fixtures/v2/proposals/snapshot-projection-fidelity");
    let entries =
        purrdf_lex::json::read(&std::fs::read_to_string(base.join("cases.json")).unwrap()).unwrap();
    let cases = entries["cases"].as_array().unwrap().to_vec();
    (base, cases)
}

fn projection(base: &Path, case: &Value) -> SnapshotProjection {
    let input = std::fs::read(base.join(case["input_file"].as_str().unwrap())).unwrap();
    let ReadGraph::Second(graph) = read(&input, ReadCapacity::default()).unwrap() else {
        panic!("expected GTS v2")
    };
    let capacity = &case["capacity"];
    graph
        .snapshot_projection(
            purrdf_hash::hex::decode_32(case["state"].as_str().unwrap()).unwrap(),
            ProjectionVariant::Visible,
            Limit::new(capacity["labelling_units"].as_u64().unwrap()),
            &mut LabellingCapacity::new(
                capacity["labelled_lines"].as_u64().unwrap(),
                capacity["labelled_bytes_per_read"].as_u64().unwrap(),
            ),
        )
        .unwrap()
}

fn request(selection: GraphSelection, policy: ReteLossPolicy) -> ReteExportRequest {
    ReteExportRequest {
        selection,
        policy,
        binding: ReteBinding {
            gts_digest: [7; 32],
            audience: "public".to_owned(),
        },
        max_dump_bytes: 1 << 20,
    }
}

fn published(file: &str) -> (SnapshotProjection, Value) {
    let (base, cases) = corpus();
    let case = cases
        .into_iter()
        .find(|case| case["input_file"].as_str().unwrap().ends_with(file))
        .unwrap();
    (projection(&base, &case), case)
}

fn dump_of(file: &str, selection: GraphSelection, policy: ReteLossPolicy) -> String {
    let (projection, _) = published(file);
    let dataset = dataset_from_gts_v2_snapshot(&projection).unwrap();
    export_rete_dump(&dataset, &request(selection, policy))
        .unwrap()
        .nquads()
        .to_owned()
}

/// Every statement of a published dataset reaches the dump, and the one shape
/// the dump cannot spell, a named graph with no statement, is refused by a
/// lossless request and counted by a projection that accepts it.
#[test]
fn a_lossless_export_carries_every_statement_and_refuses_only_an_empty_graph() {
    let (base, cases) = corpus();
    let mut exported = 0;
    for case in &cases {
        let projection = projection(&base, case);
        let Ok(dataset) = dataset_from_gts_v2_snapshot(&projection) else {
            continue;
        };
        let expected = &case["visible"];
        // The strict conversion folds language tags, which can make two
        // bytewise statements one RDF statement.
        let quads = expected["quads"].as_u64().unwrap() - dataset.coalesced_quads as u64;
        let empty = expected["empty_graphs"].as_u64().unwrap();
        let lossless = export_rete_dump(
            &dataset,
            &request(GraphSelection::All, ReteLossPolicy::lossless()),
        );
        if empty == 0 {
            assert_eq!(lossless.unwrap().statements(), quads, "{case}");
        } else {
            assert_eq!(
                lossless.unwrap_err(),
                ReteExportError::Unrepresentable {
                    class: ReteLossClass::EmptyNamedGraph,
                    count: empty
                },
                "{case}"
            );
        }
        let projecting = export_rete_dump(
            &dataset,
            &request(
                GraphSelection::All,
                ReteLossPolicy::projecting([ReteLossClass::EmptyNamedGraph]),
            ),
        )
        .unwrap();
        assert_eq!(projecting.statements(), quads, "{case}");
        assert_eq!(projecting.nquads().lines().count() as u64, quads, "{case}");
        assert_eq!(projecting.loss().is_lossless(), empty == 0, "{case}");
        exported += 1;
    }
    assert_eq!(exported, 9, "one case is refused by the strict conversion");
}

/// A triple term, a nested triple term, a reifier with its annotation and a
/// base direction are written in the RDF 1.2 spelling the upstream builder
/// reads, with blank nodes numbered in term order.
#[test]
fn the_dump_spells_triple_terms_reifiers_and_directions_in_rdf12_nquads() {
    let all = || GraphSelection::All;
    let lossless = ReteLossPolicy::lossless;
    assert_eq!(
        dump_of("project__triple-term-nested.bin", all(), lossless()),
        "<http://e/o> <http://e/p> <<( <http://e/s> <http://e/p> <<( <http://e/a> <http://e/b> <http://e/c> )>> )>> .\n"
    );
    assert_eq!(
        dump_of("project__reifier-annotation.bin", all(), lossless()),
        "<http://e/r> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( <http://e/s> <http://e/p> <http://e/o> )>> <http://e/g> .\n\
         <http://e/r> <http://e/q> <http://e/v> <http://e/g> .\n"
    );
    assert_eq!(
        dump_of("directed.bin", all(), lossless()),
        "<urn:s> <urn:p> \"x\"@en--ltr .\n<urn:s> <urn:p> \"x\"@en--rtl .\n"
    );
}

/// A selection exports exactly the chosen graphs, a blank node keeps the label
/// it has in the whole export, and a graph the dataset does not declare is
/// refused while its declared neighbour is exported.
#[test]
fn a_selection_exports_the_chosen_graphs_with_stable_blank_labels() {
    let named = |graphs: &[&str], default_graph| {
        GraphSelection::include(
            default_graph,
            graphs.iter().map(|graph| (*graph).to_owned()).collect(),
        )
        .unwrap()
    };
    let policy = || ReteLossPolicy::projecting([ReteLossClass::EmptyNamedGraph]);
    let file = "blank-nodes/source.bin";
    let whole = dump_of(file, GraphSelection::All, policy());
    let one = dump_of(file, named(&["https://example.org/g1"], false), policy());
    assert_eq!(
        one,
        "_:b1 <https://example.org/p2> <https://example.org/c> <https://example.org/g1> .\n"
    );
    assert!(
        whole.contains(one.as_str()),
        "the label of `_:b1` is the same"
    );
    let default_only = dump_of(file, named(&[], true), policy());
    assert_eq!(default_only.lines().count(), 5);
    assert!(
        default_only
            .lines()
            .all(|line| !line.contains("example.org/g"))
    );

    let (projection, _) = published(file);
    let dataset = dataset_from_gts_v2_snapshot(&projection).unwrap();
    let refused = export_rete_dump(
        &dataset,
        &request(named(&["https://example.org/absent"], false), policy()),
    );
    assert_eq!(
        refused.unwrap_err(),
        ReteExportError::UnknownGraph("https://example.org/absent".to_owned())
    );
}

/// The byte limit refuses a dump one byte over it and admits a dump that
/// fills it exactly.
#[test]
fn the_dump_limit_refuses_one_byte_over_and_admits_the_exact_size() {
    let (projection, _) = published("directed.bin");
    let dataset = dataset_from_gts_v2_snapshot(&projection).unwrap();
    let size = dump_of(
        "directed.bin",
        GraphSelection::All,
        ReteLossPolicy::lossless(),
    )
    .len();
    let mut exact = request(GraphSelection::All, ReteLossPolicy::lossless());
    exact.max_dump_bytes = size;
    assert_eq!(
        export_rete_dump(&dataset, &exact).unwrap().nquads().len(),
        size
    );
    exact.max_dump_bytes = size - 1;
    assert_eq!(
        export_rete_dump(&dataset, &exact).unwrap_err(),
        ReteExportError::DumpTooLarge { limit: size - 1 }
    );
}

/// The publication metadata binds the GTS digest, the audience, the mapping
/// version and the digests of the dump and of the `.rete` bytes it was given.
#[test]
fn the_metadata_binds_the_snapshot_audience_mapping_and_output() {
    let (projection, _) = published("directed.bin");
    let dataset = dataset_from_gts_v2_snapshot(&projection).unwrap();
    let dump = export_rete_dump(
        &dataset,
        &request(GraphSelection::All, ReteLossPolicy::lossless()),
    )
    .unwrap();
    let rete = b"a rete file";
    let metadata = dump.metadata(rete);
    assert_eq!(metadata.gts_digest, "07".repeat(32));
    assert_eq!(metadata.audience, "public");
    assert_eq!(metadata.mapping_version, RETE_MAPPING_VERSION);
    assert_eq!(
        metadata.output_digest,
        purrdf_hash::hex::encode(purrdf_hash::blake3::hash(rete).as_bytes())
    );
    assert_ne!(metadata.output_digest, metadata.dump_digest);
    assert!(metadata.lossless);
    assert_ne!(
        dump.metadata(b"another file").output_digest,
        metadata.output_digest
    );
    use purrdf_lex::json::record::ToJson;
    let json = purrdf_lex::json::write_compact(&metadata.to_json());
    assert!(json.starts_with(&format!(
        "{{\"gts_digest\":\"{}\",\"audience\":\"public\",\"mapping_version\":\"{RETE_MAPPING_VERSION}\"",
        "07".repeat(32)
    )));
}
