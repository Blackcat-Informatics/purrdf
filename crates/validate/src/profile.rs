// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The versioned secure profiles a host selects for hostile input, and the one reading of
//! them every host shares.
//!
//! A secure profile is a named, versioned composition of the budget types the engine
//! already has. It carries finite budgets, a network policy and a short list of refusal
//! rules the profile's entry points already enforce. Four profiles exist:
//!
//! | Identifier | Composes |
//! |---|---|
//! | [`DOCUMENT_INGESTION_ID`] | the JSON-LD source document limits, the YAML-LD admission controls and the JSON-LD expansion allocation |
//! | [`QUERY_EXECUTION_ID`] | the SPARQL execution governors and the deny-by-default host network profile |
//! | [`OFFLINE_REASONING_ID`] | the entailment-regime evaluation limits |
//! | [`GTS_IMPORT_ID`] | the GTS whole-read limits and the caller-pinned authenticated import |
//!
//! # Explicit selection
//!
//! No profile applies by default. A caller names a profile by identifier and version
//! ([`SecureProfile::select`]) and receives its budgets ([`SecureProfile::admit`]); a
//! library entry point that never received one runs under the limits it always had. An
//! identifier or version that names nothing is refused, never mapped to a neighbour.
//!
//! # Budgets are ceilings
//!
//! The values a profile publishes are the largest a caller may select under it. A request
//! may lower any budget and may not raise one, name an unknown one or remove one. A caller
//! that needs more than a profile allows selects no profile and states its own limits on
//! the bounded entry points. Admitting an empty request yields the profile's defaults.
//!
//! # One reading for every host
//!
//! [`describe_all_json`] and [`admit_json`] are the string boundary the Python, WebAssembly
//! and C surfaces call: the same identifiers, versions, budgets, network policies, rules and
//! refusals on every host. A refusal's [`ProfileRefusal::code`] is stable.
//!
//! # Admission describes; the host applies
//!
//! Only the document ingestion profile is consumed by the operation it governs: a document
//! request or the RDF input options name it in their `secure_profile` member, and the
//! parse then runs under its limits. Admitting the query, offline reasoning or GTS import
//! profile returns the limits and installs nothing. The host passes
//! [`AdmittedProfile::governor_parts`] (or [`AdmittedProfile::update_governor_parts`]) to
//! the governors of the query it runs, configures that query's transport from
//! [`AdmittedProfile::network_profile`], passes [`AdmittedProfile::materialize_limits`] to
//! the materialization it starts, and builds the authenticated import policy from
//! [`AdmittedProfile::gts_read_limits`] beside the trusted keys and expected head it
//! pins. An operation started without those values runs under the limits it was given, not
//! the admitted ones, and admission is no evidence that the key, head or signature checks
//! of an import ran.
//!
//! # What a profile does not govern
//!
//! A profile names no wall deadline: elapsed time is the host's clock, and the host
//! supplies it as the evaluator's stop signal. A profile never performs a network exchange;
//! the query profile's policy says which exchanges the host's transport may authorize.

use std::cell::RefCell;
use std::fmt;

use purrdf_gts::reader::GtsReadLimits;
use purrdf_lex::allocation::{Ceiling, Memory};
use purrdf_lex::json::record::{DecodeError, Record, RecordAllocation, Within};
use purrdf_lex::json::{self, Object, Value};
use purrdf_lex::yaml::{SyntaxLimits, SyntaxProjectionLimits, SyntaxStreamLimits};
use purrdf_rdf::native_codecs::jsonld::{
    JsonLdDocumentLimits, JsonLdExpansionLimits, YamlLdOptions,
};
use purrdf_sparql_eval::{
    SECURE_HOST_NETWORK_PROFILE_V1, SecureHostNetworkProfileV1, ServiceCatalog,
};

use crate::governors::GovernorParts;
use crate::regime::{MaterializeLimits, RegimeHost};

/// The identifier of the hostile document ingestion profile.
pub const DOCUMENT_INGESTION_ID: &str = "purrdf-secure-document-ingestion";
/// The identifier of the hostile query execution profile.
pub const QUERY_EXECUTION_ID: &str = "purrdf-secure-query-execution";
/// The identifier of the offline reasoning profile.
pub const OFFLINE_REASONING_ID: &str = "purrdf-secure-offline-reasoning";
/// The identifier of the authenticated GTS import profile.
pub const GTS_IMPORT_ID: &str = "purrdf-secure-gts-import";

/// The version every profile is published at.
pub const VERSION: u32 = 1;

const MIB: u64 = 1 << 20;

/// One finite budget: its stable name and the largest value a caller may select.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// The budget's stable name, spelled identically on every host.
    pub name: &'static str,
    /// The profile's default, which is also the largest admitted value.
    pub ceiling: u64,
}

/// What a profile permits a host to do on the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// No network exchange of any kind. The profile's entry points take no transport.
    Denied,
    /// A federated or `LOAD` exchange reaches only a destination the caller lists in a
    /// [`ServiceCatalog`]; the catalog denies every other destination
    /// ([`SECURE_HOST_NETWORK_PROFILE_V1`]).
    CatalogDenyByDefault,
}

impl NetworkPolicy {
    /// The policy's stable name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::CatalogDenyByDefault => "catalog-deny-by-default",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    DocumentIngestion,
    QueryExecution,
    OfflineReasoning,
    GtsImport,
}

/// One versioned secure profile.
#[derive(Debug, PartialEq, Eq)]
pub struct SecureProfile {
    kind: Kind,
    id: &'static str,
    version: u32,
    network: NetworkPolicy,
    budgets: &'static [Budget],
    rules: &'static [&'static str],
}

const fn budget(name: &'static str, ceiling: u64) -> Budget {
    Budget { name, ceiling }
}

/// The hostile document ingestion profile, version 1.
pub static DOCUMENT_INGESTION: SecureProfile = SecureProfile {
    kind: Kind::DocumentIngestion,
    id: DOCUMENT_INGESTION_ID,
    version: VERSION,
    network: NetworkPolicy::Denied,
    budgets: &[
        budget("input_bytes", 16 * MIB),
        budget("json_max_depth", 64),
        budget("json_max_values", 1 << 20),
        budget("json_max_string_bytes", 4 * MIB),
        budget("yaml_max_documents", 1024),
        budget("yaml_max_occurrences", 1 << 20),
        budget("yaml_max_depth", 64),
        budget("yaml_max_allocation_bytes", 128 * MIB),
        budget("jsonld_max_allocation_bytes", 1 << 30),
    ],
    rules: &["json-duplicate-members-refused", "yaml-aliases-refused"],
};

/// The hostile query execution profile, version 1.
pub static QUERY_EXECUTION: SecureProfile = SecureProfile {
    kind: Kind::QueryExecution,
    id: QUERY_EXECUTION_ID,
    version: VERSION,
    network: NetworkPolicy::CatalogDenyByDefault,
    budgets: &[
        budget("fuel", 100_000_000),
        budget("max_answers", 1_000_000),
        budget("max_intermediate_cells", 1 << 25),
        budget("max_scratch_bytes", 256 * MIB),
        budget("max_remote_requests", 16),
        budget("max_udf_depth", 32),
    ],
    rules: &["no-ceiling-refused", "unlisted-destinations-refused"],
};

/// The offline reasoning profile, version 1.
pub static OFFLINE_REASONING: SecureProfile = SecureProfile {
    kind: Kind::OfflineReasoning,
    id: OFFLINE_REASONING_ID,
    version: VERSION,
    network: NetworkPolicy::Denied,
    budgets: &[
        budget("max_stored_facts", 10_000_000),
        budget("max_join_steps", 1_000_000_000),
        budget("max_term_arena_bytes", 512 * MIB),
    ],
    rules: &["unsupplied-imports-refused"],
};

/// The authenticated GTS import profile, version 1.
pub static GTS_IMPORT: SecureProfile = SecureProfile {
    kind: Kind::GtsImport,
    id: GTS_IMPORT_ID,
    version: VERSION,
    network: NetworkPolicy::Denied,
    budgets: &[
        budget("encoded_input_bytes", 64 * MIB),
        budget("items", 250_000),
        budget("encoded_frame_bytes", 16 * MIB),
        budget("decoded_frame_bytes", 16 * MIB),
        budget("decoded_blob_bytes", 16 * MIB),
        budget("total_decoded_bytes", 64 * MIB),
        budget("terms", 500_000),
        budget("rows", 2_000_000),
        budget("metadata_entries", 65_536),
        budget("diagnostics", 1_024),
        budget("work", 150_000_000),
    ],
    rules: &[
        "trusted-keys-required",
        "expected-head-required",
        "all-signatures-trusted",
        "unbounded-limits-refused",
    ],
};

/// Every secure profile, in the order the hosts list them.
pub static PROFILES: [&SecureProfile; 4] = [
    &DOCUMENT_INGESTION,
    &QUERY_EXECUTION,
    &OFFLINE_REASONING,
    &GTS_IMPORT,
];

/// Why a profile selection or a budget request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProfileRefusal {
    /// No profile has this identifier.
    UnknownProfile {
        /// The identifier as supplied.
        id: String,
    },
    /// The profile exists but not at this version.
    UnsupportedVersion {
        /// The profile's identifier.
        id: &'static str,
        /// The version as supplied.
        requested: i64,
    },
    /// The request names a budget the profile does not have.
    UnknownBudget {
        /// The profile's identifier.
        id: &'static str,
        /// The budget name as supplied.
        name: String,
    },
    /// The request raises a budget above the profile's ceiling.
    BudgetAboveCeiling {
        /// The profile's identifier.
        id: &'static str,
        /// The budget's name.
        name: &'static str,
        /// The value as supplied.
        requested: u64,
        /// The ceiling the profile publishes.
        ceiling: u64,
    },
    /// The request text is not valid JSON.
    RequestNotJson {
        /// The reader's own refusal, with its kind and byte offset.
        source: json::Error,
    },
    /// The request is valid JSON but not an object of budget names.
    RequestNotObject,
    /// The request text is longer than [`MAX_REQUEST_BYTES`].
    RequestTooLarge {
        /// The request's length in bytes.
        bytes: u64,
        /// The most bytes a request may carry.
        max: u64,
    },
    /// A budget's value is not an unsigned integer.
    BudgetNotUnsigned {
        /// The budget name as supplied.
        name: String,
    },
    /// The request names one budget more than once.
    BudgetRepeated {
        /// The budget name as supplied.
        name: String,
    },
}

impl ProfileRefusal {
    /// The refusal's stable code, spelled identically on every host.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnknownProfile { .. } => "unknown-profile",
            Self::UnsupportedVersion { .. } => "unsupported-version",
            Self::UnknownBudget { .. } => "unknown-budget",
            Self::BudgetAboveCeiling { .. } => "budget-above-ceiling",
            Self::RequestNotJson { .. }
            | Self::RequestNotObject
            | Self::RequestTooLarge { .. }
            | Self::BudgetNotUnsigned { .. }
            | Self::BudgetRepeated { .. } => "malformed-request",
        }
    }
}

impl fmt::Display for ProfileRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.code())?;
        match self {
            Self::UnknownProfile { id } => {
                write!(f, "no secure profile is named {id:?}; the profiles are ")?;
                for (index, profile) in PROFILES.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{:?}", profile.id)?;
                }
                Ok(())
            }
            Self::UnsupportedVersion { id, requested } => {
                write!(
                    f,
                    "{id} is published at version {VERSION}, not version {requested}"
                )
            }
            Self::UnknownBudget { id, name } => {
                write!(f, "{id} has no budget named {name:?}")
            }
            Self::BudgetAboveCeiling {
                id,
                name,
                requested,
                ceiling,
            } => write!(
                f,
                "{id} budget {name} was requested at {requested}, above its ceiling {ceiling}"
            ),
            Self::RequestNotJson { source } => write!(f, "not valid JSON: {source}"),
            Self::RequestNotObject => {
                f.write_str("the request must be a JSON object of budget names")
            }
            Self::RequestTooLarge { bytes, max } => {
                write!(
                    f,
                    "the request is {bytes} bytes, above the {max}-byte limit"
                )
            }
            Self::BudgetNotUnsigned { name } => {
                write!(f, "budget {name:?} must be an unsigned integer")
            }
            Self::BudgetRepeated { name } => {
                write!(f, "budget {name:?} is named more than once")
            }
        }
    }
}

impl std::error::Error for ProfileRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::RequestNotJson { source } => Some(source),
            Self::UnknownProfile { .. }
            | Self::UnsupportedVersion { .. }
            | Self::UnknownBudget { .. }
            | Self::BudgetAboveCeiling { .. }
            | Self::RequestNotObject
            | Self::RequestTooLarge { .. }
            | Self::BudgetNotUnsigned { .. }
            | Self::BudgetRepeated { .. } => None,
        }
    }
}

impl thin_rust_error::StructuredError for ProfileRefusal {
    thin_rust_error::error_visit! {
        UnknownProfile { id } => "profile-unknown" { "id" => Text(id) },
        UnsupportedVersion { id, requested } => "profile-unsupported-version" {
            "id" => Code(id), "requested" => Signed(i128::from(*requested)),
        },
        UnknownBudget { id, name } => "profile-unknown-budget" {
            "id" => Code(id), "name" => Text(name),
        },
        BudgetAboveCeiling { id, name, requested, ceiling } => "profile-budget-above-ceiling" {
            "id" => Code(id), "name" => Code(name),
            "requested" => Unsigned(u128::from(*requested)),
            "ceiling" => Unsigned(u128::from(*ceiling)),
        },
        RequestNotJson { source } => "profile-request-not-json" { "cause" => Record(source) },
        RequestNotObject => "profile-request-not-object" {},
        RequestTooLarge { bytes, max } => "profile-request-too-large" {
            "bytes" => Unsigned(u128::from(*bytes)),
            "max" => Unsigned(u128::from(*max)),
        },
        BudgetNotUnsigned { name } => "profile-budget-not-unsigned" { "name" => Text(name) },
        BudgetRepeated { name } => "profile-budget-repeated" { "name" => Text(name) },
    }
}

impl SecureProfile {
    /// The profile's stable identifier.
    #[must_use]
    pub const fn id(&self) -> &'static str {
        self.id
    }

    /// The profile's version.
    #[must_use]
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// The profile's network policy.
    #[must_use]
    pub const fn network(&self) -> NetworkPolicy {
        self.network
    }

    /// The profile's budgets, in their stable order.
    #[must_use]
    pub const fn budgets(&self) -> &'static [Budget] {
        self.budgets
    }

    /// The refusal rules the profile's entry points enforce, in their stable order.
    #[must_use]
    pub const fn rules(&self) -> &'static [&'static str] {
        self.rules
    }

    /// The profile named `id` at `version`.
    ///
    /// # Errors
    /// [`ProfileRefusal::UnknownProfile`] for an identifier that is not exactly one
    /// profile's, and [`ProfileRefusal::UnsupportedVersion`] for any other version of a
    /// known profile.
    pub fn select(id: &str, version: i64) -> Result<&'static Self, ProfileRefusal> {
        let profile = PROFILES
            .iter()
            .copied()
            .find(|profile| profile.id == id)
            .ok_or_else(|| ProfileRefusal::UnknownProfile { id: id.to_owned() })?;
        if i64::from(profile.version) == version {
            Ok(profile)
        } else {
            Err(ProfileRefusal::UnsupportedVersion {
                id: profile.id,
                requested: version,
            })
        }
    }

    /// The profile's budgets after applying `request`: each named budget lowered to the
    /// requested value, every other budget at its default.
    ///
    /// # Errors
    /// [`ProfileRefusal::UnknownBudget`] for a name the profile lacks and
    /// [`ProfileRefusal::BudgetAboveCeiling`] for a value above its ceiling. A value equal
    /// to the ceiling, and zero, are admitted.
    pub fn admit(
        &'static self,
        request: &[(&str, u64)],
    ) -> Result<AdmittedProfile, ProfileRefusal> {
        let mut values: Vec<u64> = self.budgets.iter().map(|budget| budget.ceiling).collect();
        for (position, &(name, requested)) in request.iter().enumerate() {
            if request[..position]
                .iter()
                .any(|&(earlier, _)| earlier == name)
            {
                return Err(ProfileRefusal::BudgetRepeated {
                    name: name.to_owned(),
                });
            }
            let Some(index) = self.budgets.iter().position(|budget| budget.name == name) else {
                return Err(ProfileRefusal::UnknownBudget {
                    id: self.id,
                    name: name.to_owned(),
                });
            };
            let budget = self.budgets[index];
            if requested > budget.ceiling {
                return Err(ProfileRefusal::BudgetAboveCeiling {
                    id: self.id,
                    name: budget.name,
                    requested,
                    ceiling: budget.ceiling,
                });
            }
            values[index] = requested;
        }
        Ok(AdmittedProfile {
            profile: self,
            values,
        })
    }
}

/// A profile's budgets after a caller's request was admitted.
///
/// The typed accessors return the engine's own budget type for the profile that was
/// selected and `None` for any other.
///
/// Admission returns limits; it does not bound an operation. The host passes each limit to
/// the operation it runs, as the module documentation states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedProfile {
    profile: &'static SecureProfile,
    values: Vec<u64>,
}

/// A budget value as the `usize` an engine limit takes. Every ceiling fits `u32`
/// (checked by the contract tests), so no admitted value saturates.
fn size(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

impl AdmittedProfile {
    /// The profile these budgets belong to.
    #[must_use]
    pub const fn profile(&self) -> &'static SecureProfile {
        self.profile
    }

    /// The admitted value of the budget `name`, or `None` for a name the profile lacks.
    #[must_use]
    pub fn budget(&self, name: &str) -> Option<u64> {
        self.profile
            .budgets
            .iter()
            .position(|budget| budget.name == name)
            .map(|index| self.values[index])
    }

    fn value(&self, name: &str) -> u64 {
        // Each accessor names a budget of its own profile's table; the contract tests
        // read every accessor, so a misspelling cannot ship.
        self.budget(name).unwrap_or(0)
    }

    /// The JSON-LD source document limits: the input ceiling and finite depth, value and
    /// string bounds. A JSON-LD document read refuses a repeated member name under every
    /// bound.
    #[must_use]
    pub fn jsonld_document_limits(&self) -> Option<JsonLdDocumentLimits> {
        (self.profile.kind == Kind::DocumentIngestion).then(|| JsonLdDocumentLimits {
            max_bytes: self.value("input_bytes"),
            max_depth: size(self.value("json_max_depth")),
            max_values: size(self.value("json_max_values")),
            max_string_bytes: size(self.value("json_max_string_bytes")),
        })
    }

    /// The YAML-LD admission controls: aliases refused and every limit finite.
    #[must_use]
    pub fn yaml_ld_options(&self) -> Option<YamlLdOptions> {
        (self.profile.kind == Kind::DocumentIngestion).then(|| {
            let occurrences = self.value("yaml_max_occurrences");
            let depth = size(self.value("yaml_max_depth"));
            let allocation = size(self.value("yaml_max_allocation_bytes"));
            YamlLdOptions {
                syntax: SyntaxStreamLimits {
                    syntax: SyntaxLimits {
                        max_input_bytes: size(self.value("input_bytes")),
                        max_allocation_bytes: allocation,
                        max_occurrences: occurrences,
                        max_depth: depth,
                        aliases: false,
                    },
                    max_documents: size(self.value("yaml_max_documents")),
                },
                projection: SyntaxProjectionLimits {
                    max_allocation_bytes: allocation,
                    max_nodes: occurrences,
                    max_depth: depth,
                    ..SyntaxProjectionLimits::DEFAULT
                },
                ..YamlLdOptions::DEFAULT
            }
        })
    }

    /// The JSON-LD structural expansion allocation allowance.
    #[must_use]
    pub fn jsonld_expansion_limits(&self) -> Option<JsonLdExpansionLimits> {
        (self.profile.kind == Kind::DocumentIngestion).then(|| JsonLdExpansionLimits {
            max_allocation_bytes: self.value("jsonld_max_allocation_bytes"),
        })
    }

    /// The most input bytes a host hands a codec under the document profile.
    #[must_use]
    pub fn input_bytes(&self) -> Option<u64> {
        (self.profile.kind == Kind::DocumentIngestion).then(|| self.value("input_bytes"))
    }

    /// The query profile's governor ceilings, to pass to
    /// [`crate::governors::from_parts`]. Every dimension names a ceiling, so the call is
    /// metered and bounded. The query is bounded only when the host passes these to the
    /// governors of the query it runs.
    #[must_use]
    pub fn governor_parts(&self) -> Option<GovernorParts> {
        (self.profile.kind == Kind::QueryExecution).then(|| {
            let mut parts = GovernorParts::new();
            parts.fuel = Some(self.value("fuel"));
            parts.max_answers = Some(self.value("max_answers"));
            parts.max_intermediate_cells = Some(self.value("max_intermediate_cells"));
            parts.max_scratch_bytes = Some(self.value("max_scratch_bytes"));
            parts.max_remote_requests = Some(self.value("max_remote_requests"));
            parts.max_udf_depth = Some(self.value("max_udf_depth"));
            parts
        })
    }

    /// The query profile's ceilings for an `UPDATE`, which has no answer sequence: the
    /// same as [`Self::governor_parts`] without the answer cap, for
    /// [`crate::governors::from_update_parts`].
    #[must_use]
    pub fn update_governor_parts(&self) -> Option<GovernorParts> {
        self.governor_parts().map(|mut parts| {
            parts.max_answers = None;
            parts
        })
    }

    /// The query profile's network profile: an empty catalog that denies every
    /// destination. The caller lists the destinations it authorizes and configures the
    /// transport of the query it runs from the result.
    #[must_use]
    pub fn network_profile(&self) -> Option<SecureHostNetworkProfileV1> {
        (self.profile.kind == Kind::QueryExecution)
            .then(|| SecureHostNetworkProfileV1::new(ServiceCatalog::default()))
    }

    /// The reasoning profile's evaluation limits as spelled by `host`. The materialization
    /// is bounded only when the host passes these to the one it starts.
    #[must_use]
    pub fn materialize_limits(&self, host: RegimeHost) -> Option<MaterializeLimits> {
        (self.profile.kind == Kind::OfflineReasoning).then(|| MaterializeLimits {
            max_stored_facts: Some(self.value("max_stored_facts")),
            max_join_steps: Some(self.value("max_join_steps")),
            max_term_arena_bytes: Some(self.value("max_term_arena_bytes")),
            host,
        })
    }

    /// The GTS profile's whole-read limits; every dimension is finite. The host builds
    /// the authenticated import policy from them beside its trusted keys and expected
    /// head; admission checks neither.
    #[must_use]
    pub fn gts_read_limits(&self) -> Option<GtsReadLimits> {
        (self.profile.kind == Kind::GtsImport).then(|| GtsReadLimits {
            encoded_input_bytes: size(self.value("encoded_input_bytes")),
            items: size(self.value("items")),
            encoded_frame_bytes: size(self.value("encoded_frame_bytes")),
            decoded_frame_bytes: size(self.value("decoded_frame_bytes")),
            decoded_blob_bytes: size(self.value("decoded_blob_bytes")),
            total_decoded_bytes: size(self.value("total_decoded_bytes")),
            terms: size(self.value("terms")),
            rows: size(self.value("rows")),
            metadata_entries: size(self.value("metadata_entries")),
            diagnostics: size(self.value("diagnostics")),
            work: size(self.value("work")),
        })
    }

    fn to_value(&self) -> Value {
        let mut budgets = Object::new();
        for (budget, value) in self.profile.budgets.iter().zip(&self.values) {
            budgets.push(budget.name, *value);
        }
        let mut network = Object::new();
        network.push("policy", self.profile.network.name());
        if self.profile.network == NetworkPolicy::CatalogDenyByDefault {
            network.push("profile", SECURE_HOST_NETWORK_PROFILE_V1);
        }
        Object::new()
            .with("id", self.profile.id)
            .with("version", self.profile.version)
            .with("network", network)
            .with("budgets", budgets)
            .with("rules", Value::array(self.profile.rules.iter().copied()))
            .into()
    }

    /// The profile and its admitted budgets as compact, deterministic JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        json::write_compact(&self.to_value())
    }
}

/// Every profile at its defaults as one compact, deterministic JSON array, in the order of
/// [`PROFILES`]. Each element has `id`, `version`, `network`, `budgets` and `rules`.
#[must_use]
pub fn describe_all_json() -> String {
    let profiles = PROFILES.iter().map(|profile| {
        // An empty request names no budget, so it cannot be refused.
        profile
            .admit(&[])
            .map_or(Value::Null, |admitted| admitted.to_value())
    });
    json::write_compact(&Value::array(profiles))
}

/// Select the profile `id` at `version`, apply `request` and return the admitted profile
/// as the JSON object [`describe_all_json`] gives each element.
///
/// `request` is a JSON object of budget names to unsigned integers, or empty for the
/// defaults. This is the one entry point every non-Rust host calls.
///
/// # Errors
/// Any [`ProfileRefusal`]. A request that is not a JSON object of unsigned integers is
/// [`ProfileRefusal::RequestNotJson`], [`ProfileRefusal::RequestNotObject`],
/// [`ProfileRefusal::BudgetNotUnsigned`] or [`ProfileRefusal::BudgetRepeated`]. A request
/// longer than [`MAX_REQUEST_BYTES`] is [`ProfileRefusal::RequestTooLarge`], refused before
/// any of it is parsed.
pub fn admit_json(id: &str, version: i64, request: &str) -> Result<String, ProfileRefusal> {
    let profile = SecureProfile::select(id, version)?;
    let request = parse_request(request)?;
    let pairs: Vec<(&str, u64)> = request
        .iter()
        .map(|(name, value)| (name.as_str(), *value))
        .collect();
    Ok(profile.admit(&pairs)?.to_json())
}

/// The most bytes an admission request may carry. A request names budgets, so this bounds
/// the parse that every non-Rust host performs before any budget is checked.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;

fn parse_request(text: &str) -> Result<Vec<(String, u64)>, ProfileRefusal> {
    if text.len() > MAX_REQUEST_BYTES {
        return Err(ProfileRefusal::RequestTooLarge {
            bytes: u64::try_from(text.len()).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_REQUEST_BYTES).unwrap_or(u64::MAX),
        });
    }
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let limits = json::Limits {
        unique_members: true,
        ..json::Limits::with_depth(2)
    };
    let value = json::read_with(text, limits)
        .map_err(|source| ProfileRefusal::RequestNotJson { source })?;
    let Some(object) = value.as_object() else {
        return Err(ProfileRefusal::RequestNotObject);
    };
    object
        .iter()
        .map(|(name, value)| {
            value
                .as_u64()
                .map(|value| (name.clone(), value))
                .ok_or_else(|| ProfileRefusal::BudgetNotUnsigned { name: name.clone() })
        })
        .collect()
}

/// Decode the `secure_profile` member of a document request or input-options object: an
/// object with the profile's `id`, its `version` and an optional `budgets` object of
/// lowered values, the same names [`admit_json`] reads and the admitted description
/// carries. The profile must be the document ingestion profile.
pub(crate) fn decode_document_profile(
    value: &Value,
    allocation: &dyn RecordAllocation,
    memory: &RefCell<Memory<'_, Ceiling>>,
) -> Result<AdmittedProfile, DecodeError> {
    let mut fields = Record::new_native(value, "secure profile object", Some(allocation))?;
    let id: String = fields.required_native("id")?;
    let version: i64 = fields.required_native("version")?;
    // The budget names stay borrowed from `value`; the one storage this builds is the
    // pairs vector, admitted through the options account before each pair is retained.
    let mut pairs: Vec<(&str, u64)> = Vec::new();
    if let Some(budgets) = fields.raw("budgets")? {
        let Some(budgets) = budgets.as_object() else {
            return Err(DecodeError::custom_native(
                "secure profile budgets must be an object of budget names",
                Some(allocation),
            )
            .within_native("budgets", Some(allocation)));
        };
        for (name, value) in budgets.iter() {
            let Some(value) = value.as_u64() else {
                return Err(DecodeError::native_with_allocation(
                    ProfileRefusal::BudgetNotUnsigned { name: name.clone() },
                    Some(allocation),
                )
                .within_native("budgets", Some(allocation)));
            };
            memory
                .borrow_mut()
                .push(&mut pairs, (name.as_str(), value))
                .map_err(DecodeError::from_storage)?;
        }
    }
    fields.deny_unknown()?;
    let profile = SecureProfile::select(&id, version)
        .map_err(|refusal| DecodeError::native_with_allocation(refusal, Some(allocation)))?;
    if profile.kind != Kind::DocumentIngestion {
        return Err(DecodeError::custom_native(
            format_args!("{} does not govern document input", profile.id),
            Some(allocation),
        ));
    }
    profile
        .admit(&pairs)
        .map_err(|refusal| DecodeError::native_with_allocation(refusal, Some(allocation)))
}
