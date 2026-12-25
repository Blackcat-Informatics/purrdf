// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared explicit canonical-search policy and exact host execution evidence.

use purrdf_core::rdfc12::{
    CANON_PRESENTATION_FLAT_ASSERTION_ID, CANON_PRESENTATION_FLAT_ASSERTION_VERSION,
    CANON_PRESENTATION_OVERLAY_ID, CANON_PRESENTATION_OVERLAY_VERSION, CANON_PROFILE_ID, CanonHash,
    CanonPresentation,
};
use purrdf_core::{
    CANON_LABELLING_NAME, CANON_PRESENTATION_LINES_ID, CANON_PRESENTATION_LINES_VERSION,
    CanonError, CanonOutput, CanonPhase, CanonSelection, SearchConfiguration, SearchEvent,
    SearchPolicy, SearchReceipt, SearchRefusal,
};
use purrdf_lex::json::Value;

/// One host request's original outcome and only its own finalized run receipts.
#[derive(Debug)]
pub struct CanonicalExecution<T, E> {
    /// The unchanged native value or original typed failure.
    pub result: Result<T, E>,
    /// Every constituent run, with independent per-run ceilings.
    pub receipts: Vec<SearchReceipt>,
}

/// Execute one host request with an explicit policy and optional caller signal.
/// A fresh owned control prevents stale receipts from another request appearing
/// in this result, including when the operation fails.
pub fn execute<T, E>(
    policy: SearchPolicy,
    stop: Option<&dyn purrdf_core::StopSignal>,
    operation: impl FnOnce(&mut purrdf_core::CanonicalizationControl<'_>) -> Result<T, E>,
) -> CanonicalExecution<T, E> {
    let mut control = purrdf_core::CanonicalizationControl::new(policy, stop);
    let result = operation(&mut control);
    CanonicalExecution {
        result,
        receipts: control.into_receipts(),
    }
}

/// Find the original resident canonicalization cause in a native source chain.
/// This inspects actual error types and never classifies rendered messages.
#[must_use]
pub fn native_canonical_cause<'a>(
    mut error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a CanonError> {
    loop {
        if let Some(cause) = error.downcast_ref::<CanonError>() {
            return Some(cause);
        }
        error = error.source()?;
    }
}

/// A host service failure retaining the original native canonicalization cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalServiceError {
    /// An existing service diagnostic, unrelated to canonicalization.
    Text(String),
    /// A policy outside the unsigned canonical decimal grammar.
    PolicySyntax {
        /// Exact rejected text.
        input: String,
    },
    /// A syntactically valid decimal outside the unsigned 64-bit range.
    PolicyOverflow {
        /// Exact rejected decimal.
        input: String,
        /// Original integer parser refusal.
        cause: std::num::ParseIntError,
    },
    /// The actual native failure, with the operation that requested identity.
    Canonical {
        /// The operation's caller-facing context.
        context: String,
        /// The original native cause, never reconstructed from its rendering.
        cause: Box<CanonError>,
    },
}

impl std::fmt::Display for CanonicalServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(message) => f.write_str(message),
            Self::PolicySyntax { .. } | Self::PolicyOverflow { .. } => f.write_str(
                "canonical search policy must be unlimited or an unsigned decimal u64 without leading zeros",
            ),
            Self::Canonical { context, cause } => {
                write!(f, "{context} was refused canonicalization: {cause}")
            }
        }
    }
}

impl std::error::Error for CanonicalServiceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Text(_) | Self::PolicySyntax { .. } => None,
            Self::PolicyOverflow { cause, .. } => Some(cause),
            Self::Canonical { cause, .. } => Some(cause.as_ref()),
        }
    }
}

impl thin_rust_error::StructuredError for CanonicalServiceError {
    thin_rust_error::error_visit! {
        Text(message) => "canonical-service-message" { "message" => Message(message) },
        PolicySyntax { input } => "canonical-policy-syntax" { "input" => Text(input) },
        PolicyOverflow { input, cause } => "canonical-policy-overflow" {
            "input" => Text(input), "cause" => Cause(cause),
        },
        Canonical { context, cause } => "canonical-service-refused" {
            "context" => Text(context), "cause" => Cause(cause.as_ref()),
        },
    }
}

thin_rust_error::variant_from!(CanonicalServiceError { Text(String) });

/// Decode one required policy: `unlimited`, or a canonical unsigned decimal limit.
/// Every host uses this exact grammar; omission never selects a finite ceiling.
///
/// # Errors
/// Refuses malformed text, a sign, leading zeros and values outside `u64`.
pub fn parse_policy(text: &str) -> Result<SearchPolicy, CanonicalServiceError> {
    if text == "unlimited" {
        return Ok(SearchPolicy::Unlimited);
    }
    if text.is_empty()
        || (text != "0" && text.starts_with('0'))
        || !text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(CanonicalServiceError::PolicySyntax { input: text.into() });
    }
    text.parse()
        .map(SearchPolicy::Finite)
        .map_err(|cause| CanonicalServiceError::PolicyOverflow {
            input: text.into(),
            cause,
        })
}

/// Exact host receipt snapshots. Integer coordinates and counters are decimal
/// strings so a JavaScript JSON reader cannot round values above `2^53`.
/// Receipt arrays describe this operation's supplied slice, never an aggregate ceiling.
#[must_use]
pub fn receipts_json(receipts: &[SearchReceipt]) -> Value {
    Value::Array(receipts.iter().map(receipt_json).collect())
}

fn selection_json(selection: &CanonSelection) -> Value {
    match selection {
        CanonSelection::Dataset => Value::object([("kind", Value::from("dataset"))]),
        CanonSelection::NamedGraph(iri) => Value::object([
            ("kind", Value::from("named-graph")),
            ("iri", Value::from(iri.clone())),
        ]),
    }
}

const fn output_name(output: CanonOutput) -> &'static str {
    match output {
        CanonOutput::Document => "document",
        CanonOutput::RelabeledDataset => "relabeled-dataset",
        CanonOutput::RelabeledMapping => "relabeled-mapping",
        CanonOutput::Sha256Digest => "sha256-digest",
        CanonOutput::Blake3Digest => "blake3-digest",
        CanonOutput::DocumentSha256Digest => "document-sha256-digest",
        CanonOutput::LinesDigest => "lines-digest",
        CanonOutput::Lines => "lines",
        CanonOutput::DocumentLinesDigest => "document-lines-digest",
    }
}

fn receipt_json(receipt: &SearchReceipt) -> Value {
    let configuration = match &receipt.configuration {
        SearchConfiguration::Rdfc10 { hash, output } => Value::object([
            ("algorithm", Value::from("RDFC-1.0")),
            ("version", Value::from("1")),
            (
                "label_hash",
                Value::from(match hash {
                    CanonHash::Sha256 => "sha256",
                    CanonHash::Sha384 => "sha384",
                }),
            ),
            ("presentation", Value::from("canonical-n-quads")),
            ("presentation_version", Value::from("1")),
            ("selection", selection_json(&CanonSelection::Dataset)),
            ("output", Value::from(output_name(*output))),
        ]),
        SearchConfiguration::Rdfc {
            profile_version,
            hash,
            presentation,
            selection,
            output,
        } => {
            let (presentation_id, presentation_version) = match presentation {
                CanonPresentation::Overlay => (
                    CANON_PRESENTATION_OVERLAY_ID,
                    CANON_PRESENTATION_OVERLAY_VERSION,
                ),
                CanonPresentation::FlatAssertion => (
                    CANON_PRESENTATION_FLAT_ASSERTION_ID,
                    CANON_PRESENTATION_FLAT_ASSERTION_VERSION,
                ),
            };
            Value::object([
                ("algorithm", Value::from(CANON_PROFILE_ID)),
                ("version", Value::from(profile_version.to_string())),
                (
                    "label_hash",
                    Value::from(match hash {
                        CanonHash::Sha256 => "sha256",
                        CanonHash::Sha384 => "sha384",
                    }),
                ),
                ("presentation", Value::from(presentation_id)),
                (
                    "presentation_version",
                    Value::from(presentation_version.to_string()),
                ),
                ("selection", selection_json(selection)),
                ("output", Value::from(output_name(*output))),
            ])
        }
        SearchConfiguration::Labelling {
            version,
            selection,
            output,
        } => Value::object([
            ("algorithm", Value::from(CANON_LABELLING_NAME)),
            ("version", Value::from(version.to_string())),
            ("presentation", Value::from(CANON_PRESENTATION_LINES_ID)),
            (
                "presentation_version",
                Value::from(CANON_PRESENTATION_LINES_VERSION.to_string()),
            ),
            ("selection", selection_json(selection)),
            ("output", Value::from(output_name(*output))),
        ]),
        SearchConfiguration::DatasetStateV1 => {
            Value::object([("algorithm", Value::from("dataset-state-v1"))])
        }
        SearchConfiguration::ComparisonPreparation => Value::object([(
            "algorithm",
            Value::from("structural-comparison-preparation"),
        )]),
    };
    Value::object([
        ("configuration", configuration),
        (
            "policy",
            match receipt.policy {
                SearchPolicy::Unlimited => Value::from("unlimited"),
                SearchPolicy::Finite(limit) => {
                    Value::object([("finite", Value::from(limit.to_string()))])
                }
            },
        ),
        (
            "charging_version",
            Value::from(receipt.charging_version.to_string()),
        ),
        (
            "charged_work",
            Value::from(receipt.work.total().to_string()),
        ),
        (
            "events",
            Value::object([
                (
                    "rdfc_frame",
                    Value::from(receipt.work.count(SearchEvent::RdfcFrame).to_string()),
                ),
                (
                    "rdfc_permutation",
                    Value::from(receipt.work.count(SearchEvent::RdfcPermutation).to_string()),
                ),
                (
                    "state_node",
                    Value::from(receipt.work.count(SearchEvent::StateNode).to_string()),
                ),
                (
                    "state_candidate",
                    Value::from(receipt.work.count(SearchEvent::StateCandidate).to_string()),
                ),
                (
                    "state_automorphism",
                    Value::from(
                        receipt
                            .work
                            .count(SearchEvent::StateAutomorphism)
                            .to_string(),
                    ),
                ),
                (
                    "labelling_unit",
                    Value::from(receipt.work.count(SearchEvent::LabellingUnit).to_string()),
                ),
            ]),
        ),
        (
            "phase",
            Value::from(match receipt.phase {
                CanonPhase::Preparation => "preparation",
                CanonPhase::Search => "search",
                CanonPhase::Output => "output",
            }),
        ),
        ("completed", Value::from(receipt.completed)),
        (
            "observed_refusal",
            match receipt.observed_refusal {
                None => Value::Null,
                Some(refusal) => Value::from(match refusal {
                    SearchRefusal::Limit => "finite-limit",
                    SearchRefusal::Stopped => "caller-stop",
                    SearchRefusal::CounterCapacity => "counter-capacity",
                }),
            },
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The route the Python binding takes for a refused request, short of the
    /// PyO3 attribute writes: the operation's error passes through `execute`,
    /// its original cause is found down the source chain and published through
    /// `to_json`. A source inconsistency arrives with its own code; a stop
    /// wrapped the same way keeps its own.
    #[test]
    fn a_wrapped_source_inconsistency_is_found_and_published_with_its_own_code() {
        let refused = |cause: CanonError| {
            let request = execute(SearchPolicy::Unlimited, None, |_| {
                Err::<(), _>(CanonicalServiceError::Canonical {
                    context: "canonical document".to_owned(),
                    cause: Box::new(cause),
                })
            });
            let error = request.result.expect_err("the operation refuses");
            let cause = native_canonical_cause(&error)
                .cloned()
                .expect("the original cause is found");
            let fields = crate::native_error::to_json(&cause).unwrap().to_string();
            (cause, fields)
        };
        let (cause, fields) = refused(CanonError::SourceInconsistent);
        assert_eq!(cause, CanonError::SourceInconsistent);
        assert!(fields.contains("canonical-source-inconsistent"), "{fields}");
        let (cause, fields) = refused(CanonError::Stopped);
        assert_eq!(cause, CanonError::Stopped);
        assert!(
            !fields.contains("canonical-source-inconsistent"),
            "{fields}"
        );
    }

    #[test]
    fn host_policy_requires_an_explicit_exact_u64_and_receipts_preserve_it() {
        for text in [
            "",
            " 1",
            "1 ",
            "+1",
            "-1",
            "00",
            "01",
            "18446744073709551616X",
        ] {
            let error = parse_policy(text).unwrap_err();
            assert!(
                matches!(&error, CanonicalServiceError::PolicySyntax { input } if input == text)
            );
            let fields = crate::native_error::to_json(&error).unwrap().to_string();
            assert!(fields.contains("canonical-policy-syntax"), "{fields}");
        }
        let overflow = parse_policy("18446744073709551616").unwrap_err();
        let fields = crate::native_error::to_json(&overflow).unwrap().to_string();
        for field in [
            "18446744073709551616",
            "canonical-policy-overflow",
            "std-integer-parse",
        ] {
            assert!(fields.contains(field), "{fields}");
        }
        assert_eq!(parse_policy("unlimited").unwrap(), SearchPolicy::Unlimited);
        let dataset = purrdf_core::RdfDatasetBuilder::new().freeze().unwrap();
        for limit in [0, 9_007_199_254_740_993, u64::MAX] {
            let policy = parse_policy(&limit.to_string()).unwrap();
            assert_eq!(policy, SearchPolicy::Finite(limit));
            let request = execute(policy, None, |control| {
                purrdf_core::try_canonicalize(&dataset, control)
            });
            assert_eq!(request.result.unwrap().nquads(), "");
            let encoded = receipts_json(&request.receipts).to_string();
            assert!(
                encoded.contains(&format!("\"finite\":\"{limit}\"")),
                "{encoded}"
            );
            assert!(encoded.contains("\"charged_work\":\"0\""), "{encoded}");
            assert!(
                encoded.contains("\"algorithm\":\"nested-refinement-labelling\""),
                "{encoded}"
            );
            assert!(encoded.contains("\"labelling_unit\":\"0\""), "{encoded}");
        }
    }
}
