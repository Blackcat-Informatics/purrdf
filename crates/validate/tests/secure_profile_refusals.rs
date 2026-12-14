// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Each refusal rule a secure profile publishes, driven through the entry point that
//! enforces it. Every refusal runs beside the neighbouring valid case that must still
//! succeed, so a rule cannot pass by refusing everything.

use purrdf_core::governor::ResourceDimension;
use purrdf_gts::cose::{SigningKeyRef, composite};
use purrdf_gts::v2::{CompositeSigning, ReadCapacity, ReadGraph, SegmentWriter, read};
use purrdf_lex::json::record::DecodeError;
use purrdf_rdf::gts::{
    AuthenticatedGtsKeyAlgorithmV1, AuthenticatedGtsKeyV1, AuthenticatedGtsPolicyV1,
    AuthenticatedGtsSignaturePolicyV1, authenticated_gts_read_limits_v1,
    authenticated_import_gts_v1,
};
use purrdf_rdf::native_codecs::jsonld::parse_yamlld_with_options;
use purrdf_sparql_eval::{ServiceCapabilities, ServiceCapability, ServiceProfile};
use purrdf_validate::document::{self, Operation, execute};
use purrdf_validate::governors::from_parts;
use purrdf_validate::profile::{
    DOCUMENT_INGESTION, GTS_IMPORT, OFFLINE_REASONING, ProfileRefusal, QUERY_EXECUTION, admit_json,
};
use purrdf_validate::rdf_input;
use purrdf_validate::{RegimeHost, materialize_to_nquads_string_with};

const DOCUMENT_ID: &str = "purrdf-secure-document-ingestion";

fn profile_options(budgets: &str) -> Vec<u8> {
    format!(
        r#"{{"version":1,"secure_profile":{{"id":"{DOCUMENT_ID}","version":1,"budgets":{budgets}}}}}"#
    )
    .into_bytes()
}

fn parse_under(media_type: &str, document: &str, budgets: &str) -> Result<usize, String> {
    let options = profile_options(budgets);
    rdf_input::parse(document.as_bytes(), media_type, None, Some(&options))
        .map(|outcome| outcome.dataset.quad_count())
        .map_err(|diagnostic| diagnostic.code)
}

const JSON_LD: &str = r#"{"@id":"urn:s","urn:p":{"@id":"urn:o"}}"#;

/// `json-duplicate-members-refused`: a repeated member name is refused by the JSON-LD
/// parse the profile selects, and the same document without the repeat is read.
#[test]
fn a_repeated_json_member_is_refused_beside_the_unique_document() {
    assert_eq!(parse_under("application/ld+json", JSON_LD, "{}"), Ok(1));
    let repeated = r#"{"@id":"urn:s","urn:p":{"@id":"urn:o"},"urn:p":{"@id":"urn:o2"}}"#;
    assert!(parse_under("application/ld+json", repeated, "{}").is_err());
    // The document operations reject the repeat through the same request member.
    let request = format!(
        r#"{{"version":1,"format":"jsonld","secure_profile":{{"id":"{DOCUMENT_ID}","version":1}}}}"#
    );
    execute(JSON_LD.as_bytes(), request.as_bytes(), Operation::Expand).expect("unique members");
    assert!(execute(repeated.as_bytes(), request.as_bytes(), Operation::Expand).is_err());
}

/// The document profile's input, depth and value budgets bind the JSON-LD parse and the
/// expansion operation, where no profile leaves the fixed envelope in force.
#[test]
fn the_profile_budgets_bind_the_json_ld_parse_and_expansion() {
    let length = JSON_LD.len();
    assert_eq!(
        parse_under(
            "application/ld+json",
            JSON_LD,
            &format!(r#"{{"input_bytes":{length}}}"#)
        ),
        Ok(1)
    );
    assert!(
        parse_under(
            "application/ld+json",
            JSON_LD,
            &format!(r#"{{"input_bytes":{}}}"#, length - 1)
        )
        .is_err()
    );
    assert_eq!(
        parse_under("application/ld+json", JSON_LD, r#"{"json_max_depth":2}"#),
        Ok(1)
    );
    assert!(parse_under("application/ld+json", JSON_LD, r#"{"json_max_depth":1}"#).is_err());
    assert!(parse_under("application/ld+json", JSON_LD, r#"{"json_max_values":3}"#).is_err());
    assert_eq!(
        parse_under("application/ld+json", JSON_LD, r#"{"json_max_values":4}"#),
        Ok(1)
    );
    assert!(
        parse_under(
            "application/ld+json",
            JSON_LD,
            r#"{"jsonld_max_allocation_bytes":0}"#
        )
        .is_err()
    );
    // Without a profile the same document reads under the fixed envelope.
    assert_eq!(
        rdf_input::parse(JSON_LD.as_bytes(), "application/ld+json", None, None)
            .expect("no profile")
            .dataset
            .quad_count(),
        1
    );
    // A format the profile does not parse specially still obeys the input ceiling.
    let turtle = "<urn:s> <urn:p> <urn:o> .\n";
    assert_eq!(parse_under("text/turtle", turtle, "{}"), Ok(1));
    assert!(parse_under("text/turtle", turtle, r#"{"input_bytes":4}"#).is_err());
    // Another profile does not govern documents, and the profile replaces explicit controls.
    let other =
        br#"{"version":1,"secure_profile":{"id":"purrdf-secure-query-execution","version":1}}"#;
    assert!(rdf_input::options(other).is_err());
    let both = format!(
        r#"{{"version":1,"yaml_ld":{{}},"secure_profile":{{"id":"{DOCUMENT_ID}","version":1}}}}"#
    );
    assert!(rdf_input::options(both.as_bytes()).is_err());
}

/// `yaml-aliases-refused`: a YAML-LD document with an alias is refused under the
/// profile's controls and read without one, through the engine and through the shared
/// input-options boundary.
#[test]
fn a_yaml_alias_is_refused_beside_the_alias_free_document() {
    let options = DOCUMENT_INGESTION
        .admit(&[])
        .expect("defaults")
        .yaml_ld_options()
        .expect("document profile");
    let plain = "'@id': urn:s\nurn:p:\n  '@id': urn:o\n";
    let aliased = "'@id': urn:s\nurn:p: &target\n  '@id': urn:o\nurn:q: *target\n";
    parse_yamlld_with_options(plain.as_bytes(), None, &options).expect("alias-free");
    assert!(parse_yamlld_with_options(aliased.as_bytes(), None, &options).is_err());
    assert_eq!(parse_under("application/ld+yaml", plain, "{}"), Ok(1));
    assert!(parse_under("application/ld+yaml", aliased, "{}").is_err());
}

/// `no-ceiling-refused`: the profile has no spelling of a removed ceiling, and the
/// governors it builds engage every dimension.
#[test]
fn a_request_without_a_ceiling_is_refused_and_every_dimension_is_engaged() {
    admit_json("purrdf-secure-query-execution", 1, r#"{"fuel":5}"#).expect("lowered");
    for removal in [
        r#"{"fuel":null}"#,
        r#"{"fuel":"unlimited"}"#,
        r#"{"fuel":-1}"#,
        r#"{"fuel":18446744073709551615}"#,
    ] {
        assert!(
            admit_json("purrdf-secure-query-execution", 1, removal).is_err(),
            "{removal}"
        );
    }
    let admitted = QUERY_EXECUTION.admit(&[]).expect("defaults");
    let parts = admitted.governor_parts().expect("query profile");
    let governors = from_parts(&parts, None).expect("every ceiling is named");
    for dimension in [
        ResourceDimension::Fuel,
        ResourceDimension::AnswerRows,
        ResourceDimension::IntermediateCells,
        ResourceDimension::ScratchBytes,
        ResourceDimension::RemoteRequests,
    ] {
        assert_ne!(governors.limits().get(dimension), u64::MAX, "{dimension:?}");
    }
    assert!(governors.max_udf_depth().is_some());
    // A request for no ceiling beside the named ceilings is the refused combination.
    let mut unbounded = parts;
    unbounded.no_ceiling = true;
    assert!(from_parts(&unbounded, None).is_err());
}

/// `unlisted-destinations-refused`: the profile's catalog denies a destination nobody
/// listed, and admits the destination the caller lists.
#[test]
fn an_unlisted_network_destination_is_refused_beside_the_listed_one() {
    let needs = ServiceCapabilities::granting([ServiceCapability::Query]);
    let denying = QUERY_EXECUTION
        .admit(&[])
        .expect("defaults")
        .network_profile()
        .expect("query profile");
    assert!(
        denying
            .catalog()
            .authorize("https://example.org/sparql", needs)
            .is_err()
    );
    let listed = purrdf_sparql_eval::SecureHostNetworkProfileV1::new(
        denying.catalog().clone().with_service(
            "https://example.org/sparql",
            ServiceProfile::new(ServiceCapabilities::granting([ServiceCapability::Query])),
        ),
    );
    listed
        .catalog()
        .authorize("https://example.org/sparql", needs)
        .expect("listed destination");
    assert!(
        listed
            .catalog()
            .authorize("https://other.example/sparql", needs)
            .is_err()
    );
}

/// `unsupplied-imports-refused`: an `owl:imports` the table does not supply is refused,
/// and the same premise closes once the import is supplied.
#[test]
fn an_unsupplied_import_is_refused_beside_the_supplied_one() {
    let premise = "<http://example.org/ont> <http://www.w3.org/2002/07/owl#imports> \
                   <http://example.org/lib> .\n";
    let library = "<http://example.org/a> <http://example.org/p> <http://example.org/b> .\n";
    let limits = OFFLINE_REASONING
        .admit(&[])
        .expect("defaults")
        .materialize_limits(RegimeHost::Rust)
        .expect("reasoning profile");
    let run = |imports: &[(&str, &str)]| {
        materialize_to_nquads_string_with(
            "rdfs",
            premise,
            "",
            imports,
            &["http://example.org/ont"],
            &limits,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
    };
    run(&[("http://example.org/lib", library)]).expect("the import is supplied");
    assert!(run(&[]).is_err());
}

fn signed_container(signers: &[&composite::SigningKey]) -> (Vec<u8>, [u8; 32]) {
    let mut writer = SegmentWriter::new(Vec::new()).expect("writer");
    writer.add_blob(b"profile fixture", None).expect("blob");
    let head = writer
        .add_signed_commit_with_mode(
            &signers
                .iter()
                .map(|signer| SigningKeyRef::Composite(signer))
                .collect::<Vec<_>>(),
            CompositeSigning::Deterministic,
        )
        .expect("signed commit");
    (writer.into_inner(), head)
}

/// The key the container's `ordinal`th signature check names, with `signer`'s material.
fn pinned_key(
    bytes: &[u8],
    ordinal: usize,
    signer: &composite::SigningKey,
) -> AuthenticatedGtsKeyV1 {
    let ReadGraph::Second(graph) = read(bytes, ReadCapacity::default()).expect("readable") else {
        panic!("the fixture is generation 2");
    };
    AuthenticatedGtsKeyV1::new(
        graph
            .signatures
            .iter()
            .flat_map(|signature| signature.checks.iter())
            .nth(ordinal)
            .expect("the container carries that signature check")
            .key_id
            .to_vec(),
        AuthenticatedGtsKeyAlgorithmV1::Composite,
        signer.verifying_key().to_bytes().to_vec(),
    )
}

fn policy(
    keys: Vec<AuthenticatedGtsKeyV1>,
    head: [u8; 32],
    budgets: &[(&str, u64)],
) -> Result<AuthenticatedGtsPolicyV1, String> {
    let limits = GTS_IMPORT
        .admit(budgets)
        .expect("admitted budgets")
        .gts_read_limits()
        .expect("gts profile");
    AuthenticatedGtsPolicyV1::new(
        keys,
        head,
        AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
        authenticated_gts_read_limits_v1(limits),
    )
    .map_err(|diagnostic| diagnostic.code)
}

/// The four GTS rules, each refused beside the import that satisfies them.
#[test]
fn each_gts_rule_is_refused_beside_the_import_that_satisfies_it() {
    let signer = composite::SigningKey::from_bytes(&[19; 64]).expect("key");
    let (bytes, head) = signed_container(&[&signer]);
    let key = pinned_key(&bytes, 0, &signer);

    let accepted = policy(vec![key.clone()], head, &[]).expect("a complete policy");
    authenticated_import_gts_v1(&bytes, &accepted).expect("trusted key, pinned head");

    // trusted-keys-required
    assert_eq!(
        policy(Vec::new(), head, &[]).expect_err("no keys"),
        "gts-authenticated-no-trusted-keys"
    );

    // expected-head-required: a head other than the file's is refused.
    let wrong_head = policy(vec![key.clone()], [7; 32], &[]).expect("a policy");
    assert!(authenticated_import_gts_v1(&bytes, &wrong_head).is_err());

    // all-signatures-trusted: the key id resolves to other key material.
    let other = composite::SigningKey::from_bytes(&[23; 64]).expect("key");
    let impostor = AuthenticatedGtsKeyV1::new(
        key.key_id().to_vec(),
        AuthenticatedGtsKeyAlgorithmV1::Composite,
        other.verifying_key().to_bytes().to_vec(),
    );
    let untrusted = policy(vec![impostor], head, &[]).expect("a policy");
    assert!(authenticated_import_gts_v1(&bytes, &untrusted).is_err());

    // all-signatures-trusted, not any-trusted: one container signed by two keys is
    // refused while only one is trusted and imported once both are.
    let second = composite::SigningKey::from_bytes(&[29; 64]).expect("key");
    let (pair, pair_head) = signed_container(&[&signer, &second]);
    let first_key = pinned_key(&pair, 0, &signer);
    let second_key = pinned_key(&pair, 1, &second);
    let single_key_policy = policy(vec![first_key.clone()], pair_head, &[]).expect("a policy");
    assert!(authenticated_import_gts_v1(&pair, &single_key_policy).is_err());
    let two_key_policy = policy(vec![first_key, second_key], pair_head, &[]).expect("a policy");
    authenticated_import_gts_v1(&pair, &two_key_policy).expect("every signature is trusted");

    // unbounded-limits-refused: an unbounded dimension never forms a policy.
    let mut unbounded = authenticated_gts_read_limits_v1(
        GTS_IMPORT
            .admit(&[])
            .expect("defaults")
            .gts_read_limits()
            .expect("gts profile"),
    );
    unbounded.first_generation.encoded_input_bytes = usize::MAX;
    let refusal = AuthenticatedGtsPolicyV1::new(
        vec![key.clone()],
        head,
        AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
        unbounded,
    )
    .expect_err("an unbounded ceiling");
    assert_eq!(&*refusal.code, "gts-authenticated-unbounded-limits");

    // A lowered profile budget reaches the import: the exact length reads, one less does not.
    let exact = policy(
        vec![key.clone()],
        head,
        &[("encoded_input_bytes", bytes.len() as u64)],
    )
    .expect("a policy");
    authenticated_import_gts_v1(&bytes, &exact).expect("the exact encoded length");
    let short = policy(
        vec![key],
        head,
        &[("encoded_input_bytes", bytes.len() as u64 - 1)],
    )
    .expect("a policy");
    assert!(authenticated_import_gts_v1(&bytes, &short).is_err());
}

fn document_request(extra: &str) -> Vec<u8> {
    format!(
        r#"{{"version":1,"format":"jsonld","secure_profile":{{"id":"{DOCUMENT_ID}","version":1{extra}}}}}"#
    )
    .into_bytes()
}

/// A document request with the profile alone is admitted; the profile beside `yaml_ld`
/// or `expansion`, which it replaces, is refused by the profile's own exclusion. The
/// request names YAML-LD input, where `yaml_ld` controls are valid, so only the exclusion
/// can refuse it; the same controls without the profile are admitted.
#[test]
fn a_document_profile_refuses_the_controls_it_replaces() {
    document::request(&document_request(""), Operation::Expand).expect("profile alone");
    for control in [
        r#""yaml_ld":{}"#,
        r#""expansion":{"max_allocation_bytes":1024}"#,
    ] {
        let request = format!(
            r#"{{"version":1,"format":"yamlld",{control},"secure_profile":{{"id":"{DOCUMENT_ID}","version":1}}}}"#
        );
        let refusal = document::request(request.as_bytes(), Operation::Expand).expect_err(control);
        assert!(
            format!("{refusal:?}").contains("secure_profile replaces the yaml_ld and expansion"),
            "{control}: {refusal:?}"
        );
        let without = request.replace(
            &format!(r#","secure_profile":{{"id":"{DOCUMENT_ID}","version":1}}"#),
            "",
        );
        document::request(without.as_bytes(), Operation::Expand).expect("controls alone");
    }
}

/// The `secure_profile` member admits a budget at its ceiling and lower, and refuses one
/// above the ceiling, an unknown name and a non-integer value, on the document request
/// and on the input options, keeping the typed refusal as the native cause.
#[test]
fn the_profile_member_never_raises_a_budget() {
    let ceiling = 16 * 1024 * 1024_u64;
    let in_document = |budgets: &str| {
        document::request(
            &document_request(&format!(r#","budgets":{budgets}"#)),
            Operation::Expand,
        )
        .map(|_| ())
    };
    let in_options = |budgets: &str| rdf_input::options(&profile_options(budgets)).map(|_| ());
    for refuse in [&in_document as &dyn Fn(&str) -> _, &in_options] {
        refuse(&format!(r#"{{"input_bytes":{ceiling}}}"#)).expect("at the ceiling");
        refuse(r#"{"input_bytes":1}"#).expect("lowered");
        let above = refuse(&format!(r#"{{"input_bytes":{}}}"#, ceiling + 1))
            .expect_err("above the ceiling");
        let unknown = refuse(r#"{"no_such_budget":1}"#).expect_err("unknown budget");
        let fractional = refuse(r#"{"input_bytes":1.5}"#).expect_err("not an integer");
        let cause = |diagnostic: &purrdf_core::RdfDiagnostic| {
            let decode = diagnostic
                .native_cause()
                .and_then(|cause| (cause as &dyn std::error::Error).downcast_ref::<DecodeError>())
                .expect("the decode error is retained");
            decode
                .native_cause()
                .and_then(|cause| {
                    (cause as &dyn std::error::Error).downcast_ref::<ProfileRefusal>()
                })
                .expect("the typed profile refusal is the native cause")
                .clone()
        };
        assert!(matches!(
            cause(&above),
            ProfileRefusal::BudgetAboveCeiling { requested, .. } if requested == ceiling + 1
        ));
        assert!(matches!(
            cause(&unknown),
            ProfileRefusal::UnknownBudget { .. }
        ));
        assert!(matches!(
            cause(&fractional),
            ProfileRefusal::BudgetNotUnsigned { .. }
        ));
    }
}

/// `profile-request-too-large`: a request longer than the admission limit is refused before
/// it is parsed, and a request of exactly the limit still admits.
#[test]
fn an_admission_request_is_refused_above_the_byte_limit_and_admitted_at_it() {
    use purrdf_validate::profile::MAX_REQUEST_BYTES;
    let padded = |length: usize| format!("{{{}}}", " ".repeat(length - 2));
    admit_json(
        "purrdf-secure-query-execution",
        1,
        &padded(MAX_REQUEST_BYTES),
    )
    .expect("a request at the byte limit admits");
    let refusal = admit_json(
        "purrdf-secure-query-execution",
        1,
        &padded(MAX_REQUEST_BYTES + 1),
    )
    .expect_err("one byte above the limit is refused");
    assert_eq!(refusal.code(), "malformed-request");
    assert!(
        matches!(refusal, ProfileRefusal::RequestTooLarge { .. }),
        "{refusal:?}"
    );
}
