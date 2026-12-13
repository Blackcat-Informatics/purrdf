// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The versioned secure profiles, read through the shared string boundary.
//!
//! `secureProfiles()` returns every profile's identifier, version, network policy,
//! budgets and refusal rules as one JSON array. `secureProfileAdmit` selects a profile
//! by identifier and version, applies a JSON object of lowered budgets and returns the
//! admitted profile. A budget may be lowered and never raised; a refusal throws an
//! `Error` whose message begins with the refusal's stable code. No profile applies
//! unless a caller selects one.
//!
//! Admission returns the limits and bounds no operation: the host passes the admitted
//! ceilings to the query, reasoning or GTS import it runs. Only a document request or
//! RDF input options that name the document ingestion profile apply it themselves.

use wasm_bindgen::prelude::*;

/// Every secure profile at its defaults, as a JSON array.
#[wasm_bindgen(js_name = secureProfiles)]
#[must_use]
pub fn secure_profiles() -> String {
    purrdf_validate::profile::describe_all_json()
}

/// The admitted profile as JSON, or the refusal's message. The native contract test reads
/// this layer because a `JsError` is a wasm import that cannot be built natively.
pub(crate) fn admit(id: &str, version: f64, request: Option<&str>) -> Result<String, String> {
    // JavaScript numbers are doubles: a fraction, a non-finite value or an integer past
    // 2^53 would otherwise reach a real version after coercion.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the range and integrality are checked first"
    )]
    let version = if version.is_finite()
        && version.fract() == 0.0
        && version.abs() <= 9_007_199_254_740_991.0
    {
        version as i64
    } else {
        return Err(format!(
            "unsupported-version: the version must be an integer, not {version}"
        ));
    };
    purrdf_validate::profile::admit_json(id, version, request.unwrap_or(""))
        .map_err(|refusal| refusal.to_string())
}

/// Select the profile `id` at `version`, apply `request` (a JSON object of budget names
/// to lowered values, or omitted) and return the admitted profile as a JSON object.
///
/// # Errors
/// Throws for an unknown identifier or version, an unknown budget, a budget above its
/// ceiling and a malformed request.
#[wasm_bindgen(js_name = secureProfileAdmit)]
#[allow(
    clippy::needless_pass_by_value,
    reason = "wasm-bindgen receives the optional JavaScript string by value across the FFI boundary"
)]
pub fn secure_profile_admit(
    id: &str,
    version: f64,
    request: Option<String>,
) -> Result<String, JsError> {
    admit(id, version, request.as_deref()).map_err(|message| JsError::new(&message))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN: &str = include_str!("../../validate/tests/fixtures/secure-profiles-v1.json");

    /// The package reports the frozen identity, version and budgets every surface reports.
    #[test]
    fn the_wasm_surface_reports_the_frozen_profiles() {
        assert_eq!(secure_profiles(), GOLDEN.trim_end());
    }

    /// A lowered budget and the ceiling are admitted; each refusal carries its code.
    #[test]
    fn a_raised_budget_is_refused_beside_the_admitted_neighbour() {
        let lowered = admit("purrdf-secure-query-execution", 1.0, Some(r#"{"fuel":10}"#))
            .expect("a lowered budget is admitted");
        assert!(
            lowered.contains(r#""fuel":10,"max_answers":1000000"#),
            "{lowered}"
        );
        admit(
            "purrdf-secure-gts-import",
            1.0,
            Some(r#"{"work":150000000}"#),
        )
        .expect("the ceiling");
        for (id, version, request, code) in [
            (
                "purrdf-secure-query-execution",
                1.0,
                Some(r#"{"fuel":100000001}"#),
                "budget-above-ceiling",
            ),
            (
                "purrdf-secure-query-execution",
                1.0,
                Some(r#"{"nope":1}"#),
                "unknown-budget",
            ),
            (
                "purrdf-secure-query-execution",
                2.0,
                None,
                "unsupported-version",
            ),
            ("purrdf-secure-query", 1.0, None, "unknown-profile"),
            (
                "purrdf-secure-gts-import",
                1.0,
                Some("[]"),
                "malformed-request",
            ),
        ] {
            let message = admit(id, version, request).expect_err(code);
            assert!(message.starts_with(&format!("{code}: ")), "{message}");
        }
    }

    /// A JavaScript number that is not an integer version is refused; the integer beside
    /// it, which a lossy coercion would also produce, is admitted.
    #[test]
    fn a_lossy_version_is_refused_beside_the_exact_one() {
        admit("purrdf-secure-gts-import", 1.0, None).expect("version 1");
        for version in [1.5, 4_294_967_297.0, f64::NAN, f64::INFINITY, -1.0] {
            let message = admit("purrdf-secure-gts-import", version, None).expect_err("lossy");
            assert!(message.starts_with("unsupported-version: "), "{message}");
        }
    }
}
