// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The contract of the four versioned secure profiles: each profile's pinned identity,
//! version, finite defaults and network policy, and each refusal beside the neighbouring
//! request that must still be admitted.

use purrdf_validate::governors::from_parts;
use purrdf_validate::profile::{
    DOCUMENT_INGESTION, DOCUMENT_INGESTION_ID, GTS_IMPORT, GTS_IMPORT_ID, NetworkPolicy,
    OFFLINE_REASONING, OFFLINE_REASONING_ID, PROFILES, ProfileRefusal, QUERY_EXECUTION,
    QUERY_EXECUTION_ID, SecureProfile, VERSION, admit_json, describe_all_json,
};
use purrdf_validate::{RegimeHost, governors::GovernorPartsError};

/// The frozen defaults of version 1, shared with the Python, WebAssembly and C contract
/// tests. Changing one is a new profile version.
const GOLDEN: &str = include_str!("fixtures/secure-profiles-v1.json");

#[test]
fn the_four_profiles_publish_these_exact_defaults() {
    assert_eq!(describe_all_json(), GOLDEN.trim_end());
    let ids: Vec<_> = PROFILES.iter().map(|profile| profile.id()).collect();
    assert_eq!(
        ids,
        [
            DOCUMENT_INGESTION_ID,
            QUERY_EXECUTION_ID,
            OFFLINE_REASONING_ID,
            GTS_IMPORT_ID
        ]
    );
    for profile in PROFILES {
        assert_eq!(profile.version(), VERSION);
        // Every budget is finite and fits the 32-bit `usize` a wasm host has.
        assert!(
            profile
                .budgets()
                .iter()
                .all(|budget| u32::try_from(budget.ceiling).is_ok())
        );
    }
}

#[test]
fn no_profile_applies_unless_selected_and_selection_is_exact() {
    for profile in PROFILES {
        assert_eq!(
            SecureProfile::select(profile.id(), i64::from(VERSION)).expect("exact selection"),
            profile
        );
    }
    for id in [
        "",
        "purrdf-secure-query",
        "PURRDF-SECURE-QUERY-EXECUTION",
        " purrdf-secure-query-execution",
    ] {
        let refusal = SecureProfile::select(id, i64::from(VERSION)).expect_err(id);
        assert_eq!(refusal.code(), "unknown-profile");
    }
    for version in [-1, 0, 2, i64::from(u32::MAX) + 2] {
        let refusal = SecureProfile::select(QUERY_EXECUTION_ID, version).expect_err("version");
        assert_eq!(refusal.code(), "unsupported-version");
    }
}

#[test]
fn a_request_may_lower_a_budget_and_never_raise_it() {
    for profile in PROFILES {
        for budget in profile.budgets() {
            let at = profile
                .admit(&[(budget.name, budget.ceiling)])
                .expect("ceiling");
            assert_eq!(at.budget(budget.name), Some(budget.ceiling));
            let zero = profile.admit(&[(budget.name, 0)]).expect("zero");
            assert_eq!(zero.budget(budget.name), Some(0));
            let refusal = profile
                .admit(&[(budget.name, budget.ceiling + 1)])
                .expect_err(budget.name);
            assert_eq!(refusal.code(), "budget-above-ceiling");
            assert!(matches!(
                refusal,
                ProfileRefusal::BudgetAboveCeiling { requested, ceiling, .. }
                    if requested == budget.ceiling + 1 && ceiling == budget.ceiling
            ));
        }
        let refusal = profile
            .admit(&[("no_such_budget", 1)])
            .expect_err("unknown");
        assert_eq!(refusal.code(), "unknown-budget");
    }
}

#[test]
fn the_json_boundary_refuses_malformed_requests_beside_a_valid_neighbour() {
    let admitted = admit_json(QUERY_EXECUTION_ID, 1, r#"{"fuel":10}"#).expect("lowered");
    assert!(
        admitted.contains(r#""fuel":10,"max_answers":1000000"#),
        "{admitted}"
    );
    assert_eq!(
        admit_json(QUERY_EXECUTION_ID, 1, "").expect("empty"),
        admit_json(QUERY_EXECUTION_ID, 1, "{}").expect("empty object")
    );
    for request in [
        "[]",
        r#"{"fuel":-1}"#,
        r#"{"fuel":1.5}"#,
        r#"{"fuel":"10"}"#,
        r#"{"fuel":1,"fuel":2}"#,
        "{",
    ] {
        let refusal = admit_json(QUERY_EXECUTION_ID, 1, request).expect_err(request);
        assert_eq!(refusal.code(), "malformed-request", "{request}");
    }
}

#[test]
fn the_document_profile_composes_finite_reader_limits_and_refuses_aliases() {
    let admitted = DOCUMENT_INGESTION.admit(&[]).expect("defaults");
    let document = admitted.jsonld_document_limits().expect("document profile");
    assert_eq!(
        (document.max_bytes, document.max_depth, document.max_values),
        (16 << 20, 64, 1 << 20)
    );
    let yaml = admitted.yaml_ld_options().expect("document profile");
    assert!(!yaml.syntax.syntax.aliases);
    assert_eq!(yaml.syntax.syntax.max_input_bytes, 16 << 20);
    assert_eq!(
        admitted
            .jsonld_expansion_limits()
            .expect("document")
            .max_allocation_bytes,
        1 << 30
    );
    // The typed views of another profile are absent.
    assert!(admitted.governor_parts().is_none() && admitted.gts_read_limits().is_none());
}

#[test]
fn the_query_profile_builds_bounded_governors_and_a_deny_by_default_network() {
    let admitted = QUERY_EXECUTION.admit(&[]).expect("defaults");
    let parts = admitted.governor_parts().expect("query profile");
    assert_eq!(parts.named().len(), 6);
    assert!(!parts.no_ceiling);
    from_parts(&parts, None).expect("the defaults decode to a configuration");
    let mut contradictory = parts;
    contradictory.no_ceiling = true;
    assert!(matches!(
        from_parts(&contradictory, None),
        Err(GovernorPartsError::CeilingWithNoCeiling { .. })
    ));
    assert_eq!(
        QUERY_EXECUTION.network(),
        NetworkPolicy::CatalogDenyByDefault
    );
    assert!(admitted.network_profile().is_some());
    assert!(
        DOCUMENT_INGESTION
            .admit(&[])
            .expect("d")
            .network_profile()
            .is_none()
    );
}

#[test]
fn the_reasoning_profile_limits_every_regime_dimension() {
    let limits = OFFLINE_REASONING
        .admit(&[("max_join_steps", 7)])
        .expect("lowered")
        .materialize_limits(RegimeHost::Python)
        .expect("reasoning profile");
    assert_eq!(limits.max_stored_facts, Some(10_000_000));
    assert_eq!(limits.max_join_steps, Some(7));
    assert_eq!(limits.max_term_arena_bytes, Some(512 << 20));
    assert_eq!(limits.host, RegimeHost::Python);
    assert_eq!(OFFLINE_REASONING.network(), NetworkPolicy::Denied);
}

#[test]
fn the_gts_profile_is_finite_in_every_dimension_and_tighter_than_the_reader_default() {
    let limits = GTS_IMPORT
        .admit(&[])
        .expect("defaults")
        .gts_read_limits()
        .expect("gts profile");
    assert!(limits.is_finite());
    let ordinary = purrdf_gts::reader::GtsReadLimits::DEFAULT;
    assert!(limits.encoded_input_bytes < ordinary.encoded_input_bytes);
    assert!(limits.work < ordinary.work);
    assert_eq!(GTS_IMPORT.network(), NetworkPolicy::Denied);
}

/// A budget the typed view misspells would read as zero. Lowering every budget to one
/// shows each typed field takes its own budget.
#[test]
fn every_typed_field_reads_its_own_budget() {
    let ones = |profile: &'static SecureProfile| {
        let request: Vec<_> = profile
            .budgets()
            .iter()
            .map(|budget| (budget.name, 1))
            .collect();
        profile.admit(&request).expect("one is below every ceiling")
    };
    let document = ones(&DOCUMENT_INGESTION);
    let json = document.jsonld_document_limits().expect("document");
    assert_eq!(
        (
            json.max_bytes,
            json.max_depth,
            json.max_values,
            json.max_string_bytes
        ),
        (1, 1, 1, 1)
    );
    let yaml = document.yaml_ld_options().expect("document");
    assert_eq!(
        (
            yaml.syntax.syntax.max_input_bytes,
            yaml.syntax.syntax.max_allocation_bytes,
            yaml.syntax.syntax.max_occurrences,
            yaml.syntax.syntax.max_depth,
            yaml.syntax.max_documents
        ),
        (1, 1, 1, 1, 1)
    );
    assert_eq!(
        document
            .jsonld_expansion_limits()
            .expect("document")
            .max_allocation_bytes,
        1
    );
    let query = ones(&QUERY_EXECUTION).governor_parts().expect("query");
    assert_eq!(
        query
            .named()
            .iter()
            .map(|(_, ceiling)| *ceiling)
            .collect::<Vec<_>>(),
        [1; 6]
    );
    let update = ones(&QUERY_EXECUTION)
        .update_governor_parts()
        .expect("query");
    assert_eq!(update.max_answers, None);
    assert_eq!(update.named().len(), 5);
    let reasoning = ones(&OFFLINE_REASONING)
        .materialize_limits(RegimeHost::Rust)
        .expect("reasoning");
    assert_eq!(
        (
            reasoning.max_stored_facts,
            reasoning.max_join_steps,
            reasoning.max_term_arena_bytes
        ),
        (Some(1), Some(1), Some(1))
    );
    let gts = ones(&GTS_IMPORT).gts_read_limits().expect("gts");
    assert_eq!(
        [
            gts.encoded_input_bytes,
            gts.items,
            gts.encoded_frame_bytes,
            gts.decoded_frame_bytes,
            gts.decoded_blob_bytes,
            gts.total_decoded_bytes,
            gts.terms,
            gts.rows,
            gts.metadata_entries,
            gts.diagnostics,
            gts.work
        ],
        [1; 11]
    );
}

#[test]
fn a_budget_named_twice_is_refused_beside_the_single_naming() {
    let refusal = admit_json(QUERY_EXECUTION_ID, 1, r#"{"fuel":1,"fuel":1}"#).expect_err("twice");
    assert_eq!(refusal.code(), "malformed-request");
    let refusal = QUERY_EXECUTION
        .admit(&[("fuel", 1), ("fuel", 2)])
        .expect_err("twice");
    assert_eq!(refusal.code(), "malformed-request");
    QUERY_EXECUTION
        .admit(&[("fuel", 1), ("max_answers", 2)])
        .expect("distinct names");
}

/// Each malformed-request condition is its own typed refusal that keeps its data, and the
/// reader's own refusal stays reachable as the native cause.
#[test]
fn malformed_requests_keep_their_condition_data_and_native_cause() {
    use std::error::Error as _;
    let refuse = |request: &str| admit_json(QUERY_EXECUTION_ID, 1, request).expect_err(request);
    let not_json = refuse("{");
    assert!(matches!(not_json, ProfileRefusal::RequestNotJson { .. }));
    assert!(not_json.source().is_some());
    let repeated = refuse(r#"{"fuel":1,"fuel":2}"#);
    assert!(matches!(
        repeated,
        ProfileRefusal::RequestNotJson { source }
            if source.kind() == purrdf_lex::json::ErrorKind::DuplicateMember
    ));
    assert_eq!(refuse("[]"), ProfileRefusal::RequestNotObject);
    assert_eq!(
        refuse(r#"{"fuel":1.5}"#),
        ProfileRefusal::BudgetNotUnsigned {
            name: "fuel".to_owned()
        }
    );
    assert_eq!(
        QUERY_EXECUTION
            .admit(&[("fuel", 1), ("fuel", 2)])
            .expect_err("twice"),
        ProfileRefusal::BudgetRepeated {
            name: "fuel".to_owned()
        }
    );
    assert!(refuse("[]").source().is_none());
    // Every condition keeps the one host-facing code, and a valid request is admitted.
    admit_json(QUERY_EXECUTION_ID, 1, r#"{"fuel":1}"#).expect("neighbour");
}
