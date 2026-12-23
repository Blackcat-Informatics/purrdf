// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Origin of a validation entry in the data-shapes and Advanced Features manifests.

use purrdf_shacl_conformance::{W3C_SUITE_COMMIT, W3cCase};
use purrdf_testkit::cases::Source;

/// The revision of the DASH fixtures converted to the SHACL manifest format.
const DASH_COMMIT: &str = "5b46638cadde2e32efaed0ee53fc2545d5c0a179";

pub(super) fn source(case: &W3cCase) -> Source<'static> {
    let (origin, revision) = if case.advanced_features {
        match case.id.as_str() {
            "af/expression/node-by-expression-001"
            | "af/expression/node-expr-shnex-001"
            | "af/expression/node-expr-shnex-002" => ("first-party SHACL-AF seam", "first-party"),
            "af/expression/booleans-001"
            | "af/function/callSPARQLFunction"
            | "af/function/simpleSPARQLFunction-args"
            | "af/function/simpleSPARQLFunction-boolean"
            | "af/target/sparqlTarget-001"
            | "af/target/sparqlTargetType-001" => ("RDFLib/pySHACL DASH tests", DASH_COMMIT),
            id => panic!("no source revision for SHACL Advanced Features case {id}"),
        }
    } else {
        ("W3C data-shapes", W3C_SUITE_COMMIT)
    };
    Source {
        origin,
        root: "vectors/shacl",
        revision,
        profile: case.profile.id(),
    }
}
