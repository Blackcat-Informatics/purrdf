// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source pointers and property identities across schema projections.

use super::*;
use purrdf_hash::error::ErrorValue;
use purrdf_testkit::error_capture::Capture;

#[test]
fn namespace_refusals_name_the_input_member_through_triples_and_cardinality() {
    let import = |schema: Value| {
        let document =
            json!({"$defs":{"Record":{"type":"object","properties":{"ex:value":schema}}}});
        import_json_schema(&document.to_string(), &config())
    };
    for (schema, suffix) in [
        (
            json!({"const":{"@id":{"@id":"ex:","ex:p":"x"}}}),
            "const/@id/@id",
        ),
        (
            json!({"const":{"@id":{"@id":"ex:s","ex:p":{"@id":"ex:"}}}}),
            "const/@id/ex:p/@id",
        ),
        (
            json!({"type":"array","items":{"const":{"@id":"ex:"}}}),
            "items/const/@id",
        ),
        (
            json!({"type":"array","contains":{"const":{"@id":"ex:"}}}),
            "contains/const/@id",
        ),
        (
            json!({"type":"array","allOf":[{"contains":{"const":{"@id":"ex:"}}}]}),
            "allOf/0/contains/const/@id",
        ),
        (
            json!({"anyOf":[{"const":{"@id":"ex:"}},{"type":"array","items":{"const":{"@id":"ex:"}}}]}),
            "anyOf/1/items/const/@id",
        ),
    ] {
        let error = import(schema).expect_err("empty local name");
        let capture = Capture::read(&error);
        assert_eq!(capture.code, "schema-import-namespace");
        let expected = format!("#/$defs/Record/properties/ex:value/{suffix}");
        assert!(
            matches!(capture.field("path"),ErrorValue::Text(actual) if actual==expected),
            "{error}"
        );
    }
    import(json!({"const":{"@id":{"@id":"ex:s","ex:p":{"@id":"ex:o"}}}}))
        .expect("complete embedded triple");
}

#[test]
fn shared_fields_preserve_the_definition_pointer_and_the_using_property() {
    let shared = |body: &Value, limits: &SchemaImportConfig| {
        let document = json!({"$defs":{
            "Record":{"type":"object","properties":{"ex:value":{"$ref":"#/$defs/OntologyField1"}}},
            "OntologyField1":body
        }});
        import_schema_value_with_fields(
            JSON_SCHEMA_SOURCE,
            &document,
            limits,
            &BTreeSet::from(["OntologyField1".to_owned()]),
        )
    };
    let one = config().with_shared_expansion_limit(1);
    let allowed = shared(&Value::Bool(true), &one).expect("optional unconstrained property");
    assert!(allowed.shapes.node_shapes[0].property_shapes.is_empty());
    let denied = shared(&Value::Bool(false), &one).expect("prohibited property");
    assert!(matches!(
        denied.shapes.node_shapes[0].property_shapes[0]
            .constraints
            .as_slice(),
        [Constraint::MaxCount(0)]
    ));
    let refused = shared(&Value::Bool(true), &config().with_shared_expansion_limit(0))
        .expect_err("Boolean field still charges one node");
    assert_eq!(Capture::read(&refused).code, "schema-import-expansion");

    let bad = json!({"type":"array","items":{"const":{"@id":"ex:"}}});
    let refusal = shared(&bad, &config()).expect_err("invalid name in shared items");
    assert!(matches!(
        Capture::read(&refusal).field("path"),
        ErrorValue::Text("#/$defs/OntologyField1/items/const/@id")
    ));
    let budget =
        shared(&bad, &config().with_shared_expansion_limit(0)).expect_err("expansion at use");
    let capture = Capture::read(&budget);
    assert_eq!(capture.code, "schema-import-expansion");
    assert!(matches!(
        capture.field("path"),
        ErrorValue::Text("#/$defs/Record/properties/ex:value")
    ));

    let list = json!({"anyOf":[
        {"type":"object","properties":{"@list":{"type":"array","items":{"type":"string"}}},"required":["@list"]},
        {"type":"object","properties":{"@id":{"type":"string"}},"required":["@id"]}
    ]});
    let member_id = |imported: ImportedShapes| {
        imported.shapes.node_shapes[0].property_shapes[0]
            .constraints
            .iter()
            .find_map(|constraint| match constraint {
                Constraint::MemberShape(member) => Some(member.id.clone()),
                _ => None,
            })
            .expect("list member")
    };
    let inline = |body: &Value| {
        let document = json!({"$defs":{"Record":{"type":"object","properties":{"ex:value":body}}}});
        member_id(
            import_schema_value_from(JSON_SCHEMA_SOURCE, &document, &config())
                .expect("inline property"),
        )
    };
    let id = inline(&list);
    let array = json!({"type":"array","items":list});
    assert_eq!(inline(&array), id);
    assert_eq!(
        member_id(shared(&array, &config()).expect("shared property")),
        id
    );
}
