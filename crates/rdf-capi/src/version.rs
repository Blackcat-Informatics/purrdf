// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! ABI version reporting and dataset capability introspection.

use purrdf_core::RdfStoreCapabilities;

use crate::handles::PurrdfDataset;
use crate::status::{PurrdfAbiVersion, PurrdfCapabilities, PurrdfStatus};

/// ABI major version. `0` signals the surface is still **beta** — the freeze
/// discipline (append-only status enum, drift-gated header) is in place, but the
/// version stays pre-1.0 until a real C consumer + the rdflib shim exercise it.
///
/// # Compatibility during workspace v4
///
/// The C ABI row in `docs/MIGRATION-4.0.md`, "Compatibility after 4.0", governs
/// workspace v4: the ABI 0.20.0 surface shipped with v4.0 remains compatible
/// throughout v4 despite its separate beta version. Existing exported signatures,
/// return contracts, status discriminants, struct layouts and array dimensions
/// are frozen. Add symbols or retained handles for new capabilities, and retain
/// the existing entry points and layouts. An ABI version bump never authorizes
/// a breaking change within workspace v4.
///
/// Earlier workspace releases permitted incompatible changes on an ABI minor
/// bump while this major component was zero. That historical policy does not
/// apply during workspace v4. `tests/abi_signatures.rs` pins the exported
/// prototype list to this triple; additive exports still update the minor
/// version so callers can identify the surface available in a loaded library.
pub const PURRDF_ABI_MAJOR: u32 = 0;
/// ABI minor version. During workspace v4, additive exported symbols bump it;
/// existing parameter lists, return contracts and layouts remain compatible.
/// Adding an out-parameter to an existing symbol is an incompatible change and
/// is forbidden during v4. A caller reads this number through
/// `purrdf_abi_version` to determine whether a loaded library provides the
/// additional symbols its header declares.
///
/// # Historical changes before the workspace v4 compatibility baseline
///
/// The examples below describe earlier ABI revisions and do not authorize
/// incompatible changes during workspace v4.
///
/// `0.6.0` → `0.7.0` carries four incompatible signature changes, deliberately
/// bundled into one unreleased bump rather than split across four:
///
/// 1. `purrdf_shacl_validate_to_sarif` and 2. `purrdf_shacl_entail_to_ntriples` each
///    gained a `shapes_base_iri` parameter **in the middle** of their existing
///    parameter list, between `shapes_ttl` and `data_nt`. For a host compiled against
///    `0.6.0` that is a silent, unguardable break: it passes `data_nt` into the
///    `shapes_base_iri` slot and its `PurrdfBuffer **` out-pointer into `data_nt`,
///    which the boundary then reads as a NUL-terminated C string. The parameter is
///    deliberately positional rather than appended — it belongs immediately beside the
///    document it qualifies, and one declared break beats a permanently confusing
///    argument order — so the version, not the signature, absorbs the incompatibility.
/// 3. `purrdf_serialize_jsonld_configured` gained `base_iri` after `media_type`, the
///    slot it occupies on `purrdf_serialize`.
/// 4. `purrdf_serialize` gained `out_directional_literals_dropped` and
///    `out_named_graph_rows_dropped` **before** `out_error`, so a `0.6.0` host passes
///    its `PurrdfError **` into a `size_t *` slot.
///
/// Those four were bundled into one bump rather than split across four, so a consumer
/// recompiled once for all of them; splitting would have broken the same consumer four
/// times for one reason.
///
/// # `0.7.0` → `0.8.0`: eighteen added symbols, eight changed ones and appended statuses
///
/// The prepared-shapes-product surface exports eight new entry points —
/// `purrdf_shapes_product_encode`, `_open`, `_admit`, `_admit_expecting`, `_rebuild`,
/// `_rebuild_expecting`, `_certify` and `_error_dimension` — and APPENDS
/// `PurrdfStatus::ShapesProductError = 11`. The SHACL change path exports a ninth,
/// `purrdf_shacl_validate_changes_to_sarif`, with its own `PurrdfShaclChangeScopeKind`
/// discriminant. The shapes-graph tools export three more —
/// `purrdf_shacl_apply_rules`, `purrdf_shacl_eval_node_expr` and
/// `purrdf_shacl_lint_shapes`.
///
/// The ninth to twelfth ride this SAME unreleased bump rather than a later one, exactly as the
/// `0.6.0` → `0.7.0` breaks were bundled: `0.8.0` has shipped in nothing, so there is
/// no library answering it that exports a different surface, and splitting would make a
/// consumer recompile twice for one reason. A symbol added AFTER `0.8.0` ships is a
/// different question, and the paragraph below is the answer to it.
///
/// Every one of those twelve is additive: no discriminant was renumbered, and a host
/// built against `0.7.0` calls each symbol it called before with the same arguments —
/// except `purrdf_shacl_validate_to_sarif` and the three conclusion-directed
/// `purrdf_entail_*` services, whose incompatible changes are described below.
///
/// It bumps anyway, and the reason is the sentence at the top of this comment rather
/// than a judgement about additivity. `0.7.0` SHIPPED — it is the ABI of the released
/// `2.0.0`, `2.0.1` and `2.0.2` libraries, which export eighteen fewer symbols than this
/// one does. Leaving the triple still would mean two different shippable libraries
/// answering `purrdf_abi_version` identically while exporting different surfaces, so a
/// host that compiled against this header and loaded the older library would be told
/// they agree and would then fail at symbol resolution. The minor exists precisely to
/// make that question answerable, and a number that cannot distinguish two shipped
/// libraries is not answering it. Additive changes are cheap for the CONSUMER, not free
/// for the VERSION.
///
/// The same unshipped bump also changes the signatures of eight symbols `0.7.0` shipped
/// (`purrdf_shacl_validate_to_sarif`, `purrdf_shacl_entail_to_ntriples`, the four
/// `purrdf_entail_*` services and `purrdf_query_entailment_governed`); every one is an
/// INCOMPATIBLE change, described in the paragraphs below. The first four:
/// `purrdf_shacl_validate_to_sarif` gained `conformance_disallows` /
/// `conformance_disallows_count` — the SHACL 1.2 conformance-disallow set — between
/// `data_nt` and `out_buffer`; and `purrdf_entail_certain_answers`,
/// `purrdf_entail_graph_entails` and `purrdf_entail_verify_entailment` each gained
/// `premise_iris` / `premise_iri_count` — the IRIs the premise document was read from, so
/// an `owl:imports` of the premise's own IRI resolves in place — between `import_count`
/// and `out_answer`. A host built against `0.7.0` must recompile; the bump they ride is
/// the one that already says so, rather than a second export for the same job.
///
/// The same unshipped bump carries the shapes graph's `owl:imports` table, too. Seven
/// shapes-graph entry points — `purrdf_shacl_validate_to_sarif`,
/// `purrdf_shacl_validate_changes_to_sarif`, `purrdf_shacl_entail_to_ntriples`,
/// `purrdf_shacl_apply_rules`, `purrdf_shacl_eval_node_expr`, `purrdf_shacl_lint_shapes`
/// and `purrdf_shapes_product_encode` — each gained `import_iris` / `import_documents` /
/// `import_count` before their out-parameters (incompatible: a `0.7.0` host passes its
/// out-pointer into `import_iris`); `PurrdfStatus::ShapesImportError = 12` is APPENDED;
/// and three accessors are added, `purrdf_shapes_import_error_kind`,
/// `purrdf_shapes_import_error_iri_count` and `purrdf_shapes_import_error_iri`. Every host
/// now refuses a shapes graph whose `owl:imports` closure is not in hand with the same
/// typed refusal, where the C surface used to validate the importing document alone.
///
/// `purrdf_shacl_eval_node_expr`, one of the symbols this bump adds, names its node
/// expression by one of three selectors — `expr`, `expr_at` with `expr_via` /
/// `expr_via_count`, or `expr_turtle` — each nullable, exactly one given.
///
/// The same unshipped bump carries the caller's evaluation limits. `purrdf_shacl_apply_rules`
/// gained `max_stored_facts` / `max_join_steps` between `max_generated_terms` and
/// `import_iris`, and `purrdf_entail_materialize_to_nquads` gained the same two between
/// `program` and `out_nquads` — each a nullable `const uint64_t *`, NULL for the target's
/// default. Both are incompatible (a `0.7.0` host passes its import table or its
/// out-pointer into the new slots), and both ride this bump for the reason the others do.
/// `purrdf_shacl_entail_to_ntriples` gained all four of `purrdf_shacl_apply_rules`' limits —
/// `max_term_generating_rounds`, `max_generated_terms`, `max_stored_facts` and
/// `max_join_steps`, each a nullable `const uint64_t *` — between `import_count` and
/// `out_buffer`, so an entailment run is bounded exactly as a rules run is. Incompatible
/// for the same reason, riding the same bump. Both rules entry points also gained a nullable
/// `PurrdfBuffer **out_diagnostics` immediately before `out_error` — the shapes graph's
/// mandatory diagnostics (one `diagnostic RULE SHAPE` line per empty `sh:in` / `sh:xone`
/// list), which every run reports — incompatible for the same reason (a `0.7.0` host passes
/// its `PurrdfError **` into the new slot), riding the same bump.
///
/// The same unshipped bump adds `purrdf_shacl_check_rules` — the check-only SPARQL 1.2 RL
/// entry point every host exposes, with its own `PurrdfSrlCheckLevel` discriminant — for
/// the reason the other added symbols ride it.
///
/// The same unshipped bump carries the shapes-graph IRI. `purrdf_shacl_validate_to_sarif`,
/// `purrdf_shacl_validate_changes_to_sarif`, `purrdf_shacl_lint_shapes` and
/// `purrdf_shapes_product_encode` each gained a nullable `shapes_graph_iri` immediately
/// after `shapes_base_iri` — the IRI SHACL-SPARQL's `$shapesGraph` is pre-bound to, which
/// `purrdf validate --shapes-graph` names and no C host could until now. Incompatible (a
/// `0.7.0` host passes its data or import table into the new slot); it rides this bump
/// for the reason the others do, and sits beside the base it resolves against for the
/// reason `shapes_base_iri` sits beside the document it qualifies. The two rules entry
/// points gained the same nullable `shapes_graph_iri` in the same place —
/// `purrdf_shacl_apply_rules` after `shapes_base_iri` and before `srl`, and
/// `purrdf_shacl_entail_to_ntriples` after `shapes_base_iri` and before `data_nt` — so a
/// `sh:SPARQLRule`'s `$shapesGraph` is pre-bound as `purrdf rules --shapes-graph` binds it.
///
/// The same unshipped bump carries SHACL 1.2 Core §6.3's `subClassOfInShapesGraph`:
/// `purrdf_shacl_validate_to_sarif` gained `bool subclass_of_in_shapes_graph` between
/// `import_count` and `out_buffer` — `false` is the specification's default. Incompatible
/// (a `0.7.0` host passes its out-pointer into the new slot); it rides this bump for the
/// reason the others do.
///
/// The same unshipped bump closes an entailment premise's `owl:imports` on every entailment
/// service. `purrdf_entail_materialize_to_nquads`, `purrdf_entail_consistency` and
/// `purrdf_query_entailment_governed` gained `import_iris` / `import_documents` /
/// `import_count` and `premise_iris` / `premise_iri_count`, and refuse an unresolved import
/// or an unused table entry as the other entailment services do. The three
/// conclusion-directed services and `purrdf_query_entailment_governed` gained
/// `max_stored_facts` / `max_join_steps`, each a nullable `const uint64_t *`, after the
/// premise IRIs; `purrdf_entail_consistency` keeps its `step_cap` / `work_cap`, which bound
/// its tableau. All incompatible (a `0.7.0` host passes an out-pointer into a new slot),
/// riding this bump. Two symbols this bump adds changed before shipping:
/// `purrdf_shacl_validate_changes_to_sarif` gained `conformance_disallows` /
/// `conformance_disallows_count` after `removed_nt` and `bool subclass_of_in_shapes_graph`
/// after `import_count`, matching `purrdf_shacl_validate_to_sarif`; and
/// `purrdf_shacl_eval_node_expr` gained a nullable `PurrdfBuffer **out_diagnostics`
/// before `out_error`, as the rules entry points did.
///
/// The same unshipped bump adds `purrdf_error_presentation_json`, a borrowed
/// nullable JSON record accessor over an opaque error handle. Existing status,
/// English-message and release functions keep their established signatures.
///
/// One of them is worth a second look regardless: appending a status is sound, but
/// RENUMBERING one is invisible to `tests/abi_signatures.rs`, which compares prototypes
/// and never sees an enumerator's value move. The discriminants are therefore pinned
/// separately, by `the_status_enum_is_append_only` in `tests/abi.rs`.
///
/// # `0.8.0` → `0.9.0`: one added symbol
///
/// `0.8.0` shipped as the ABI of the `3.0.x` libraries. This bump adds
/// `purrdf_serialize_empty_named_graphs_dropped` — the count of declared empty named
/// graphs a whole-dataset `purrdf_serialize` to a given target drops — and changes no
/// existing prototype, struct layout or status number, so a host built against `0.8.0`
/// keeps calling everything it called before unchanged. It bumps for the reason the
/// `0.8.0` paragraph gives: a library exporting one more symbol than `0.8.0` must not
/// answer `purrdf_abi_version` the way `0.8.0` does.
///
/// # `0.9.0` → `0.10.0`: added symbols and appended statuses
///
/// `0.9.0` shipped as the ABI of the `3.0.1` libraries. This bump adds
/// `purrdf_xsd_canonical_lexical` — the XSD canonical lexical form of a typed value —
/// and `purrdf_xsd_value_compare` — the XSD value-space order of two typed values, with
/// incomparability reported through its `out_comparable` flag — both exact for integers
/// and decimals of any length. It changes no existing prototype, struct layout or
/// status number, so a host built against `0.9.0` keeps calling everything it called
/// before unchanged. It bumps for the reason the `0.8.0` paragraph gives: a library
/// exporting two more symbols than `0.9.0` must not answer `purrdf_abi_version` the way
/// `0.9.0` does.
///
/// The same unshipped bump adds `purrdf_dataset_set_division_policy` and
/// `purrdf_dataset_division_policy` — the precision every query and UPDATE over a dataset
/// handle forms an `xsd:integer`/`xsd:decimal` quotient at — and the
/// `PurrdfExpressionErrorCode` discriminants, and APPENDS `expression_errors`, a
/// `uint64_t[8]` indexed by those discriminants, to `PurrdfGovernorEvidence`. Appending a
/// member changes the struct's size, so a host built against `0.9.0` that embeds the
/// carrier (directly, or inside `PurrdfGovernedEntailmentEvidence`) must recompile; it
/// rides this bump rather than a later one because `0.10.0` has shipped in nothing, the
/// reason the `0.8.0` paragraph gives for bundling.
///
/// The same unshipped bump adds the dated regular-expression law selection: fourteen
/// `*_xpath_regex` entry points — `purrdf_query_xpath_regex`,
/// `purrdf_query_json_xpath_regex`, `purrdf_query_governed_xpath_regex`,
/// `purrdf_query_entailment_governed_xpath_regex`, `purrdf_update_governed_xpath_regex`,
/// `purrdf_shacl_validate_to_sarif_xpath_regex`,
/// `purrdf_shacl_validate_changes_to_sarif_xpath_regex`,
/// `purrdf_shapes_product_admit_xpath_regex`,
/// `purrdf_shapes_product_admit_expecting_xpath_regex`,
/// `purrdf_shapes_product_rebuild_xpath_regex`,
/// `purrdf_shapes_product_rebuild_expecting_xpath_regex`,
/// `purrdf_shacl_entail_to_ntriples_xpath_regex`, `purrdf_shacl_apply_rules_xpath_regex`
/// and `purrdf_shacl_eval_node_expr_xpath_regex` — each the entry point without
/// the suffix with a nullable `regex_profile` before its out-parameters (before
/// `governors` on the governed ones), NULL meaning the unchanged entry point; and it
/// APPENDS `PurrdfStatus::RegexResourceError = 13`. Every existing prototype keeps its
/// signature and its behaviour, so this is additive and rides the same bump.
///
/// The same additive surface includes `purrdf_shacl_validate_to_sarif_law`, the validation
/// entry point with a nullable `shacl_profile` after `regex_profile`: the stable id of one
/// exact, dated SHACL law (`shacl-rec-2017-07-20`, `shacl-wd-2026-09-18` or
/// `shacl-ed-2026-10-16`), decoded by `purrdf_validate::complete_profile`. Every existing
/// prototype keeps its signature and its behaviour.
///
/// The same additive surface includes the native geographic session and point-index
/// create/call/free families and the five `*_with_geo` query/update entry points.
/// These use opaque owned handles and an explicit selected geographic profile;
/// every existing prototype is unchanged. `PurrdfStatus::GeoError = 14` is appended
/// for their typed geographic refusals, without renumbering any existing status.
/// The wildcard-free status test pins that deliberate addition.
///
/// # `0.10.0` → `0.11.0`: explicit named-graph lifetime
///
/// Four prototypes gain a mandatory `int32_t graph_existence` selector:
/// `purrdf_graph_from_dataset` before `out_graph`, and `purrdf_update_governed`
/// plus `purrdf_update_governed_xpath_regex` and `purrdf_update_governed_with_geo`
/// before `governors`. Recompile callers
/// with `PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY` to retain empty named slots or
/// `PURRDF_GRAPH_EXISTENCE_IMPLICIT` for row-driven lifetime. Invalid values are
/// refused before publication. No existing status value or struct layout changes.
///
/// This unshipped minor also appends `PurrdfStatus::StorageError = 15` for Shapes
/// storage refusal. It distinguishes logical capacity or physical allocation and
/// admission refusal from a malformed shapes graph; error accessors retain the
/// diagnostic. No earlier status is renumbered, and the wildcard-free status test
/// pins the appended value.
///
/// # `0.11.0` → `0.12.0`: caller-controlled regime term arenas
///
/// Seven prototypes gain nullable `const uint64_t *max_term_arena_bytes` after
/// `max_join_steps`: the four `purrdf_entail_` materialization/conclusion services
/// and `purrdf_query_entailment_governed` with its XPath and geo variants. This
/// inserts an argument before existing controls/out-pointers and requires every
/// affected C caller to rebuild. Null retains the engine default; a supplied
/// limit is enforced and arena refusals name the actual calling parameter.
///
/// # `0.12.0` → `0.13.0`: supplied query coordinates
///
/// All twelve ordinary, JSON, governed and entailment query prototypes, including
/// XPath and geographic variants, gain nullable `now` and `entropy_seed` pointers
/// immediately before their first output. Callers must rebuild; each null pointer
/// independently requests the native default, and a pointed zero is a supplied seed.
///
/// # `0.13.0` → `0.14.0`: supplied UPDATE coordinates
///
/// The three governed UPDATE entries add independently nullable `now` and
/// `entropy_seed` inputs after governors and before the first output. Rebuild C
/// callers against the new header. Exact time and the copied unsigned seed are
/// owned for the request; NULL independently retains a fresh native default.
///
/// # `0.14.0` → `0.15.0`: supplied rule execution coordinates
///
/// Both entailment and rule-application entries, including their XPath variants,
/// gain nullable `now` and `entropy_seed` inputs immediately before their first
/// output. Callers must rebuild. Rule application covers both SHACL and SRL;
/// owned inputs retain exact time and the unsigned seed while preserving request limits.
///
/// # `0.15.0` → `0.16.0`: owned execution receipts
///
/// Every query, UPDATE and rule execution export requires an independent
/// `out_receipt` buffer slot after the seed input. Release it with
/// `purrdf_buffer_free`. Failed executions expose their receipt through
/// `purrdf_error_execution_receipt_json` on the original error handle.
///
/// # `0.16.0` → `0.17.0`: explicit canonical-search policy and evidence
///
/// Canonicalizing entailment, session, SHACL materialization and product exports
/// require `canonical_search`, optional `cancellation`, and an independent
/// `out_canonicalization_json` slot before `out_error`. The policy is `unlimited`
/// or a canonical decimal `u64`. Every run reports its own effective policy and
/// charged work. Errors retain original native causes and receipts until freed.
/// All output slots must be distinct; rebuild affected callers against this header.
///
/// # `0.17.0` → `0.18.0`: caller-selected logical UDF depth
///
/// `PurrdfQueryGovernors` gains `max_udf_depth` before `deadline_millis`.
/// MaxUdfDepth enables that inclusive finite limit; UnlimitedUdfDepth removes
/// the default depth limit of 32. The two flag bits conflict. Rebuild callers
/// against the new structure layout and regenerate any copied declarations.
///
/// # `0.18.0` → `0.19.0`: configured YAML-LD input
///
/// `purrdf_parse` gains nullable `input_options` bytes and `input_options_len`
/// after `source_name`. Pass null and zero for the existing default behavior.
/// Rebuild all consumers against the new header; options select Basic only.
///
/// # `0.19.0` → `0.20.0`: native YAML source carrier pair
///
/// Adds `purrdf_yaml_source_export` and `purrdf_yaml_source_reconstruct` with
/// existing dataset/buffer ownership. The `purrdf_parse` signature stays unchanged.
/// The native-cause accessor also exposes original YAML source refusals.
///
/// # `0.21.0`: GTS v2
///
/// Adds `purrdf_to_gts_v2` for a committed segment in arrival order.
/// `purrdf_from_gts` loads complete datasets from both generations.
///
/// # `0.22.0`: authenticated GTS import
///
/// Adds `purrdf_from_gts_authenticated_v1` and its additive V1 key and evidence
/// records. Existing GTS imports retain unauthenticated compatibility behavior.
///
/// # `0.23.0`: versioned secure profiles
///
/// Adds `purrdf_secure_profiles` and `purrdf_secure_profile_admit`, which read the
/// four versioned secure profiles and admit lowered budgets. No existing signature
/// changes, and no profile applies unless a caller selects one.
///
/// ABI 0.24.0 exposes `purrdf_gts_shard_query_v1` for public P10 evidence queries.
///
/// # `0.25.0`: no YAML source carrier pair
///
/// `purrdf_yaml_source_export` and `purrdf_yaml_source_reconstruct` are not
/// exported. Source-preserving YAML documents are outside this library.
pub const PURRDF_ABI_MINOR: u32 = 25;
/// ABI patch version. Reset to `0` by the MINOR bump documented above.
pub const PURRDF_ABI_PATCH: u32 = 0;

/// Write the libpurrdf ABI version to `*out`.
///
/// # Safety
/// `out` must be null-checked-writable for one `PurrdfAbiVersion`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_abi_version(out: *mut PurrdfAbiVersion) -> i32 {
    unsafe {
        ffi_guard!(PurrdfStatus::Panic as i32, {
            if out.is_null() {
                return PurrdfStatus::NullPointer as i32;
            }
            *out = PurrdfAbiVersion {
                major: PURRDF_ABI_MAJOR,
                minor: PURRDF_ABI_MINOR,
                patch: PURRDF_ABI_PATCH,
            };
            PurrdfStatus::Ok as i32
        })
    }
}

/// Convert kernel capabilities to the `#[repr(C)]` flag struct.
fn capabilities_to_c(caps: RdfStoreCapabilities) -> PurrdfCapabilities {
    PurrdfCapabilities {
        named_graphs: u8::from(caps.named_graphs),
        quoted_triples: u8::from(caps.quoted_triples),
        reifiers: u8::from(caps.reifiers),
        annotations: u8::from(caps.annotations),
        source_locations: u8::from(caps.source_locations),
        loss_records: u8::from(caps.loss_records),
        lookaside: u8::from(caps.lookaside),
    }
}

/// Write the dataset's capability flags to `*out`.
///
/// # Safety
/// `dataset` must be a live handle; `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_capabilities(
    dataset: *const PurrdfDataset,
    out: *mut PurrdfCapabilities,
) -> i32 {
    unsafe {
        ffi_guard!(PurrdfStatus::Panic as i32, {
            if dataset.is_null() || out.is_null() {
                return PurrdfStatus::NullPointer as i32;
            }
            *out = capabilities_to_c(PurrdfDataset::handle(dataset).capabilities());
            PurrdfStatus::Ok as i32
        })
    }
}
