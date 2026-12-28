/* SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 */
/* libpurrdf — the PURRDF purrdf semantic RDF-1.2 C-ABI. */
/* The committed ABI contract of libpurrdf: edit it together with crates/rdf-capi. */

#ifndef PURRDF_H
#define PURRDF_H

#pragma once

/* ABI contract: keep it in step with crates/rdf-capi/src; `make capi-check` verifies it. */
#define PURRDF_MAJOR 6
#define PURRDF_MINOR 0
#define PURRDF_PATCH 0


#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

/**
 * The number of [`PurrdfExpressionErrorCode`] discriminants: the length of
 * [`PurrdfGovernorEvidence::expression_errors`].
 */
#define PURRDF_EXPRESSION_ERROR_CODE_COUNT 8

/**
 * Named graphs retain their empty slot until DROP or explicit withdrawal.
 * Pass this selector explicitly to graph construction and governed UPDATE.
 */
#define PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY 0

/**
 * Explicit opt-out: a graph is withdrawn when its last physical row is removed.
 */
#define PURRDF_GRAPH_EXISTENCE_IMPLICIT 1

/**
 * ABI major version. `0` signals the surface is still **beta** — the freeze
 * discipline (append-only status enum, drift-gated header) is in place, but the
 * version stays pre-1.0 until a real C consumer + the rdflib shim exercise it.
 *
 * # Compatibility during workspace v4
 *
 * The C ABI row in `docs/MIGRATION-4.0.md`, "Compatibility after 4.0", governs
 * workspace v4: the ABI 0.20.0 surface shipped with v4.0 remains compatible
 * throughout v4 despite its separate beta version. Existing exported signatures,
 * return contracts, status discriminants, struct layouts and array dimensions
 * are frozen. Add symbols or retained handles for new capabilities, and retain
 * the existing entry points and layouts. An ABI version bump never authorizes
 * a breaking change within workspace v4.
 *
 * Earlier workspace releases permitted incompatible changes on an ABI minor
 * bump while this major component was zero. That historical policy does not
 * apply during workspace v4. `tests/abi_signatures.rs` pins the exported
 * prototype list to this triple; additive exports still update the minor
 * version so callers can identify the surface available in a loaded library.
 */
#define PURRDF_ABI_MAJOR 0

/**
 * ABI minor version. During workspace v4, additive exported symbols bump it;
 * existing parameter lists, return contracts and layouts remain compatible.
 * Adding an out-parameter to an existing symbol is an incompatible change and
 * is forbidden during v4. A caller reads this number through
 * `purrdf_abi_version` to determine whether a loaded library provides the
 * additional symbols its header declares.
 *
 * # Historical changes before the workspace v4 compatibility baseline
 *
 * The examples below describe earlier ABI revisions and do not authorize
 * incompatible changes during workspace v4.
 *
 * `0.6.0` → `0.7.0` carries four incompatible signature changes, deliberately
 * bundled into one unreleased bump rather than split across four:
 *
 * 1. `purrdf_shacl_validate_to_sarif` and 2. `purrdf_shacl_entail_to_ntriples` each
 *    gained a `shapes_base_iri` parameter **in the middle** of their existing
 *    parameter list, between `shapes_ttl` and `data_nt`. For a host compiled against
 *    `0.6.0` that is a silent, unguardable break: it passes `data_nt` into the
 *    `shapes_base_iri` slot and its `PurrdfBuffer **` out-pointer into `data_nt`,
 *    which the boundary then reads as a NUL-terminated C string. The parameter is
 *    deliberately positional rather than appended — it belongs immediately beside the
 *    document it qualifies, and one declared break beats a permanently confusing
 *    argument order — so the version, not the signature, absorbs the incompatibility.
 * 3. `purrdf_serialize_jsonld_configured` gained `base_iri` after `media_type`, the
 *    slot it occupies on `purrdf_serialize`.
 * 4. `purrdf_serialize` gained `out_directional_literals_dropped` and
 *    `out_named_graph_rows_dropped` **before** `out_error`, so a `0.6.0` host passes
 *    its `PurrdfError **` into a `size_t *` slot.
 *
 * Those four were bundled into one bump rather than split across four, so a consumer
 * recompiled once for all of them; splitting would have broken the same consumer four
 * times for one reason.
 *
 * # `0.7.0` → `0.8.0`: eighteen added symbols, eight changed ones and appended statuses
 *
 * The prepared-shapes-product surface exports eight new entry points —
 * `purrdf_shapes_product_encode`, `_open`, `_admit`, `_admit_expecting`, `_rebuild`,
 * `_rebuild_expecting`, `_certify` and `_error_dimension` — and APPENDS
 * `PurrdfStatus::ShapesProductError = 11`. The SHACL change path exports a ninth,
 * `purrdf_shacl_validate_changes_to_sarif`, with its own `PurrdfShaclChangeScopeKind`
 * discriminant. The shapes-graph tools export three more —
 * `purrdf_shacl_apply_rules`, `purrdf_shacl_eval_node_expr` and
 * `purrdf_shacl_lint_shapes`.
 *
 * The ninth to twelfth ride this SAME unreleased bump rather than a later one, exactly as the
 * `0.6.0` → `0.7.0` breaks were bundled: `0.8.0` has shipped in nothing, so there is
 * no library answering it that exports a different surface, and splitting would make a
 * consumer recompile twice for one reason. A symbol added AFTER `0.8.0` ships is a
 * different question, and the paragraph below is the answer to it.
 *
 * Every one of those twelve is additive: no discriminant was renumbered, and a host
 * built against `0.7.0` calls each symbol it called before with the same arguments —
 * except `purrdf_shacl_validate_to_sarif` and the three conclusion-directed
 * `purrdf_entail_*` services, whose incompatible changes are described below.
 *
 * It bumps anyway, and the reason is the sentence at the top of this comment rather
 * than a judgement about additivity. `0.7.0` SHIPPED — it is the ABI of the released
 * `2.0.0`, `2.0.1` and `2.0.2` libraries, which export eighteen fewer symbols than this
 * one does. Leaving the triple still would mean two different shippable libraries
 * answering `purrdf_abi_version` identically while exporting different surfaces, so a
 * host that compiled against this header and loaded the older library would be told
 * they agree and would then fail at symbol resolution. The minor exists precisely to
 * make that question answerable, and a number that cannot distinguish two shipped
 * libraries is not answering it. Additive changes are cheap for the CONSUMER, not free
 * for the VERSION.
 *
 * The same unshipped bump also changes the signatures of eight symbols `0.7.0` shipped
 * (`purrdf_shacl_validate_to_sarif`, `purrdf_shacl_entail_to_ntriples`, the four
 * `purrdf_entail_*` services and `purrdf_query_entailment_governed`); every one is an
 * INCOMPATIBLE change, described in the paragraphs below. The first four:
 * `purrdf_shacl_validate_to_sarif` gained `conformance_disallows` /
 * `conformance_disallows_count` — the SHACL 1.2 conformance-disallow set — between
 * `data_nt` and `out_buffer`; and `purrdf_entail_certain_answers`,
 * `purrdf_entail_graph_entails` and `purrdf_entail_verify_entailment` each gained
 * `premise_iris` / `premise_iri_count` — the IRIs the premise document was read from, so
 * an `owl:imports` of the premise's own IRI resolves in place — between `import_count`
 * and `out_answer`. A host built against `0.7.0` must recompile; the bump they ride is
 * the one that already says so, rather than a second export for the same job.
 *
 * The same unshipped bump carries the shapes graph's `owl:imports` table, too. Seven
 * shapes-graph entry points — `purrdf_shacl_validate_to_sarif`,
 * `purrdf_shacl_validate_changes_to_sarif`, `purrdf_shacl_entail_to_ntriples`,
 * `purrdf_shacl_apply_rules`, `purrdf_shacl_eval_node_expr`, `purrdf_shacl_lint_shapes`
 * and `purrdf_shapes_product_encode` — each gained `import_iris` / `import_documents` /
 * `import_count` before their out-parameters (incompatible: a `0.7.0` host passes its
 * out-pointer into `import_iris`); `PurrdfStatus::ShapesImportError = 12` is APPENDED;
 * and three accessors are added, `purrdf_shapes_import_error_kind`,
 * `purrdf_shapes_import_error_iri_count` and `purrdf_shapes_import_error_iri`. Every host
 * now refuses a shapes graph whose `owl:imports` closure is not in hand with the same
 * typed refusal, where the C surface used to validate the importing document alone.
 *
 * `purrdf_shacl_eval_node_expr`, one of the symbols this bump adds, names its node
 * expression by one of three selectors — `expr`, `expr_at` with `expr_via` /
 * `expr_via_count`, or `expr_turtle` — each nullable, exactly one given.
 *
 * The same unshipped bump carries the caller's evaluation limits. `purrdf_shacl_apply_rules`
 * gained `max_stored_facts` / `max_join_steps` between `max_generated_terms` and
 * `import_iris`, and `purrdf_entail_materialize_to_nquads` gained the same two between
 * `program` and `out_nquads` — each a nullable `const uint64_t *`, NULL for the target's
 * default. Both are incompatible (a `0.7.0` host passes its import table or its
 * out-pointer into the new slots), and both ride this bump for the reason the others do.
 * `purrdf_shacl_entail_to_ntriples` gained all four of `purrdf_shacl_apply_rules`' limits —
 * `max_term_generating_rounds`, `max_generated_terms`, `max_stored_facts` and
 * `max_join_steps`, each a nullable `const uint64_t *` — between `import_count` and
 * `out_buffer`, so an entailment run is bounded exactly as a rules run is. Incompatible
 * for the same reason, riding the same bump. Both rules entry points also gained a nullable
 * `PurrdfBuffer **out_diagnostics` immediately before `out_error` — the shapes graph's
 * mandatory diagnostics (one `diagnostic RULE SHAPE` line per empty `sh:in` / `sh:xone`
 * list), which every run reports — incompatible for the same reason (a `0.7.0` host passes
 * its `PurrdfError **` into the new slot), riding the same bump.
 *
 * The same unshipped bump adds `purrdf_shacl_check_rules` — the check-only SPARQL 1.2 RL
 * entry point every host exposes, with its own `PurrdfSrlCheckLevel` discriminant — for
 * the reason the other added symbols ride it.
 *
 * The same unshipped bump carries the shapes-graph IRI. `purrdf_shacl_validate_to_sarif`,
 * `purrdf_shacl_validate_changes_to_sarif`, `purrdf_shacl_lint_shapes` and
 * `purrdf_shapes_product_encode` each gained a nullable `shapes_graph_iri` immediately
 * after `shapes_base_iri` — the IRI SHACL-SPARQL's `$shapesGraph` is pre-bound to, which
 * `purrdf validate --shapes-graph` names and no C host could until now. Incompatible (a
 * `0.7.0` host passes its data or import table into the new slot); it rides this bump
 * for the reason the others do, and sits beside the base it resolves against for the
 * reason `shapes_base_iri` sits beside the document it qualifies. The two rules entry
 * points gained the same nullable `shapes_graph_iri` in the same place —
 * `purrdf_shacl_apply_rules` after `shapes_base_iri` and before `srl`, and
 * `purrdf_shacl_entail_to_ntriples` after `shapes_base_iri` and before `data_nt` — so a
 * `sh:SPARQLRule`'s `$shapesGraph` is pre-bound as `purrdf rules --shapes-graph` binds it.
 *
 * The same unshipped bump carries SHACL 1.2 Core §6.3's `subClassOfInShapesGraph`:
 * `purrdf_shacl_validate_to_sarif` gained `bool subclass_of_in_shapes_graph` between
 * `import_count` and `out_buffer` — `false` is the specification's default. Incompatible
 * (a `0.7.0` host passes its out-pointer into the new slot); it rides this bump for the
 * reason the others do.
 *
 * The same unshipped bump closes an entailment premise's `owl:imports` on every entailment
 * service. `purrdf_entail_materialize_to_nquads`, `purrdf_entail_consistency` and
 * `purrdf_query_entailment_governed` gained `import_iris` / `import_documents` /
 * `import_count` and `premise_iris` / `premise_iri_count`, and refuse an unresolved import
 * or an unused table entry as the other entailment services do. The three
 * conclusion-directed services and `purrdf_query_entailment_governed` gained
 * `max_stored_facts` / `max_join_steps`, each a nullable `const uint64_t *`, after the
 * premise IRIs; `purrdf_entail_consistency` keeps its `step_cap` / `work_cap`, which bound
 * its tableau. All incompatible (a `0.7.0` host passes an out-pointer into a new slot),
 * riding this bump. Two symbols this bump adds changed before shipping:
 * `purrdf_shacl_validate_changes_to_sarif` gained `conformance_disallows` /
 * `conformance_disallows_count` after `removed_nt` and `bool subclass_of_in_shapes_graph`
 * after `import_count`, matching `purrdf_shacl_validate_to_sarif`; and
 * `purrdf_shacl_eval_node_expr` gained a nullable `PurrdfBuffer **out_diagnostics`
 * before `out_error`, as the rules entry points did.
 *
 * The same unshipped bump adds `purrdf_error_presentation_json`, a borrowed
 * nullable JSON record accessor over an opaque error handle. Existing status,
 * English-message and release functions keep their established signatures.
 *
 * One of them is worth a second look regardless: appending a status is sound, but
 * RENUMBERING one is invisible to `tests/abi_signatures.rs`, which compares prototypes
 * and never sees an enumerator's value move. The discriminants are therefore pinned
 * separately, by `the_status_enum_is_append_only` in `tests/abi.rs`.
 *
 * # `0.8.0` → `0.9.0`: one added symbol
 *
 * `0.8.0` shipped as the ABI of the `3.0.x` libraries. This bump adds
 * `purrdf_serialize_empty_named_graphs_dropped` — the count of declared empty named
 * graphs a whole-dataset `purrdf_serialize` to a given target drops — and changes no
 * existing prototype, struct layout or status number, so a host built against `0.8.0`
 * keeps calling everything it called before unchanged. It bumps for the reason the
 * `0.8.0` paragraph gives: a library exporting one more symbol than `0.8.0` must not
 * answer `purrdf_abi_version` the way `0.8.0` does.
 *
 * # `0.9.0` → `0.10.0`: added symbols and appended statuses
 *
 * `0.9.0` shipped as the ABI of the `3.0.1` libraries. This bump adds
 * `purrdf_xsd_canonical_lexical` — the XSD canonical lexical form of a typed value —
 * and `purrdf_xsd_value_compare` — the XSD value-space order of two typed values, with
 * incomparability reported through its `out_comparable` flag — both exact for integers
 * and decimals of any length. It changes no existing prototype, struct layout or
 * status number, so a host built against `0.9.0` keeps calling everything it called
 * before unchanged. It bumps for the reason the `0.8.0` paragraph gives: a library
 * exporting two more symbols than `0.9.0` must not answer `purrdf_abi_version` the way
 * `0.9.0` does.
 *
 * The same unshipped bump adds `purrdf_dataset_set_division_policy` and
 * `purrdf_dataset_division_policy` — the precision every query and UPDATE over a dataset
 * handle forms an `xsd:integer`/`xsd:decimal` quotient at — and the
 * `PurrdfExpressionErrorCode` discriminants, and APPENDS `expression_errors`, a
 * `uint64_t[8]` indexed by those discriminants, to `PurrdfGovernorEvidence`. Appending a
 * member changes the struct's size, so a host built against `0.9.0` that embeds the
 * carrier (directly, or inside `PurrdfGovernedEntailmentEvidence`) must recompile; it
 * rides this bump rather than a later one because `0.10.0` has shipped in nothing, the
 * reason the `0.8.0` paragraph gives for bundling.
 *
 * The same unshipped bump adds the dated regular-expression law selection: fourteen
 * `*_xpath_regex` entry points — `purrdf_query_xpath_regex`,
 * `purrdf_query_json_xpath_regex`, `purrdf_query_governed_xpath_regex`,
 * `purrdf_query_entailment_governed_xpath_regex`, `purrdf_update_governed_xpath_regex`,
 * `purrdf_shacl_validate_to_sarif_xpath_regex`,
 * `purrdf_shacl_validate_changes_to_sarif_xpath_regex`,
 * `purrdf_shapes_product_admit_xpath_regex`,
 * `purrdf_shapes_product_admit_expecting_xpath_regex`,
 * `purrdf_shapes_product_rebuild_xpath_regex`,
 * `purrdf_shapes_product_rebuild_expecting_xpath_regex`,
 * `purrdf_shacl_entail_to_ntriples_xpath_regex`, `purrdf_shacl_apply_rules_xpath_regex`
 * and `purrdf_shacl_eval_node_expr_xpath_regex` — each the entry point without
 * the suffix with a nullable `regex_profile` before its out-parameters (before
 * `governors` on the governed ones), NULL meaning the unchanged entry point; and it
 * APPENDS `PurrdfStatus::RegexResourceError = 13`. Every existing prototype keeps its
 * signature and its behaviour, so this is additive and rides the same bump.
 *
 * The same additive surface includes `purrdf_shacl_validate_to_sarif_law`, the validation
 * entry point with a nullable `shacl_profile` after `regex_profile`: the stable id of one
 * exact, dated SHACL law (`shacl-rec-2017-07-20`, `shacl-wd-2026-09-18` or
 * `shacl-ed-2026-10-16`), decoded by `purrdf_validate::complete_profile`. Every existing
 * prototype keeps its signature and its behaviour.
 *
 * The same additive surface includes the native geographic session and point-index
 * create/call/free families and the five `*_with_geo` query/update entry points.
 * These use opaque owned handles and an explicit selected geographic profile;
 * every existing prototype is unchanged. `PurrdfStatus::GeoError = 14` is appended
 * for their typed geographic refusals, without renumbering any existing status.
 * The wildcard-free status test pins that deliberate addition.
 *
 * # `0.10.0` → `0.11.0`: explicit named-graph lifetime
 *
 * Four prototypes gain a mandatory `int32_t graph_existence` selector:
 * `purrdf_graph_from_dataset` before `out_graph`, and `purrdf_update_governed`
 * plus `purrdf_update_governed_xpath_regex` and `purrdf_update_governed_with_geo`
 * before `governors`. Recompile callers
 * with `PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY` to retain empty named slots or
 * `PURRDF_GRAPH_EXISTENCE_IMPLICIT` for row-driven lifetime. Invalid values are
 * refused before publication. No existing status value or struct layout changes.
 *
 * This unshipped minor also appends `PurrdfStatus::StorageError = 15` for Shapes
 * storage refusal. It distinguishes logical capacity or physical allocation and
 * admission refusal from a malformed shapes graph; error accessors retain the
 * diagnostic. No earlier status is renumbered, and the wildcard-free status test
 * pins the appended value.
 *
 * # `0.11.0` → `0.12.0`: caller-controlled regime term arenas
 *
 * Seven prototypes gain nullable `const uint64_t *max_term_arena_bytes` after
 * `max_join_steps`: the four `purrdf_entail_` materialization/conclusion services
 * and `purrdf_query_entailment_governed` with its XPath and geo variants. This
 * inserts an argument before existing controls/out-pointers and requires every
 * affected C caller to rebuild. Null retains the engine default; a supplied
 * limit is enforced and arena refusals name the actual calling parameter.
 *
 * # `0.12.0` → `0.13.0`: supplied query coordinates
 *
 * All twelve ordinary, JSON, governed and entailment query prototypes, including
 * XPath and geographic variants, gain nullable `now` and `entropy_seed` pointers
 * immediately before their first output. Callers must rebuild; each null pointer
 * independently requests the native default, and a pointed zero is a supplied seed.
 *
 * # `0.13.0` → `0.14.0`: supplied UPDATE coordinates
 *
 * The three governed UPDATE entries add independently nullable `now` and
 * `entropy_seed` inputs after governors and before the first output. Rebuild C
 * callers against the new header. Exact time and the copied unsigned seed are
 * owned for the request; NULL independently retains a fresh native default.
 *
 * # `0.14.0` → `0.15.0`: supplied rule execution coordinates
 *
 * Both entailment and rule-application entries, including their XPath variants,
 * gain nullable `now` and `entropy_seed` inputs immediately before their first
 * output. Callers must rebuild. Rule application covers both SHACL and SRL;
 * owned inputs retain exact time and the unsigned seed while preserving request limits.
 *
 * # `0.15.0` → `0.16.0`: owned execution receipts
 *
 * Every query, UPDATE and rule execution export requires an independent
 * `out_receipt` buffer slot after the seed input. Release it with
 * `purrdf_buffer_free`. Failed executions expose their receipt through
 * `purrdf_error_execution_receipt_json` on the original error handle.
 *
 * # `0.16.0` → `0.17.0`: explicit canonical-search policy and evidence
 *
 * Canonicalizing entailment, session, SHACL materialization and product exports
 * require `canonical_search`, optional `cancellation`, and an independent
 * `out_canonicalization_json` slot before `out_error`. The policy is `unlimited`
 * or a canonical decimal `u64`. Every run reports its own effective policy and
 * charged work. Errors retain original native causes and receipts until freed.
 * All output slots must be distinct; rebuild affected callers against this header.
 *
 * # `0.17.0` → `0.18.0`: caller-selected logical UDF depth
 *
 * `PurrdfQueryGovernors` gains `max_udf_depth` before `deadline_millis`.
 * MaxUdfDepth enables that inclusive finite limit; UnlimitedUdfDepth removes
 * the default depth limit of 32. The two flag bits conflict. Rebuild callers
 * against the new structure layout and regenerate any copied declarations.
 *
 * # `0.18.0` → `0.19.0`: configured YAML-LD input
 *
 * `purrdf_parse` gains nullable `input_options` bytes and `input_options_len`
 * after `source_name`. Pass null and zero for the existing default behavior.
 * Rebuild all consumers against the new header; options select Basic only.
 *
 * # `0.19.0` → `0.20.0`: native YAML source carrier pair
 *
 * Adds `purrdf_yaml_source_export` and `purrdf_yaml_source_reconstruct` with
 * existing dataset/buffer ownership. The `purrdf_parse` signature stays unchanged.
 * The native-cause accessor also exposes original YAML source refusals.
 *
 * # `0.21.0`: GTS v2
 *
 * Adds `purrdf_to_gts_v2` for a committed segment in arrival order.
 * `purrdf_from_gts` loads complete datasets from both generations.
 *
 * # `0.22.0`: authenticated GTS import
 *
 * Adds `purrdf_from_gts_authenticated_v1` and its additive V1 key and evidence
 * records. Existing GTS imports retain unauthenticated compatibility behavior.
 *
 * # `0.23.0`: versioned secure profiles
 *
 * Adds `purrdf_secure_profiles` and `purrdf_secure_profile_admit`, which read the
 * four versioned secure profiles and admit lowered budgets. No existing signature
 * changes, and no profile applies unless a caller selects one.
 *
 * ABI 0.24.0 exposes `purrdf_gts_shard_query_v1` for public P10 evidence queries.
 */
#define PURRDF_ABI_MINOR 24

/**
 * ABI patch version. Reset to `0` by the MINOR bump documented above.
 */
#define PURRDF_ABI_PATCH 0

/**
 * Status returned by every fallible entry point as `i32`. `Ok == 0`.
 *
 * Append-only: never renumber a variant. `Panic` is parked at 100 to leave room
 * for ordinary status codes to grow contiguously from 10.
 */
enum PurrdfStatus
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * Success.
     */
    PURRDF_STATUS_OK = 0,
    /**
     * A required pointer argument was null.
     */
    PURRDF_STATUS_NULL_POINTER = 1,
    /**
     * A C string argument was not valid UTF-8.
     */
    PURRDF_STATUS_INVALID_UTF8 = 2,
    /**
     * An argument was structurally invalid (e.g. an unknown enum tag).
     */
    PURRDF_STATUS_INVALID_ARGUMENT = 3,
    /**
     * The requested media type / format id is not supported.
     */
    PURRDF_STATUS_UNSUPPORTED_FORMAT = 4,
    /**
     * Parsing the input bytes failed.
     */
    PURRDF_STATUS_PARSE_ERROR = 5,
    /**
     * Serializing the dataset failed.
     */
    PURRDF_STATUS_SERIALIZE_ERROR = 6,
    /**
     * Evaluating the SPARQL query failed.
     */
    PURRDF_STATUS_QUERY_ERROR = 7,
    /**
     * Freezing a mutable graph into a dataset failed.
     */
    PURRDF_STATUS_FREEZE_ERROR = 8,
    /**
     * A cursor has no more rows (a non-error terminal signal, returned > 0).
     */
    PURRDF_STATUS_CURSOR_EXHAUSTED = 9,
    /**
     * A GTS container read/write operation failed.
     */
    PURRDF_STATUS_GTS_ERROR = 10,
    /**
     * The prepared-shapes-product admission boundary refused. The error carries a
     * named DIMENSION as well as a message — read it with
     * `purrdf_shapes_product_error_dimension`, because "these bytes are corrupt",
     * "this product is from another build" and "your configuration is not the one it
     * was prepared against" are three different actions and this one status cannot
     * distinguish them.
     */
    PURRDF_STATUS_SHAPES_PRODUCT_ERROR = 11,
    /**
     * A shapes graph's `owl:imports` closure is not in hand, or the import table the
     * caller passed cannot be used — the one refusal every shapes-graph entry point
     * raises, on every PurRDF host alike. The error carries the refusal's KIND
     * (`purrdf_shapes_import_error_kind`: `unresolved-import`, `unreached-import`,
     * `incompatible-import-versions`, `invalid-import`, `unresolved-shapes-graph-link`, `unheld-shapes-graph-link` or
     * `invalid-shapes-graph-link` — the last three for a data graph's `sh:shapesGraph`
     * links, SHACL 1.2 Core section 6.4) and the IRIs it names
     * (`purrdf_shapes_import_error_iri_count`, `purrdf_shapes_import_error_iri`).
     */
    PURRDF_STATUS_SHAPES_IMPORT_ERROR = 12,
    /**
     * A dated native XPath regular-expression law, selected through a
     * `*_xpath_regex` entry point's `regex_profile`, withheld a compile, match,
     * storage or replacement resource, or the host refused its storage. The message
     * names the resource (`xpath-pattern-bytes`, `xpath-match-steps`, ...), and a
     * SPARQL request's presentation record carries the same code. No result, answer
     * or report is returned: a refusal is never an empty or non-matching result.
     */
    PURRDF_STATUS_REGEX_RESOURCE_ERROR = 13,
    /**
     * A geographic reference, geometry, numerical or resource refusal. A
     * session call also returns the unchanged typed response record.
     */
    PURRDF_STATUS_GEO_ERROR = 14,
    /**
     * Logical capacity or physical storage refused; the diagnostic retains its cause.
     */
    PURRDF_STATUS_STORAGE_ERROR = 15,
    /**
     * Canonicalization was refused by its profile or explicit search control.
     * The error retains exact native cause and per-run execution receipt JSON.
     */
    PURRDF_STATUS_CANONICALIZATION_ERROR = 16,
    /**
     * A panic was caught at the FFI boundary (should never reach the caller in
     * normal operation).
     */
    PURRDF_STATUS_PANIC = 100,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfStatus PurrdfStatus;
#else
typedef int32_t PurrdfStatus;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * The kind tag of a [`PurrdfTermView`].
 *
 * These are the canonical discriminant values for the `int32_t kind` field of
 * [`PurrdfTermView`]. An unknown value in that field yields
 * [`PurrdfStatus::InvalidArgument`] — never UB.
 */
enum PurrdfTermKind
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * An IRI; `lexical` is the IRI string.
     */
    PURRDF_TERM_KIND_IRI = 0,
    /**
     * A blank node; `lexical` is the label, `blank_scope` the scope ordinal.
     */
    PURRDF_TERM_KIND_BLANK = 1,
    /**
     * A literal; `lexical`/`datatype`/`language`/`direction` are meaningful.
     */
    PURRDF_TERM_KIND_LITERAL = 2,
    /**
     * An RDF-1.2 quoted triple; `lexical` is empty — materialize the components
     * via `purrdf_term_to_ntriples` using this view's `term_id`.
     */
    PURRDF_TERM_KIND_TRIPLE = 3,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfTermKind PurrdfTermKind;
#else
typedef int32_t PurrdfTermKind;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * The optional base direction of a literal (RDF-1.2 `i18n` direction).
 *
 * These are the canonical discriminant values for the `int32_t direction` field
 * of [`PurrdfTermView`]. An unknown value yields [`PurrdfStatus::InvalidArgument`]
 * — never UB.
 */
enum PurrdfDirection
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * No base direction.
     */
    PURRDF_DIRECTION_NONE = 0,
    /**
     * Left-to-right.
     */
    PURRDF_DIRECTION_LTR = 1,
    /**
     * Right-to-left.
     */
    PURRDF_DIRECTION_RTL = 2,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfDirection PurrdfDirection;
#else
typedef int32_t PurrdfDirection;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * The kind tag of a [`PurrdfGraphMatch`].
 *
 * These are the canonical discriminant values for the `int32_t kind` field of
 * [`PurrdfGraphMatch`]. An unknown value yields [`PurrdfStatus::InvalidArgument`]
 * — never UB.
 */
enum PurrdfGraphMatchKind
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * Match any graph (default or named).
     */
    PURRDF_GRAPH_MATCH_KIND_ANY = 0,
    /**
     * Match only the default graph.
     */
    PURRDF_GRAPH_MATCH_KIND_DEFAULT = 1,
    /**
     * Match the named graph given by `name`.
     */
    PURRDF_GRAPH_MATCH_KIND_NAMED = 2,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfGraphMatchKind PurrdfGraphMatchKind;
#else
typedef int32_t PurrdfGraphMatchKind;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * The result-form discriminant written to every query entry point's `out_kind`.
 */
enum PurrdfResultKind
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * A SELECT solution sequence returned through `PurrdfRowCursor`.
     */
    PURRDF_RESULT_KIND_SOLUTIONS = 0,
    /**
     * A CONSTRUCT or DESCRIBE graph returned through `PurrdfDataset`.
     */
    PURRDF_RESULT_KIND_GRAPH = 1,
    /**
     * An ASK boolean returned through `uint8_t`.
     */
    PURRDF_RESULT_KIND_BOOLEAN = 2,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfResultKind PurrdfResultKind;
#else
typedef int32_t PurrdfResultKind;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * Bit values for [`PurrdfQueryGovernors::enabled`].
 *
 * The struct stores a plain `uint32_t`, not this enum, so C may combine values safely.
 */
enum PurrdfGovernorFlag
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : uint32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * Enforce `fuel`.
     */
    PURRDF_GOVERNOR_FLAG_FUEL = (1 << 0),
    /**
     * Enforce `max_answers` (query only; UPDATE rejects this flag).
     */
    PURRDF_GOVERNOR_FLAG_MAX_ANSWERS = (1 << 1),
    /**
     * Enforce `max_intermediate_cells`.
     */
    PURRDF_GOVERNOR_FLAG_MAX_INTERMEDIATE_CELLS = (1 << 2),
    /**
     * Enforce `max_scratch_bytes`.
     */
    PURRDF_GOVERNOR_FLAG_MAX_SCRATCH_BYTES = (1 << 3),
    /**
     * Enforce `max_remote_requests`, which bounds host fetches: each `SERVICE` request
     * and each fetch of a `LOAD`, the first fetch and each redirect hop, counts one. A
     * redirect the host follows itself is part of its fetch.
     */
    PURRDF_GOVERNOR_FLAG_MAX_REMOTE_REQUESTS = (1 << 4),
    /**
     * Enforce `deadline_millis` from the start of the call.
     */
    PURRDF_GOVERNOR_FLAG_DEADLINE_MILLIS = (1 << 5),
    /**
     * Poll `cancellation`.
     */
    PURRDF_GOVERNOR_FLAG_CANCELLATION = (1 << 6),
    /**
     * Enforce the inclusive logical depth in `max_udf_depth`.
     */
    PURRDF_GOVERNOR_FLAG_MAX_UDF_DEPTH = (1 << 7),
    /**
     * Remove the default logical user-function depth ceiling.
     */
    PURRDF_GOVERNOR_FLAG_UNLIMITED_UDF_DEPTH = (1 << 8),
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfGovernorFlag PurrdfGovernorFlag;
#else
typedef uint32_t PurrdfGovernorFlag;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * Stable C discriminants for governed resource dimensions.
 */
enum PurrdfResourceDimension
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * Abstract execution fuel.
     */
    PURRDF_RESOURCE_DIMENSION_FUEL = 0,
    /**
     * Final answer sequence units.
     */
    PURRDF_RESOURCE_DIMENSION_ANSWER_ROWS = 1,
    /**
     * Peak intermediate cells.
     */
    PURRDF_RESOURCE_DIMENSION_INTERMEDIATE_CELLS = 2,
    /**
     * Scratch-arena bytes.
     */
    PURRDF_RESOURCE_DIMENSION_SCRATCH_BYTES = 3,
    /**
     * Remote requests.
     */
    PURRDF_RESOURCE_DIMENSION_REMOTE_REQUESTS = 4,
    /**
     * UDF recursion depth.
     */
    PURRDF_RESOURCE_DIMENSION_UDF_DEPTH = 5,
    /**
     * Demand-paged pages.
     */
    PURRDF_RESOURCE_DIMENSION_PAGES = 6,
    /**
     * Demand-paged bytes.
     */
    PURRDF_RESOURCE_DIMENSION_BYTES = 7,
    /**
     * Evaluator workspace bytes simultaneously admitted by a native prepared `SELECT`.
     * A trip on this dimension names it here; the fixed evidence vectors keep their
     * eight-dimension layout and do not carry its consumption.
     */
    PURRDF_RESOURCE_DIMENSION_LIVE_BYTES = 8,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfResourceDimension PurrdfResourceDimension;
#else
typedef int32_t PurrdfResourceDimension;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * Stable C discriminants for the shape of a tripped governor.
 */
enum PurrdfGovernorTripKind
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * No governor tripped.
     */
    PURRDF_GOVERNOR_TRIP_KIND_NONE = 0,
    /**
     * An observed resource ceiling was exceeded.
     */
    PURRDF_GOVERNOR_TRIP_KIND_BUDGET = 1,
    /**
     * A cancellation or deadline fired.
     */
    PURRDF_GOVERNOR_TRIP_KIND_STOPPED = 2,
    /**
     * Admission rejected a plan estimate before evaluation.
     */
    PURRDF_GOVERNOR_TRIP_KIND_REFUSED = 3,
    /**
     * A future kernel trip this ABI version cannot decode.
     */
    PURRDF_GOVERNOR_TRIP_KIND_UNKNOWN = 4,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfGovernorTripKind PurrdfGovernorTripKind;
#else
typedef int32_t PurrdfGovernorTripKind;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * Stable C discriminants for stop causes.
 */
enum PurrdfStopCause
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * No stop signal fired.
     */
    PURRDF_STOP_CAUSE_NONE = 0,
    /**
     * Explicit cancellation.
     */
    PURRDF_STOP_CAUSE_CANCELLED = 1,
    /**
     * Wall deadline expired.
     */
    PURRDF_STOP_CAUSE_DEADLINE = 2,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfStopCause PurrdfStopCause;
#else
typedef int32_t PurrdfStopCause;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * Stable C discriminants for the XPath and XQuery Functions and Operators 3.1 error
 * codes (Appendix C) a SPARQL expression can raise. Each is also the index of its
 * count in [`PurrdfGovernorEvidence::expression_errors`], so the order is the
 * kernel's own code order and is append-only.
 */
enum PurrdfExpressionErrorCode
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * `err:FOAR0001`: division by zero.
     */
    PURRDF_EXPRESSION_ERROR_CODE_FOAR0001 = 0,
    /**
     * `err:FOAR0002`: numeric operation overflow/underflow — a result the caller's
     * configuration (for instance an `exact` division policy) cannot express.
     */
    PURRDF_EXPRESSION_ERROR_CODE_FOAR0002 = 1,
    /**
     * `err:FOCA0001`: input value too large for decimal.
     */
    PURRDF_EXPRESSION_ERROR_CODE_FOCA0001 = 2,
    /**
     * `err:FOCA0002`: invalid lexical value (`NaN` or an infinity cast to an exact type).
     */
    PURRDF_EXPRESSION_ERROR_CODE_FOCA0002 = 3,
    /**
     * `err:FOCA0003`: input value too large for integer.
     */
    PURRDF_EXPRESSION_ERROR_CODE_FOCA0003 = 4,
    /**
     * `err:FOCA0006`: string to be cast to decimal has too many digits of precision.
     */
    PURRDF_EXPRESSION_ERROR_CODE_FOCA0006 = 5,
    /**
     * `err:FORG0001`: invalid value for cast/constructor.
     */
    PURRDF_EXPRESSION_ERROR_CODE_FORG0001 = 6,
    /**
     * `err:XPTY0004`: type error — an operand of the wrong type.
     */
    PURRDF_EXPRESSION_ERROR_CODE_XPTY0004 = 7,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfExpressionErrorCode PurrdfExpressionErrorCode;
#else
typedef int32_t PurrdfExpressionErrorCode;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * The outcome discriminant written by [`purrdf_query_governed`].
 */
enum PurrdfQueryOutcomeKind
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * The query completed and the returned result is exhaustive.
     */
    PURRDF_QUERY_OUTCOME_KIND_COMPLETE = 0,
    /**
     * A governor stopped the query; consult the partial certificate and evidence.
     */
    PURRDF_QUERY_OUTCOME_KIND_BUDGET_EXHAUSTED = 1,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfQueryOutcomeKind PurrdfQueryOutcomeKind;
#else
typedef int32_t PurrdfQueryOutcomeKind;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * The two-phase outcome discriminant written by [`purrdf_query_entailment_governed`].
 */
enum PurrdfEntailmentQueryOutcomeKind
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * Closure and query both completed.
     */
    PURRDF_ENTAILMENT_QUERY_OUTCOME_KIND_COMPLETE = 0,
    /**
     * Closure completed, but a query governor tripped; partial certificate is available.
     */
    PURRDF_ENTAILMENT_QUERY_OUTCOME_KIND_QUERY_BUDGET_EXHAUSTED = 1,
    /**
     * A cancellation/deadline stopped closure; no query ran and no report exists.
     */
    PURRDF_ENTAILMENT_QUERY_OUTCOME_KIND_CLOSURE_STOPPED = 2,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfEntailmentQueryOutcomeKind PurrdfEntailmentQueryOutcomeKind;
#else
typedef int32_t PurrdfEntailmentQueryOutcomeKind;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * The outcome discriminant written by [`purrdf_update_governed`].
 */
enum PurrdfUpdateOutcomeKind
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * The entire request applied.
     */
    PURRDF_UPDATE_OUTCOME_KIND_APPLIED = 0,
    /**
     * A governor stopped the request and no mutation applied.
     */
    PURRDF_UPDATE_OUTCOME_KIND_BUDGET_EXHAUSTED = 1,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfUpdateOutcomeKind PurrdfUpdateOutcomeKind;
#else
typedef int32_t PurrdfUpdateOutcomeKind;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * What a governed query's partial result certifies.
 */
enum PurrdfPartialKind
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * A complete query has no partial certificate.
     */
    PURRDF_PARTIAL_KIND_NONE = 0,
    /**
     * Every returned item is certainly an answer; more may exist.
     */
    PURRDF_PARTIAL_KIND_CERTAIN = 1,
    /**
     * Every true answer is in the returned result; some returned items may be extra.
     */
    PURRDF_PARTIAL_KIND_AT_MOST = 2,
    /**
     * No sound bound survived; no result item crosses the ABI.
     */
    PURRDF_PARTIAL_KIND_UNKNOWN = 3,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfPartialKind PurrdfPartialKind;
#else
typedef int32_t PurrdfPartialKind;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * Which question a change-path report answered, written to
 * `purrdf_shacl_validate_changes_to_sarif`'s `out_scope`.
 *
 * Append-only, like every other discriminant this ABI exports: never renumber a
 * variant. It is carried as an `int32_t` out-parameter rather than as this enum
 * type so a C caller writing an out-of-range value cannot produce an invalid
 * discriminant, exactly as the governed query/update outcomes are carried.
 */
enum PurrdfShaclChangeScopeKind
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * The change's footprint was bounded: the report covers the affected focus
     * nodes, and `conforms` means THIS CHANGE introduced no violation.
     */
    PURRDF_SHACL_CHANGE_SCOPE_KIND_BOUNDED = 0,
    /**
     * No bounded footprint exists for this shapes graph: the report covers the
     * whole mutated graph, and `conforms` means THE GRAPH conforms.
     */
    PURRDF_SHACL_CHANGE_SCOPE_KIND_EVERYTHING = 1,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfShaclChangeScopeKind PurrdfShaclChangeScopeKind;
#else
typedef int32_t PurrdfShaclChangeScopeKind;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * How far `purrdf_shacl_check_rules` checks a SPARQL 1.2 RL rule set, each level
 * including the ones before it.
 *
 * Append-only, like every other discriminant this ABI exports: never renumber a
 * variant. It is carried as an `int32_t` parameter rather than as this enum type so a C
 * caller passing an out-of-range value is refused rather than producing an invalid
 * discriminant.
 */
enum PurrdfSrlCheckLevel
#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L
  : int32_t
#endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L
 {
    /**
     * The SPARQL 1.2 RL grammar, for the rule set and every document its imports read.
     */
    PURRDF_SRL_CHECK_LEVEL_SYNTAX = 0,
    /**
     * `Syntax`, and every rule — imported ones included — is well formed.
     */
    PURRDF_SRL_CHECK_LEVEL_WELL_FORMED = 1,
    /**
     * `WellFormed`, and the combined rule set can be stratified: every static check a
     * rules run applies before it evaluates.
     */
    PURRDF_SRL_CHECK_LEVEL_STRATIFIED = 2,
};
#ifndef __cplusplus
#if __STDC_VERSION__ >= 202311L
typedef enum PurrdfSrlCheckLevel PurrdfSrlCheckLevel;
#else
typedef int32_t PurrdfSrlCheckLevel;
#endif // __STDC_VERSION__ >= 202311L
#endif // __cplusplus

/**
 * An owned byte buffer. Opaque to C; read via `purrdf_buffer_data`, release
 * with `purrdf_buffer_free`. Canonical payloads retain their source's grant.
 */
typedef struct PurrdfBuffer PurrdfBuffer;

/**
 * A shareable, monotone cancellation handle. Create one per cancellation lifetime.
 */
typedef struct PurrdfCancellation PurrdfCancellation;

/**
 * A pattern-quad cursor. It holds a frozen storage-owner clone (`pin`) so the
 * term arena the views borrow into cannot dangle — the cursor stays valid even
 * after every `PurrdfDataset` handle is freed. Matching rows are pulled lazily
 * from the core's owned indexed cursor and are never collected. Single-threaded.
 */
typedef struct PurrdfCursor PurrdfCursor;

/**
 * A frozen, immutable RDF-1.2 dataset. Retains the frozen dataset storage owner, so it is
 * `Send + Sync`: it may be read concurrently from multiple threads. Release
 * with `purrdf_dataset_free`.
 *
 * The handle also carries the precision every SPARQL query and UPDATE run over it
 * forms an `xsd:integer`/`xsd:decimal` quotient at (`/` and `AVG`), set with
 * `purrdf_dataset_set_division_policy`. Every handle the library returns starts at
 * [`DivisionPolicy::xsd_default`]: exact when terminating, otherwise eighteen
 * fractional digits rounded half to even.
 */
typedef struct PurrdfDataset PurrdfDataset;

/**
 * An owned error: a status code plus a NUL-terminated message, and — for the one
 * boundary that has one — a named DIMENSION. Opaque to C.
 */
typedef struct PurrdfError PurrdfError;

/**
 * Immutable reusable point-cell index. Release with `purrdf_geo_point_index_free`.
 */
typedef struct PurrdfGeoPointIndex PurrdfGeoPointIndex;

/**
 * Immutable geographic profile/session. Release with `purrdf_geo_session_free`.
 */
typedef struct PurrdfGeoSession PurrdfGeoSession;

/**
 * A copy-on-write mutable graph: a suppression-delta over a frozen base
 * dataset. Single-threaded mutable — NOT `Sync`; do not touch one from two
 * threads. Release with `purrdf_graph_free`.
 */
typedef struct PurrdfGraph PurrdfGraph;

/**
 * An immutable compiled JSON-LD context. Release with
 * `purrdf_jsonld_context_free`; the handle is safe for concurrent reads.
 */
typedef struct PurrdfJsonLdContext PurrdfJsonLdContext;

/**
 * A reasoning session over one ontology. Release with [`purrdf_reasoner_free`].
 *
 * Every `purrdf_entail_*` function above takes the document as a C string and rebuilds
 * everything it needs, so asking three questions parses and reverse-maps the ontology
 * three times. This handle holds the parsed document instead: [`purrdf_reasoner_open`]
 * parses once, the first question needing a knowledge base reverse-maps once, and later
 * questions reuse both.
 *
 * # Thread safety — UNLIKE [`PurrdfDataset`](crate::handles::PurrdfDataset)
 *
 * This handle is `Send` but **NOT `Sync`**: answering a question MUTATES the shared
 * knowledge base, so two threads may not use one handle concurrently. A frozen dataset
 * may be read from many threads; a session may not. Move it between threads, or open
 * one per thread — the README's thread-safety table says the same.
 */
typedef struct PurrdfReasoner PurrdfReasoner;

/**
 * A SPARQL SELECT result cursor. Owns its variable names and solution rows
 * (dataset-independent `TermValue`s).
 *
 * **Lifetime invariant (load-bearing):** `rows` is IMMUTABLE for the cursor's
 * whole life — `purrdf_rowcursor_next` only advances `current`, never mutates,
 * reorders, or reallocates the `Vec`. A `PurrdfStr` returned by
 * `purrdf_rowcursor_term` borrows directly into `rows[current]`'s owned
 * `TermValue`; those pointers stay valid for the cursor's life (documented
 * conservatively as "until the next `_next`/`_free`"). The C side never frees a
 * `PurrdfStr.ptr`. Single-threaded.
 */
typedef struct PurrdfRowCursor PurrdfRowCursor;

/**
 * A borrowed UTF-8 slice. `ptr` is **not** NUL-terminated — use `len`. The
 * memory is owned by libpurrdf; the C side must **never** `free()` it. As an
 * output, a view's pointers are valid only until the next `*_cursor_next` /
 * `*_rowcursor_next` on the same cursor, or until the owning handle is freed.
 * As an input, the caller owns the bytes and they need only outlive the call.
 * `ptr` may be null when `len == 0`.
 */
typedef struct {
    /**
     * Pointer to the first byte (borrowed; never freed by the other side).
     */
    const uint8_t *ptr;
    /**
     * Length in bytes.
     */
    size_t len;
} PurrdfStr;

/**
 * A structured, borrowed term view. Which fields are meaningful depends on
 * `kind` (see [`PurrdfTermKind`]). All `PurrdfStr` fields follow the borrowing
 * contract on [`PurrdfStr`]. `term_id` is the dataset-local opaque id of the
 * term (`0` when the view was not produced from an interned dataset term, e.g.
 * a SPARQL solution value); it is meaningful ONLY against the dataset that
 * produced the view and must never be compared across datasets.
 *
 * `kind` is an `int32_t` carrying a [`PurrdfTermKind`] discriminant (0–3).
 * `direction` is an `int32_t` carrying a [`PurrdfDirection`] discriminant (0–2).
 * An unknown value in either field yields [`PurrdfStatus::InvalidArgument`] —
 * never undefined behaviour.
 */
typedef struct {
    /**
     * The term kind tag (`int32_t`; see [`PurrdfTermKind`] for valid values).
     * An unknown discriminant yields `PurrdfStatus::InvalidArgument`, not UB.
     */
    int32_t kind;
    /**
     * IRI string / blank label / literal lexical form (empty for `Triple`).
     */
    PurrdfStr lexical;
    /**
     * Datatype IRI (`Literal` only; empty otherwise).
     */
    PurrdfStr datatype;
    /**
     * Language tag (`Literal` only; empty when absent).
     */
    PurrdfStr language;
    /**
     * Base direction (`int32_t`; see [`PurrdfDirection`] for valid values;
     * `Literal` only). An unknown discriminant yields `PurrdfStatus::InvalidArgument`,
     * not UB.
     */
    int32_t direction;
    /**
     * Blank-node scope ordinal (`Blank` only).
     */
    uint32_t blank_scope;
    /**
     * Dataset-local opaque term id (`0` = none). See the struct docs.
     */
    uint32_t term_id;
} PurrdfTermView;

/**
 * A graph-slot match passed by value into `purrdf_quads_for_pattern`. For
 * `Named`, `name` is an **input** term view the caller fills.
 *
 * `kind` is an `int32_t` carrying a [`PurrdfGraphMatchKind`] discriminant (0–2).
 * An unknown value yields [`PurrdfStatus::InvalidArgument`] — never UB.
 */
typedef struct {
    /**
     * Which graphs to match (`int32_t`; see [`PurrdfGraphMatchKind`] for valid
     * values). An unknown discriminant yields `PurrdfStatus::InvalidArgument`, not UB.
     */
    int32_t kind;
    /**
     * The named-graph term (meaningful only when `kind == Named`).
     */
    PurrdfTermView name;
} PurrdfGraphMatch;

/**
 * Caller-supplied governors for one C-ABI query or UPDATE call.
 *
 * Set the corresponding [`PurrdfGovernorFlag`] bit in `enabled` for every field that is
 * meaningful. Zero is a valid inclusive ceiling. Unset numeric fields are ignored, and
 * every governed call still meters them at the native `METERED` ceiling so its evidence
 * is useful. Logical UDF depth defaults to 32. Enable MaxUdfDepth for an inclusive
 * finite depth or UnlimitedUdfDepth to remove it; enabling both is an error.
 * `reserved` must be zero. `cancellation`, when enabled, must remain a live
 * handle until the synchronous call returns.
 */
typedef struct {
    /**
     * OR-ed [`PurrdfGovernorFlag`] values.
     */
    uint32_t enabled;
    /**
     * Reserved for ABI-compatible extension; must be zero.
     */
    uint32_t reserved;
    /**
     * Inclusive fuel ceiling.
     */
    uint64_t fuel;
    /**
     * Inclusive query-answer ceiling.
     */
    uint64_t max_answers;
    /**
     * Inclusive peak intermediate-cell ceiling.
     */
    uint64_t max_intermediate_cells;
    /**
     * Inclusive scratch-byte ceiling.
     */
    uint64_t max_scratch_bytes;
    /**
     * Inclusive remote-request ceiling on host fetches: each `SERVICE` request and each
     * fetch of a `LOAD`, the first fetch and each redirect hop, counts one. A redirect
     * the host follows itself is part of its fetch.
     */
    uint64_t max_remote_requests;
    /**
     * Inclusive logical depth when MaxUdfDepth is enabled.
     * MaxUdfDepth and UnlimitedUdfDepth are mutually exclusive.
     */
    uint64_t max_udf_depth;
    /**
     * Relative wall-clock budget in milliseconds.
     */
    uint64_t deadline_millis;
    /**
     * Optional shareable cancellation handle.
     */
    const PurrdfCancellation *cancellation;
} PurrdfQueryGovernors;

/**
 * C-ABI whole-read limits for hostile GTS input.
 *
 * Authenticated GTS v2 reads apply `encoded_input_bytes`, `items`,
 * `total_decoded_bytes`, and `rows`. The remaining fields retain their GTS v1
 * meanings; in particular, setting `work` to zero does not set a v2 work budget.
 */
typedef struct {
    /**
     * Complete encoded input bytes.
     */
    uint64_t encoded_input_bytes;
    /**
     * CBOR sequence item count.
     */
    uint64_t items;
    /**
     * Encoded bytes in one header or frame.
     */
    uint64_t encoded_frame_bytes;
    /**
     * Decoded bytes in one non-blob payload.
     */
    uint64_t decoded_frame_bytes;
    /**
     * Decoded bytes in one blob payload.
     */
    uint64_t decoded_blob_bytes;
    /**
     * Aggregate decoded payload bytes.
     */
    uint64_t total_decoded_bytes;
    /**
     * Accepted term rows.
     */
    uint64_t terms;
    /**
     * Accepted RDF and suppression rows.
     */
    uint64_t rows;
    /**
     * Retained reader metadata entries.
     */
    uint64_t metadata_entries;
    /**
     * Reader diagnostics.
     */
    uint64_t diagnostics;
    /**
     * Measurable reader work events.
     */
    uint64_t work;
} PurrdfGtsReadLimits;

/**
 * Borrowed caller-pinned public key for authenticated GTS import.
 */
typedef struct {
    /**
     * Exact signature key identifier bytes.
     */
    const uint8_t *key_id;
    /**
     * Length of `key_id`.
     */
    size_t key_id_len;
    /**
     * 1 for Ed25519 or 2 for the composite algorithm.
     */
    uint32_t algorithm;
    /**
     * Encoded public-key bytes.
     */
    const uint8_t *public_key;
    /**
     * Length of `public_key`.
     */
    size_t public_key_len;
} PurrdfGtsTrustedKeyV1;

/**
 * Authentication evidence written by [`purrdf_from_gts_authenticated_v1`].
 */
typedef struct {
    /**
     * 1 for GTS v1 or 2 for GTS v2.
     */
    uint32_t generation;
    /**
     * Final checked head bytes.
     */
    uint8_t observed_head[32];
    /**
     * Significant bytes in `observed_head`.
     */
    size_t observed_head_len;
    /**
     * Signatures verified under caller-pinned trust.
     */
    size_t signatures;
    /**
     * Fully authenticated segments.
     */
    size_t authenticated_segments;
    /**
     * Caller-pinned keys admitted before generation dispatch.
     */
    size_t trusted_keys_supplied;
} PurrdfGtsAuthenticationEvidenceV1;

/**
 * Borrowed input for a certified shard query. The name is an exact UTF-8
 * identifier without a terminator. The library performs no path lookup.
 */
typedef struct {
    /**
     * Name in the authorized request document.
     */
    const uint8_t *name;
    /**
     * Name byte length.
     */
    size_t name_len;
    /**
     * Immutable publication or source.
     */
    const uint8_t *bytes;
    /**
     * File byte length.
     */
    size_t len;
} PurrdfGtsShardInputV1;

/**
 * A fixed projection of the kernel's eight currently named resource dimensions.
 *
 * This layout remains fixed when the Rust vocabulary grows. New dimensions need
 * an additional C evidence carrier retaining the complete native receipt.
 */
typedef struct {
    /**
     * Fuel units.
     */
    uint64_t fuel;
    /**
     * Final answer units.
     */
    uint64_t answer_rows;
    /**
     * Peak intermediate cells.
     */
    uint64_t intermediate_cells;
    /**
     * Scratch bytes.
     */
    uint64_t scratch_bytes;
    /**
     * Remote requests.
     */
    uint64_t remote_requests;
    /**
     * UDF recursion depth.
     */
    uint64_t udf_depth;
    /**
     * Demand-paged pages.
     */
    uint64_t pages;
    /**
     * Demand-paged bytes.
     */
    uint64_t bytes;
} PurrdfResourceVector;

/**
 * Typed details of the governor that stopped an execution.
 */
typedef struct {
    /**
     * [`PurrdfGovernorTripKind`] discriminant.
     */
    int32_t kind;
    /**
     * [`PurrdfResourceDimension`] discriminant, or `-1` when absent or not represented
     * by this ABI. A budget/refusal still retains its kind and counts in that case.
     */
    int32_t dimension;
    /**
     * [`PurrdfStopCause`] discriminant.
     */
    int32_t stop_cause;
    /**
     * Inclusive ceiling for a budget/refusal; zero otherwise.
     */
    uint64_t limit;
    /**
     * Observed consumption for a budget trip; zero otherwise.
     */
    uint64_t consumed;
    /**
     * Planner estimate for an admission refusal; zero otherwise.
     */
    uint64_t estimate;
} PurrdfGovernorTrip;

/**
 * One governed execution's deterministic accounting receipt projected to this ABI.
 *
 * The consumed and limit vectors retain their eight fixed fields. Complete evidence
 * for a future Rust dimension needs an additive carrier owning the native receipt;
 * the projected fields cannot recover measurements that they do not represent.
 */
typedef struct {
    /**
     * Consumption charged per dimension.
     */
    PurrdfResourceVector consumed;
    /**
     * Ceilings in force per dimension.
     */
    PurrdfResourceVector limits;
    /**
     * The terminal trip, or `kind == NONE` on completion.
     */
    PurrdfGovernorTrip trip;
    /**
     * Every XPath F&O numeric error the execution absorbed into an unbound value (an
     * expression error is not a query error, SPARQL 1.1 §17.2), counted per code and
     * indexed by [`PurrdfExpressionErrorCode`]: `expression_errors[0]` counts
     * `err:FOAR0001` (`1 / 0`), `[1]` `err:FOAR0002`, `[2]` `err:FOCA0001`, `[3]`
     * `err:FOCA0002`, `[4]` `err:FOCA0003`, `[5]` `err:FOCA0006`, `[6]` `err:FORG0001`
     * and `[7]` `err:XPTY0004`. All zero for an execution that raised none.
     */
    uint64_t expression_errors[8];
} PurrdfGovernorEvidence;

/**
 * The certificate paired with a governed query result.
 */
typedef struct {
    /**
     * [`PurrdfPartialKind`] discriminant.
     */
    int32_t kind;
    /**
     * `1` when the returned items are the true output's ordered prefix.
     */
    uint8_t positional_prefix;
    /**
     * Operator label when `kind == UNKNOWN`; process-lifetime borrowed UTF-8 otherwise empty.
     */
    PurrdfStr barrier;
} PurrdfPartialCertificate;

/**
 * Evidence for both phases of a governed entailment-aware query.
 */
typedef struct {
    /**
     * `1` when closure completed and phase two ran; `0` on closure stop.
     */
    uint8_t query_ran;
    /**
     * Reserved for ABI-compatible extension; must be zero.
     */
    uint8_t reserved[7];
    /**
     * Phase-two evidence, or an all-zero carrier when `query_ran == 0`.
     */
    PurrdfGovernorEvidence query;
    /**
     * Closure-phase stop, or `kind == NONE` when closure completed.
     */
    PurrdfGovernorTrip closure_trip;
} PurrdfGovernedEntailmentEvidence;

/**
 * A C callback receiving ONE WINDOW of a serialized document.
 *
 * Called repeatedly as the document is produced, never once with the whole thing.
 * Return `0` to accept the window; any other value aborts the serialization and
 * surfaces as [`PurrdfStatus::SerializeError`], carrying the value returned.
 *
 * The pointer and length are valid only for the duration of the call: the bytes are
 * the serializer's staging window and are reused immediately afterwards. A callback
 * that needs to keep them must copy them.
 * The alias itself carries the `Option`, which is what makes the header declare a plain
 * nullable C function pointer. Spelled `Option<PurrdfWriteCallback>` at the
 * parameter instead, the header would need an opaque `Option_PurrdfWriteCallback`
 * struct — a declaration that compiles and that no C caller can actually pass a
 * function to.
 */
typedef int32_t (*PurrdfWriteCallback)(const uint8_t *chunk, size_t len, void *user_data);

/**
 * The SemVer ABI version reported by `purrdf_abi_version`.
 */
typedef struct {
    /**
     * Major version: incompatible ABI change.
     */
    uint32_t major;
    /**
     * Minor version: backward-compatible additions.
     */
    uint32_t minor;
    /**
     * Patch version: backward-compatible fixes.
     */
    uint32_t patch;
} PurrdfAbiVersion;

/**
 * `#[repr(C)]` twin of `purrdf_core`'s `RdfStoreCapabilities` (each `bool`
 * rendered as `0`/`1`). The seven flags mirror the kernel exactly.
 */
typedef struct {
    /**
     * The dataset distinguishes named graphs from the default graph.
     */
    uint8_t named_graphs;
    /**
     * The dataset carries RDF-1.2 quoted triples (the star layer).
     */
    uint8_t quoted_triples;
    /**
     * The dataset carries reifier bindings.
     */
    uint8_t reifiers;
    /**
     * The dataset carries annotation triples.
     */
    uint8_t annotations;
    /**
     * The dataset carries per-quad source locations.
     */
    uint8_t source_locations;
    /**
     * The dataset carries projection loss records.
     */
    uint8_t loss_records;
    /**
     * The dataset carries an out-of-band lookaside.
     */
    uint8_t lookaside;
} PurrdfCapabilities;

#ifdef __cplusplus
extern "C" {
#endif // __cplusplus

/**
 * Expose the buffer's bytes as a borrowed pointer + length. The pointer is
 * valid until `purrdf_buffer_free(buf)`; the C side must not free it. For an
 * empty buffer `*out_ptr` may be a non-null dangling pointer with `*out_len == 0`.
 *
 * # Safety
 * `buf` must be a live buffer handle; `out_ptr`/`out_len` must be writable.
 */
int32_t purrdf_buffer_data(const PurrdfBuffer *buf, const uint8_t **out_ptr, size_t *out_len);

/**
 * Release a buffer handle. No-op on null.
 *
 * # Safety
 * `buf` must be null or a live buffer handle not already freed.
 */
void purrdf_buffer_free(PurrdfBuffer *buf);

/**
 * Open a pattern cursor. Each of `s`/`p`/`o` is a nullable input term view
 * (null = unbound). `g` is a non-null [`PurrdfGraphMatch`] (use kind `Any` for
 * "any graph"). A bound term/graph value that is interned nowhere yields an
 * empty cursor (not an error). The cursor pins the dataset's `Arc` and advances
 * the selected core index lazily; opening it does not collect matching rows.
 *
 * # Safety
 * `dataset` must be a live handle; the view/match pointers must be valid where
 * non-null; the out-params must be writable.
 */
int32_t purrdf_quads_for_pattern(const PurrdfDataset *dataset,
                                 const PurrdfTermView *s,
                                 const PurrdfTermView *p,
                                 const PurrdfTermView *o,
                                 const PurrdfGraphMatch *g,
                                 PurrdfCursor **out_cursor,
                                 PurrdfError **out_error);

/**
 * Advance to the next quad. On success fills the four term views; `out_has_graph`
 * is `0` for default-graph quads (the `out_g` view is then a zeroed placeholder).
 * The `PurrdfStr` pointers inside the views are valid until the next
 * `purrdf_cursor_next` on this cursor or `purrdf_cursor_free`. Returns
 * `PurrdfStatus::CursorExhausted` (a non-error terminal signal, `> 0`) when no
 * rows remain.
 *
 * # Safety
 * `cursor` must be a live cursor; the out-params must be writable.
 */
int32_t purrdf_cursor_next(PurrdfCursor *cursor,
                           PurrdfTermView *out_s,
                           PurrdfTermView *out_p,
                           PurrdfTermView *out_o,
                           PurrdfTermView *out_g,
                           uint8_t *out_has_graph);

/**
 * Release a cursor handle. No-op on null.
 *
 * # Safety
 * `cursor` must be null or a live cursor not already freed.
 */
void purrdf_cursor_free(PurrdfCursor *cursor);

/**
 * Expand original JSON-LD/YAML-LD source bytes into owned expanded JSON bytes.
 * Source/request pointers are borrowed only during this synchronous call.
 * Success publishes one buffer, without an added newline or NUL. Release it
 * with `purrdf_buffer_free`; diagnostic ownership ends at `purrdf_error_free`.
 * Request/native phases and the final host buffer control are separate accounts.
 * # Safety
 * Both input pointers must be non-null and readable for their addressable lengths.
 * Output/error slots must be writable, initially empty, and independent of input
 * storage. Aliased output/error slots are refused without writing through either.
 */
int32_t purrdf_document_expand(const uint8_t *source,
                               size_t source_len,
                               const uint8_t *request_json,
                               size_t request_len,
                               PurrdfBuffer **out_buffer,
                               PurrdfError **out_error);

/**
 * Compact source bytes under the explicit output context in the request.
 * Returns one owned UTF-8 JSON buffer; release buffer/error through their free functions.
 * # Safety
 * Inputs must be readable for their addressable lengths, and non-null. Output
 * slots must be writable, initially empty and independent of the input storage.
 */
int32_t purrdf_document_compact(const uint8_t *source,
                                size_t source_len,
                                const uint8_t *request_json,
                                size_t request_len,
                                PurrdfBuffer **out_buffer,
                                PurrdfError **out_error);

/**
 * Flatten source bytes, compacting only with a non-null request output context.
 * Returns one owned UTF-8 JSON buffer; release buffer/error through their free functions.
 * # Safety
 * Inputs must be readable for their addressable lengths, and non-null. Output
 * slots must be writable, initially empty and independent of the input storage.
 */
int32_t purrdf_document_flatten(const uint8_t *source,
                                size_t source_len,
                                const uint8_t *request_json,
                                size_t request_len,
                                PurrdfBuffer **out_buffer,
                                PurrdfError **out_error);

/**
 * Frame separate source/frame bytes through the native two-document operation.
 * Success publishes one owned UTF-8 JSON buffer without a newline or NUL.
 * Release the buffer with `purrdf_buffer_free` and errors with `purrdf_error_free`.
 * # Safety
 * All three inputs must be non-null and readable for their addressable lengths.
 * Output/error slots must be writable, initially empty and independent of input
 * storage. Aliased slots are refused without writing through either.
 */
int32_t purrdf_document_frame(const uint8_t *source,
                              size_t source_len,
                              const uint8_t *frame,
                              size_t frame_len,
                              const uint8_t *request_json,
                              size_t request_len,
                              PurrdfBuffer **out_buffer,
                              PurrdfError **out_error);

/**
 * Materialize an RDF document under a SPARQL entailment regime.
 *
 * `document` is parsed as N-Quads, which accepts an N-Triples document
 * unchanged, so a document that names a graph keeps naming it. `regime` is one
 * of `simple`, `rdf`, `rdfs`, `owl-rl`, `owl-direct`, `rif`, `d` — the same
 * spellings the CLI, WASM and the Python surface accept — and ALL SEVEN
 * materialize; none is refused for being the regime it is.
 *
 * `program` is the regime's own rule document. `rif` entails under the CALLER's
 * rules, so for that spelling `program` is a normative RIF-in-XML document (an
 * `Import` is refused: resolving one is I/O this boundary does not perform).
 * Every other regime's rule table is the specification's, so `program` must be
 * the empty string `""` — a non-empty one is an ERROR rather than a silently
 * discarded argument, because a caller who passed rules to `rdfs` believes they
 * ran.
 *
 * On success `*out_nquads` receives the canonical line-sequence N-Quads closure —
 * every input quad plus every triple the regime's implemented rules infer — and
 * `*out_report` receives the byte-stable rendered reasoning report, which names
 * which rules fired and how often, which specification rules did NOT fire, which
 * constructs were left at a boundary, the evaluation budget, and the calculus's
 * contract hash. **Free BOTH with `purrdf_buffer_free`.** The report is not
 * optional: all seventy-eight OWL 2 RL rules now run, so a caller that reported
 * "OWL-RL entailment" without saying which CONSTRUCTS were left at a boundary
 * would be making exactly the overclaim the report exists to prevent — a
 * complete rule table is not a complete closure.
 *
 * `max_stored_facts` bounds the facts each evaluation store may hold and
 * `max_join_steps` the candidate solutions the rules may enumerate, for the `rdf`, `rdfs`,
 * `owl-rl` and `d` regimes. Each may be NULL for the target's default — 4194304 facts and
 * 1048576 join steps natively — or point at an exact limit. `max_term_arena_bytes`
 * bounds retained term surfaces, defaulting to 16777216 bytes. A run past a limit fails
 * the call naming the limit, the numbers and the parameter that raises it; a run inside
 * them returns exactly the closure larger limits would, and the report's
 * `contract-hash` names the calculus under the limits in force.
 *
 * `import_iris`, `import_documents`, `import_count`, `premise_iris` and
 * `premise_iri_count` are `purrdf_entail_certain_answers`'s: OWL 2 defines an ontology's
 * imports closure to BE the ontology, so a document carrying an `owl:imports` is closed
 * over the merge of itself and every document the closure names, and the report then
 * states `ontology-import-resolved`. An import the table does not resolve, and the
 * document does not already hold, is an error naming it — never a closure of a smaller
 * ontology — and so is a table entry the closure never reaches. `import_count == 0` and
 * `premise_iri_count == 0`, with NULL arrays, is the ordinary "imports nothing" case.
 *
 * On any error neither out-param is written, so there is nothing to free.
 *
 * # Safety
 * `document`, `regime` and `program` must be non-null, NUL-terminated C strings; when
 * `import_count` is non-zero, `import_iris` and `import_documents` must each address at
 * least `import_count` readable, non-null, NUL-terminated C strings; when
 * `premise_iri_count` is non-zero, `premise_iris` must address that many non-null,
 * NUL-terminated C strings; `max_stored_facts`, `max_join_steps` and `max_term_arena_bytes` must each be null or
 * readable; `out_nquads` and `out_report` must be writable pointers; `out_error` must be
 * null or writable.
 */
int32_t purrdf_entail_materialize_to_nquads(const char *document,
                                            const char *regime,
                                            const char *program,
                                            const char *const *import_iris,
                                            const char *const *import_documents,
                                            size_t import_count,
                                            const char *const *premise_iris,
                                            size_t premise_iri_count,
                                            const uint64_t *max_stored_facts,
                                            const uint64_t *max_join_steps,
                                            const uint64_t *max_term_arena_bytes,
                                            PurrdfBuffer **out_nquads,
                                            PurrdfBuffer **out_report,
                                            const char *canonical_search,
                                            const PurrdfCancellation *cancellation,
                                            PurrdfBuffer **out_canonicalization_json,
                                            PurrdfError **out_error);

/**
 * Write the rule table the specification *defines* `regime` by — one canonical
 * rule name per newline-terminated line, in specification table order — to
 * `*out_buffer` (free with `purrdf_buffer_free`).
 *
 * An empty buffer for a regime with no rule table of its own (`simple`, plus
 * `owl-direct`, which decides through the tableau, and `rif`, which entails under the
 * caller's rules — all three still MATERIALIZE). `owl-rl` yields all 78 rules of OWL 2
 * Profiles §4.3 Tables 4–9 whether or not this build fires them — that is the
 * point: diff it against `purrdf_entail_implemented_rules` to measure the gap.
 *
 * # Safety
 * `regime` must be a non-null, NUL-terminated C string; `out_buffer` must be a
 * writable pointer; `out_error` must be null or writable.
 */
int32_t purrdf_entail_rules(const char *regime, PurrdfBuffer **out_buffer, PurrdfError **out_error);

/**
 * Write the subset of `purrdf_entail_rules(regime)` this build's chase actually
 * fires today to `*out_buffer` (free with `purrdf_buffer_free`).
 *
 * `purrdf_entail_rules(r)` minus `purrdf_entail_implemented_rules(r)` is the
 * regime's measurable gap — the same set the rendered report's `missing` lines
 * name.
 *
 * # Safety
 * `regime` must be a non-null, NUL-terminated C string; `out_buffer` must be a
 * writable pointer; `out_error` must be null or writable.
 */
int32_t purrdf_entail_implemented_rules(const char *regime,
                                        PurrdfBuffer **out_buffer,
                                        PurrdfError **out_error);

/**
 * Write the rules this build fires BEYOND `regime`'s specification table to
 * `*out_buffer` (free with `purrdf_buffer_free`).
 *
 * Disjoint from both `purrdf_entail_rules(regime)` and
 * `purrdf_entail_implemented_rules(regime)`: the normative table is a statement
 * about the specification and does not move because this build fires a sound rule
 * the table happens not to list. A rendered report names the same rules on its
 * `extension` line — this answers the question without materializing a dataset
 * first. Empty for a lane with nothing added to it.
 *
 * # Safety
 * `regime` must be a non-null, NUL-terminated C string; `out_buffer` must be a
 * writable pointer; `out_error` must be null or writable.
 */
int32_t purrdf_entail_extensions(const char *regime,
                                 PurrdfBuffer **out_buffer,
                                 PurrdfError **out_error);

/**
 * Decide whether an ontology has a model at all.
 *
 * `document` is parsed as N-Quads (which accepts N-Triples). `step_cap` narrows
 * the per-decision tableau step cap; **0 means the knowledge base's own cap**, not
 * a cap of zero steps. The cap can only NARROW — a value above the knowledge
 * base's own ceiling has no effect — so this cannot be used to make a hard
 * instance answerable, only to make the `budget-exhausted` certificate reachable.
 *
 * `work_cap` narrows the per-decision WORK cap on the same rules — **0 means the
 * knowledge base's own cap**, and it can only NARROW. It bounds what `step_cap`
 * structurally cannot: a round is a PASS over the completion graph rather than a
 * unit of cost, so an ontology can make each round enormously more expensive
 * without making the search take more rounds. A run that reaches it answers
 * `unknown` with `work` equal to `work-budget` in its certificate.
 *
 * On success `*out_answer` receives `consistency true|false|unknown` and
 * `*out_certificate` the rendered `purrdf-dl-certificate 1` block, which says
 * whether the search was `decided`, `decided-within-boundaries` (some axiom of the
 * supplied ontology never became a DL clause — the certificate names each
 * construct) or `budget-exhausted`. **Free BOTH with `purrdf_buffer_free`.**
 *
 * This is the only DL service that answers for an unsatisfiable ontology, because
 * it is the one that detects one; every other refuses rather than returning the
 * vacuous answer an ontology with no model gives.
 *
 * `import_iris`, `import_documents`, `import_count`, `premise_iris` and
 * `premise_iri_count` are `purrdf_entail_certain_answers`'s: OWL 2 defines an ontology's
 * imports closure to BE the ontology, so consistency is decided for the ontology merged
 * with every document the closure names, and the certificate then names
 * `ontology-import-resolved`. An import the table does not resolve, and the ontology does
 * not already hold, is an error naming it — never a verdict over a smaller ontology — and
 * so is a table entry the closure never reaches.
 *
 * # Safety
 * `document` must be a non-null, NUL-terminated C string; when `import_count` is non-zero,
 * `import_iris` and `import_documents` must each address at least `import_count` readable,
 * non-null, NUL-terminated C strings; when `premise_iri_count` is non-zero, `premise_iris`
 * must address that many non-null, NUL-terminated C strings; `out_answer` and
 * `out_certificate` must be writable pointers; `out_error` must be null or writable.
 */
int32_t purrdf_entail_consistency(const char *document,
                                  const char *const *import_iris,
                                  const char *const *import_documents,
                                  size_t import_count,
                                  const char *const *premise_iris,
                                  size_t premise_iri_count,
                                  uint32_t step_cap,
                                  uint32_t work_cap,
                                  PurrdfBuffer **out_answer,
                                  PurrdfBuffer **out_certificate,
                                  const char *canonical_search,
                                  const PurrdfCancellation *cancellation,
                                  PurrdfBuffer **out_canonicalization_json,
                                  PurrdfError **out_error);

/**
 * Classify: the entailed subsumption hierarchy over the ontology's named classes.
 *
 * `*out_answer` receives `equivalent`, `subclass`, `direct` and `unsatisfiable`
 * lines (in that block order); `*out_certificate` the `purrdf-dl-certificate 1`
 * block. **Free BOTH with `purrdf_buffer_free`.** `step_cap` and `work_cap` behave
 * exactly as in [`purrdf_entail_consistency`].
 *
 * Classification reuses shared saturation; the certificate's `decisions` line
 * records its actual tableau runs. Incomplete directness returns an error with
 * `owl-directness-unavailable` and the original full certificate in its message;
 * neither answer out-parameter is written.
 *
 * # Safety
 * As [`purrdf_entail_consistency`].
 */
int32_t purrdf_entail_classify(const char *document,
                               uint32_t step_cap,
                               uint32_t work_cap,
                               PurrdfBuffer **out_answer,
                               PurrdfBuffer **out_certificate,
                               const char *canonical_search,
                               const PurrdfCancellation *cancellation,
                               PurrdfBuffer **out_canonicalization_json,
                               PurrdfError **out_error);

/**
 * Realize: the entailed types of the ontology's named individuals, and the most
 * specific of them.
 *
 * `*out_answer` receives `type` lines followed by `direct-type` lines;
 * `*out_certificate` the `purrdf-dl-certificate 1` block. **Free BOTH with
 * `purrdf_buffer_free`.** `step_cap` and `work_cap` behave exactly as in
 * [`purrdf_entail_consistency`].
 *
 * Incomplete directness returns an error with `owl-directness-unavailable` and
 * the original full certificate in its message; neither answer out-parameter is written.
 *
 * # Safety
 * As [`purrdf_entail_consistency`].
 */
int32_t purrdf_entail_realize(const char *document,
                              uint32_t step_cap,
                              uint32_t work_cap,
                              PurrdfBuffer **out_answer,
                              PurrdfBuffer **out_certificate,
                              const char *canonical_search,
                              const PurrdfCancellation *cancellation,
                              PurrdfBuffer **out_canonicalization_json,
                              PurrdfError **out_error);

/**
 * Instance retrieval: the named individuals entailed to be instances of `class`.
 *
 * `class` is ONE N-Triples term — `<iri>` or `_:label`, angle brackets included. A
 * class the ontology never mentions is not an error: nothing constrains it, so the
 * empty answer for it is a real answer.
 *
 * `*out_answer` receives `instance <term>` lines; `*out_certificate` the
 * `purrdf-dl-certificate 1` block. **Free BOTH with `purrdf_buffer_free`.**
 * `step_cap` and `work_cap` behave exactly as in [`purrdf_entail_consistency`].
 *
 * # Safety
 * `document` and `class` must be non-null, NUL-terminated C strings; `out_answer`
 * and `out_certificate` must be writable pointers; `out_error` must be null or
 * writable.
 */
int32_t purrdf_entail_instances(const char *document,
                                const char *class_,
                                uint32_t step_cap,
                                uint32_t work_cap,
                                PurrdfBuffer **out_answer,
                                PurrdfBuffer **out_certificate,
                                const char *canonical_search,
                                const PurrdfCancellation *cancellation,
                                PurrdfBuffer **out_canonicalization_json,
                                PurrdfError **out_error);

/**
 * Axiom entailment: does the ontology entail `axiom`?
 *
 * `axiom` is ONE triple of the OWL 2 RDF mapping, in N-Triples syntax. Seven
 * reserved predicates select the seven named axiom kinds — `rdfs:subClassOf`,
 * `owl:equivalentClass`, `owl:disjointWith`, `rdf:type`, `owl:sameAs`,
 * `owl:differentFrom`, `rdfs:subPropertyOf` — and any other predicate is an
 * object-property assertion. No encoding is invented: this is the mapping the
 * reasoner's own reverse mapping reads.
 *
 * `*out_answer` receives `entails true|false|unknown` and then the axiom as it was
 * READ (`axiom <kind>` plus one `term` line each), so a caller can see which axiom
 * its predicate selected. `*out_certificate` receives the
 * `purrdf-dl-certificate 1` block. **Free BOTH with `purrdf_buffer_free`.**
 *
 * # Safety
 * `document` and `axiom` must be non-null, NUL-terminated C strings; `out_answer`
 * and `out_certificate` must be writable pointers; `out_error` must be null or
 * writable.
 */
int32_t purrdf_entail_entails(const char *document,
                              const char *axiom,
                              uint32_t step_cap,
                              uint32_t work_cap,
                              PurrdfBuffer **out_answer,
                              PurrdfBuffer **out_certificate,
                              const char *canonical_search,
                              const PurrdfCancellation *cancellation,
                              PurrdfBuffer **out_canonicalization_json,
                              PurrdfError **out_error);

/**
 * Certify the ontology against the OWL 2 profiles.
 *
 * Purely syntactic — no tableau, no closure, no budget — so this is the one
 * reasoning service whose certificate is NOT a `purrdf-dl-certificate`: there is
 * no search whose completeness could be reported, and rendering a fabricated one
 * would be exactly the overclaim the certificates exist to prevent.
 *
 * `*out_answer` receives `certified <profile>` lines, most restrictive first (EL,
 * QL, RL, DL, Full). `*out_certificate` receives the
 * `purrdf-owl-profile-certificate 1` block: every violation with its blocking
 * term, the node it was written on and the reason, a dense `certifies-<profile>`
 * line per profile, and the `one-directional true` gate — a certification PROVES
 * membership, a violation does NOT prove non-membership. **Free BOTH with
 * `purrdf_buffer_free`.**
 *
 * # Safety
 * `document` must be a non-null, NUL-terminated C string; `out_answer` and
 * `out_certificate` must be writable pointers; `out_error` must be null or
 * writable.
 */
int32_t purrdf_entail_profile(const char *document,
                              PurrdfBuffer **out_answer,
                              PurrdfBuffer **out_certificate,
                              PurrdfError **out_error);

/**
 * Extract the locality module of the ontology for a seed signature.
 *
 * `signature` is one N-Triples term per line (blank lines ignored). `method` is
 * `bot`, `top` or `star`; an unknown spelling is refused with the accepted set
 * named.
 *
 * `*out_answer` receives the extracted module as canonical line-sequence N-Quads —
 * the same serializer `purrdf_entail_materialize_to_nquads` uses.
 * `*out_certificate` receives the `purrdf-module-extraction 1` block: the method,
 * the axiom count, the signature the fixpoint CLOSED to, every triple kept
 * conservatively, and the `conservative` gate that says whether the module is the
 * minimal one or a sound superset. **Free BOTH with `purrdf_buffer_free`.**
 *
 * # Safety
 * `document`, `signature` and `method` must be non-null, NUL-terminated C strings;
 * `out_answer` and `out_certificate` must be writable pointers; `out_error` must
 * be null or writable.
 */
int32_t purrdf_entail_extract_module(const char *document,
                                     const char *signature,
                                     const char *method,
                                     PurrdfBuffer **out_answer,
                                     PurrdfBuffer **out_certificate,
                                     const char *canonical_search,
                                     const PurrdfCancellation *cancellation,
                                     PurrdfBuffer **out_canonicalization_json,
                                     PurrdfError **out_error);

/**
 * Justify a Description-Logic axiom: a minimal subset of the ontology that still
 * entails it.
 *
 * A tableau performs no derivation steps, so this is a JUSTIFICATION and
 * deliberately not called a proof; `purrdf_entail_explain_conclusion` is the chase
 * lane's genuinely derivational explanation, and the two are different kinds of
 * thing rather than two spellings of one.
 *
 * `axiom` is read exactly as `purrdf_entail_entails` reads it.
 *
 * `*out_answer` receives the justification's axioms as canonical line-sequence
 * N-Quads — a justification introduces no term, so it is an ordinary RDF 1.2
 * dataset of axioms already present in the input. `*out_certificate` receives the
 * `purrdf-justification 1` block, whose `sufficient` and `minimal` lines are
 * **re-decided** over the justification alone and over each of its
 * one-axiom-smaller subsets, so they check the answer rather than restate it.
 * **Free BOTH with `purrdf_buffer_free`.**
 *
 * An ontology that does not entail the axiom is an error, not an empty
 * justification: the empty set reads as "nothing is needed" and means the
 * opposite.
 *
 * # Safety
 * `document` and `axiom` must be non-null, NUL-terminated C strings; `out_answer`
 * and `out_certificate` must be writable pointers; `out_error` must be null or
 * writable.
 */
int32_t purrdf_entail_justify(const char *document,
                              const char *axiom,
                              PurrdfBuffer **out_answer,
                              PurrdfBuffer **out_certificate,
                              const char *canonical_search,
                              const PurrdfCancellation *cancellation,
                              PurrdfBuffer **out_canonicalization_json,
                              PurrdfError **out_error);

/**
 * Explain one triple of a chase closure: which rules, from which premises.
 *
 * `regime` is one of the same spellings every other entry point accepts.
 * `conclusion` is ONE N-Quads statement; its graph, if it names one, selects the
 * closure to explain.
 *
 * `*out_answer` receives `asserted`, `steps` and one `rule` line per cited rule.
 * `*out_certificate` receives the `purrdf-chase-proof 1` block, whose `derived-*`
 * lines are what the CHECKER re-derived from the proof term and the clause
 * program — not what the proof claims — so a proof whose stated conclusion its own
 * premises do not license shows up as differing lines rather than a silent
 * `checked true`. **Free BOTH with `purrdf_buffer_free`.**
 *
 * Under `rdf` and `rdfs`, a conclusion that the checkable rules derive is explained
 * and its proof checked. One that is neither asserted nor derived by them is refused
 * by name as existential: a rule that concludes about a FRESH blank node might
 * derive it, and a "proof" of such a step could only be believed.
 *
 * # Safety
 * `document`, `regime` and `conclusion` must be non-null, NUL-terminated C
 * strings; `out_answer` and `out_certificate` must be writable pointers;
 * `out_error` must be null or writable.
 */
int32_t purrdf_entail_explain_conclusion(const char *document,
                                         const char *regime,
                                         const char *conclusion,
                                         PurrdfBuffer **out_answer,
                                         PurrdfBuffer **out_certificate,
                                         PurrdfError **out_error);

/**
 * The certain answers of a basic graph pattern under an entailment regime.
 *
 * A certain answer is a substitution the knowledge base ENTAILS the pattern under —
 * true in every model, not merely present in one closure — which is what SPARQL's
 * entailment regimes define the answers to a basic graph pattern to be.
 *
 * `regime` is one of the same spellings every other entry point accepts, minus the two
 * this service is not total over: `owl-direct` is query-directed and `rif` entails under
 * a rule document, and each is defined by an input this signature does not carry, so
 * both are refused by name rather than served by a weaker lane.
 *
 * `pattern` is N-Triples with `?name` in any position, the PREDICATE included. A blank
 * node in it is a NON-DISTINGUISHED variable — constrained by the match, not projected,
 * and not a column — which is what SPARQL says a query blank node is. A variable inside an
 * RDF 1.2 triple term is an ordinary variable: it binds, it is a column, and one NAME is
 * one VARIABLE wherever it was written, so a pattern using it above and below the
 * triple-term boundary is joined rather than split into two. A predicate variable
 * is projected like any other, and under `owl-rl` it also renders a `limit`: it ranges over
 * the whole predicate vocabulary, including the schema predicates and the constructs the
 * mechanisms beyond the rule table decide, and the closure holds neither.
 *
 * `*out_answer` receives `mechanism`, one `var` line per projected variable, one `row`
 * line per certain answer, and a `limit` line per reason the row set may not be
 * EXHAUSTIVE. Every row is sound unconditionally; what needs a precondition is the claim
 * about a row that is NOT there, so no `limit` lines is the claim that the row set is
 * complete. `*out_certificate` receives the run's `purrdf-reasoning-report 4` block.
 * **Free BOTH with `purrdf_buffer_free`.**
 *
 * A pattern with a projected variable is `mechanism strict-table`: the five mechanisms
 * beyond the rule table are not run for one, because a projected variable over what any of
 * them decides is a different question — and that one of them WOULD have been needed
 * arrives as a `limit` line naming the lane, never as an exhaustive empty answer. A
 * pattern with NO projected variable is a conclusion graph, is answered by the same fold
 * `purrdf_entail_graph_entails` runs, and names whichever of the seven reached it; such an
 * answer is the relation with no columns, so a `yes` is one bare `row` line and a `no` is
 * none.
 *
 * `import_iris` and `import_documents` are the caller's `owl:imports` table, as two
 * parallel arrays of `import_count` C strings: entry `i` declares that the ontology IRI
 * `import_iris[i]` denotes the N-Quads document `import_documents[i]`. A premise carrying
 * an `owl:imports` states that its axioms are its own PLUS those of the documents it names,
 * so this is where those documents arrive — and the `owl:imports` triple stays exactly
 * where the caller wrote it. **PurRDF fetches nothing**: an ontology IRI the table does not
 * resolve, and the premise does not already hold (`<X> a owl:Ontology`, `<X> a
 * sh:ShapesGraph`, or an `owl:versionIRI` naming it), is an error naming the document, never
 * a network access
 * and never a silently empty import; an entry the premise's import closure never names is an
 * error too, since it would be read and never used. `import_count == 0` with two NULL arrays
 * is the
 * ordinary "imports nothing" case and is accepted; a NULL array with a non-zero count is a
 * caller error and is refused, never dereferenced. Resolution is transitive to a fixpoint.
 *
 * `premise_iris` / `premise_iri_count` are the IRIs the premise DOCUMENT was read from —
 * its retrieval IRI, or the base it was parsed under, when the host knows one. Each is the
 * premise's own IRI: an `owl:imports` on one of these, like one on the premise's
 * `owl:Ontology` header or on a `sh:ShapesGraph` it declares (`sh:RulesGraph` and subclasses
 * included), is an import, while an `owl:imports` on any other node — one that is only a
 * `sh:DataGraph` among them — is a premise triple and names no document. An `owl:imports` of one of these names the premise itself,
 * so it is resolved in place
 * rather than refused as missing. `premise_iri_count == 0` (the array may then be NULL) is
 * the ordinary case for a host handed bare text; like the import table it is required, in
 * the same position on every host.
 *
 * `max_stored_facts` and `max_join_steps` bound every evaluation the question is
 * answered with — the premise's closure and each re-chase a mechanism beyond the rule
 * table runs — for the `rdf`, `rdfs`, `owl-rl` and `d` regimes, exactly as
 * `purrdf_entail_materialize_to_nquads` takes them: each may be NULL for the target's
 * default (4194304 facts, 1048576 join steps natively) or point at an exact limit. A run
 * past one fails the call naming the limit, the numbers and this function's parameter
 * (`purrdf_entail_certain_answers's max_stored_facts`, …); a run inside them answers exactly as larger limits would.
 *
 * # Safety
 * `regime`, `document` and `pattern` must be non-null, NUL-terminated C strings; when
 * `import_count` is non-zero, `import_iris` and `import_documents` must each address at
 * least `import_count` readable, non-null, NUL-terminated C strings; when
 * `premise_iri_count` is non-zero, `premise_iris` must address that many non-null,
 * NUL-terminated C strings; `max_stored_facts`, `max_join_steps` and `max_term_arena_bytes` must each be null or
 * readable; `out_answer` and `out_certificate` must be writable pointers;
 * `out_error` must be null or writable.
 */
int32_t purrdf_entail_certain_answers(const char *regime,
                                      const char *document,
                                      const char *pattern,
                                      const char *const *import_iris,
                                      const char *const *import_documents,
                                      size_t import_count,
                                      const char *const *premise_iris,
                                      size_t premise_iri_count,
                                      const uint64_t *max_stored_facts,
                                      const uint64_t *max_join_steps,
                                      const uint64_t *max_term_arena_bytes,
                                      PurrdfBuffer **out_answer,
                                      PurrdfBuffer **out_certificate,
                                      PurrdfError **out_error);

/**
 * Does `premise` entail the conclusion GRAPH under `regime`'s rule table?
 *
 * NOT `purrdf_entail_entails`, which asks the OWL 2 Direct-Semantics TABLEAU about one
 * AXIOM and renders a `purrdf-dl-certificate 1` block. This asks the regime's RULE TABLE
 * about a conclusion GRAPH and renders a `purrdf-reasoning-report 4` one. Different
 * question, different calculus, different certificate — and the two banners differ so
 * neither can be parsed as the other.
 *
 * `*out_answer` opens `mechanism <name>`: WHICH of the seven mechanisms reached the
 * verdict. `strict-table` is the regime's own rule table, run once, with the conclusion
 * matched into (or proven absent from) its closure; the other five —  `refutation`,
 * `freeze`, `comprehension`, `reflexivity`, `data-range` — exist because that table DECIDES
 * no conclusion of that shape. `composite` is two or more of those folded over
 * one conclusion, which a conjunction can need and which is spelled that way rather than by
 * any one constituent's name. The name is the canonical spelling and never an enum ordinal,
 * so an eighth mechanism cannot renumber a reading of an old one.
 *
 * Then THREE verdicts, never two: `entailment entailed` (with one `binding` line per
 * existential of the conclusion), `entailment not-entailed` (a PROOF — the procedure was
 * complete for this premise — with a `miss` line), or `entailment undecided` (what an
 * incomplete procedure is entitled to say instead, with an `undecided` line naming which
 * hypothesis of which theorem the input broke). Reading the third as the second would
 * turn a limitation of this library into a false statement about the caller's data.
 * **Free BOTH buffers with `purrdf_buffer_free`.**
 *
 * `import_iris`, `import_documents`, `import_count`, `premise_iris` and
 * `premise_iri_count` are `purrdf_entail_certain_answers`'s, and apply to the PREMISE: the conclusion is a graph to
 * match rather than an ontology to close, so an `owl:imports` in it names nothing this
 * service resolves.
 *
 * `max_stored_facts` and `max_join_steps` bound every evaluation the question is
 * answered with — the premise's closure and each re-chase a mechanism beyond the rule
 * table runs — for the `rdf`, `rdfs`, `owl-rl` and `d` regimes, exactly as
 * `purrdf_entail_materialize_to_nquads` takes them: each may be NULL for the target's
 * default (4194304 facts, 1048576 join steps natively) or point at an exact limit. A run
 * past one fails the call naming the limit, the numbers and this function's parameter
 * (`purrdf_entail_graph_entails's max_stored_facts`, …); a run inside them answers exactly as larger limits would.
 *
 * # Safety
 * `regime`, `premise` and `conclusion` must be non-null, NUL-terminated C strings; when
 * `import_count` is non-zero, `import_iris` and `import_documents` must each address at
 * least `import_count` readable, non-null, NUL-terminated C strings; when
 * `premise_iri_count` is non-zero, `premise_iris` must address that many non-null,
 * NUL-terminated C strings; `max_stored_facts`, `max_join_steps` and `max_term_arena_bytes` must each be null or
 * readable; `out_answer` and `out_certificate` must be writable pointers;
 * `out_error` must be null or writable.
 */
int32_t purrdf_entail_graph_entails(const char *regime,
                                    const char *premise,
                                    const char *conclusion,
                                    const char *const *import_iris,
                                    const char *const *import_documents,
                                    size_t import_count,
                                    const char *const *premise_iris,
                                    size_t premise_iri_count,
                                    const uint64_t *max_stored_facts,
                                    const uint64_t *max_join_steps,
                                    const uint64_t *max_term_arena_bytes,
                                    PurrdfBuffer **out_answer,
                                    PurrdfBuffer **out_certificate,
                                    PurrdfError **out_error);

/**
 * `purrdf_entail_graph_entails` with the warrant RE-DECIDED, without running a reasoner.
 *
 * The re-check re-derives nothing, deliberately: "the closure follows from the premise"
 * is the chase's claim and `purrdf_entail_explain_conclusion` is its checker, while "the
 * conclusion follows from the closure" is this one and is finite and purely
 * combinatorial — a graph homomorphism, or a set of lookups against a refutation's own
 * closure. Folding them would cost what the original call cost and give a caller no
 * independent check at all.
 *
 * `*out_answer` is `purrdf_entail_graph_entails`'s, plus `warrant present|absent` and
 * `verified true|false|not-applicable`. `warrant absent` / `verified not-applicable` is
 * a `not-entailed` or an `undecided`: there is no evidence to re-decide, and a `false`
 * there would read as a failed check rather than as an absent one.
 * **Free BOTH buffers with `purrdf_buffer_free`.**
 *
 * `import_iris`, `import_documents`, `import_count`, `premise_iris` and
 * `premise_iri_count` are `purrdf_entail_certain_answers`'s. The re-check runs against the premise AS WRITTEN
 * rather than against its imports closure: a warrant re-decidable from the caller's own
 * document is a stronger check than one only re-decidable against a graph the library
 * assembled.
 *
 * `max_stored_facts` and `max_join_steps` bound every evaluation the question is
 * answered with — the premise's closure and each re-chase a mechanism beyond the rule
 * table runs — for the `rdf`, `rdfs`, `owl-rl` and `d` regimes, exactly as
 * `purrdf_entail_materialize_to_nquads` takes them: each may be NULL for the target's
 * default (4194304 facts, 1048576 join steps natively) or point at an exact limit. A run
 * past one fails the call naming the limit, the numbers and this function's parameter
 * (`purrdf_entail_verify_entailment's max_stored_facts`, …); a run inside them answers exactly as larger limits would.
 *
 * # Safety
 * `regime`, `premise` and `conclusion` must be non-null, NUL-terminated C strings; when
 * `import_count` is non-zero, `import_iris` and `import_documents` must each address at
 * least `import_count` readable, non-null, NUL-terminated C strings; when
 * `premise_iri_count` is non-zero, `premise_iris` must address that many non-null,
 * NUL-terminated C strings; `max_stored_facts`, `max_join_steps` and `max_term_arena_bytes` must each be null or
 * readable; `out_answer` and `out_certificate` must be writable pointers;
 * `out_error` must be null or writable.
 */
int32_t purrdf_entail_verify_entailment(const char *regime,
                                        const char *premise,
                                        const char *conclusion,
                                        const char *const *import_iris,
                                        const char *const *import_documents,
                                        size_t import_count,
                                        const char *const *premise_iris,
                                        size_t premise_iri_count,
                                        const uint64_t *max_stored_facts,
                                        const uint64_t *max_join_steps,
                                        const uint64_t *max_term_arena_bytes,
                                        PurrdfBuffer **out_answer,
                                        PurrdfBuffer **out_certificate,
                                        PurrdfError **out_error);

/**
 * Answer one Description-Logic service WITH the proof term of the run that answered.
 *
 * **THE OPT-IN.** Every `purrdf_entail_*` entry point above is unchanged and records
 * nothing, so a caller who does not want a proof runs exactly the search they ran before
 * and pays exactly what they paid before. This one RECORDS — which costs the completion
 * graph of every tableau run it keeps — and hands back a document
 * [`purrdf_entail_check_proof`] can verify.
 *
 * `service` is one of `consistency`, `class-satisfiability`, `classify`, `realize`,
 * `instances`, `entails`, `extract-module`; an unknown spelling is an error naming the
 * accepted set. `argument` is the question's own input in that service's grammar:
 *
 * * `""` for `consistency`, `classify` and `realize` — a non-empty one is an ERROR rather
 *   than a silently discarded argument;
 * * ONE N-Triples term for `class-satisfiability` and `instances`;
 * * ONE triple of the OWL 2 RDF mapping for `entails`;
 * * a `method <bot|top|star>` line then one term per line for `extract-module`.
 *
 * `step_cap` and `work_cap` behave exactly as in [`purrdf_entail_consistency`].
 *
 * On success `*out_answer` and `*out_certificate` receive exactly the bytes the same
 * question would produce WITHOUT a proof — recording is an observation the reasoner makes
 * of itself, never a lever it reads — and `*out_proof` receives the `purrdf-dl-proof 1`
 * document. **Free ALL THREE with `purrdf_buffer_free`.** On any error none of the three
 * out-params is written, so there is nothing to free.
 *
 * # Safety
 * `document`, `service` and `argument` must be non-null, NUL-terminated C strings;
 * `out_answer`, `out_certificate` and `out_proof` must be writable pointers; `out_error`
 * must be null or writable.
 */
int32_t purrdf_entail_prove(const char *document,
                            const char *service,
                            const char *argument,
                            uint32_t step_cap,
                            uint32_t work_cap,
                            PurrdfBuffer **out_answer,
                            PurrdfBuffer **out_certificate,
                            PurrdfBuffer **out_proof,
                            const char *canonical_search,
                            const PurrdfCancellation *cancellation,
                            PurrdfBuffer **out_canonicalization_json,
                            PurrdfError **out_error);

/**
 * CHECK a proof against the CALLER's own ontology, question and answer.
 *
 * **THE CHECKER**, and the shape [`purrdf_entail_verify_entailment`] set: a consumer holds
 * evidence and re-decides it here. Nothing in this call trusts the producer. The ontology
 * is parsed from `document`, the question is re-derived from `service` and `argument`, the
 * claims are read back out of `answer`'s own grammar, and the checking context comes from a
 * reverse mapping this call performs itself. The proof supplies the runs and nothing else,
 * so an `entails` proof for a different axiom, a proof for a different document, and a
 * genuine proof of some OTHER answer are each REFUSED.
 *
 * `answer` and `certificate` may each be the empty string, and each empty one is a WEAKER
 * check that SAYS SO rather than one that quietly passed: with no answer the report reads
 * `answer not-checked`, and with no certificate a proof carrying a stopping receipt is
 * refused, because there is nothing for the receipt to be a receipt of.
 *
 * On success `*out_report` receives the `purrdf-dl-proof-check 1` block — the digest and
 * input identity it checked, the runs it replayed, and the `attested`/`trusted`/`unattested`
 * counts with the producer-shared components the whole check rests on. **Free it with
 * `purrdf_buffer_free`.** There is no `verified` line: a verification that FAILED is an
 * error, so a rendered `true` would be a constant rather than a gate.
 *
 * A `proof` document reading `availability not-recorded` is an ERROR naming that fact. An
 * answer nobody asked to record must never be presented as a verified one.
 *
 * # Safety
 * `document`, `service`, `argument`, `answer`, `certificate` and `proof` must be non-null,
 * NUL-terminated C strings; `out_report` must be a writable pointer; `out_error` must be
 * null or writable.
 */
int32_t purrdf_entail_check_proof(const char *document,
                                  const char *service,
                                  const char *argument,
                                  const char *answer,
                                  const char *certificate,
                                  const char *proof,
                                  PurrdfBuffer **out_report,
                                  const char *canonical_search,
                                  const PurrdfCancellation *cancellation,
                                  PurrdfBuffer **out_canonicalization_json,
                                  PurrdfError **out_error);

/**
 * Open a reasoning session over `document`.
 *
 * `step_cap` narrows the per-decision tableau step cap for every question asked through
 * this session, and behaves exactly as in [`purrdf_entail_consistency`]: **0 means the
 * knowledge base's own cap**, not a cap of zero steps, and it can only NARROW.
 * `work_cap` narrows the per-decision WORK cap on the same rule — the cap on the
 * matcher, scan, closure and clone work done INSIDE a round, which a round cap cannot
 * see.
 *
 * On success `*out_reasoner` receives a handle to free with [`purrdf_reasoner_free`].
 *
 * Nothing is reverse-mapped here, so an ontology whose knowledge base cannot be built
 * still opens — and fails on the first question that needs one, with that question's own
 * error. That is deliberate: `profile`, `extract_module`, `justify` and
 * `explain_conclusion` never reason, and `profile` answers for any parseable document.
 *
 * # Safety
 * `document` must be a non-null, NUL-terminated C string; `out_reasoner` must be a
 * writable pointer; `out_error` must be null or writable.
 */
int32_t purrdf_reasoner_open(const char *document,
                             uint32_t step_cap,
                             uint32_t work_cap,
                             PurrdfReasoner **out_reasoner,
                             PurrdfError **out_error);

/**
 * Release a reasoning session. No-op on null.
 *
 * # Safety
 * `reasoner` must be null or a live session handle not already freed.
 */
void purrdf_reasoner_free(PurrdfReasoner *reasoner);

/**
 * Is the knowledge base consistent? See [`purrdf_entail_consistency`].
 *
 * `*out_answer` and `*out_certificate` are exactly what [`purrdf_entail_consistency`] writes
 * for the same document. **Free BOTH with `purrdf_buffer_free`.**
 *
 * # Safety
 * `reasoner` must be a live session handle; `out_answer` and `out_certificate` must be
 * writable pointers; `out_error` must be null or writable.
 */
int32_t purrdf_reasoner_consistency(PurrdfReasoner *reasoner,
                                    PurrdfBuffer **out_answer,
                                    PurrdfBuffer **out_certificate,
                                    const char *canonical_search,
                                    const PurrdfCancellation *cancellation,
                                    PurrdfBuffer **out_canonicalization_json,
                                    PurrdfError **out_error);

/**
 * The entailed subsumption hierarchy. See [`purrdf_entail_classify`].
 *
 * `*out_answer` and `*out_certificate` are exactly what [`purrdf_entail_classify`] writes
 * for the same document. **Free BOTH with `purrdf_buffer_free`.**
 *
 * # Safety
 * `reasoner` must be a live session handle; `out_answer` and `out_certificate` must be
 * writable pointers; `out_error` must be null or writable.
 */
int32_t purrdf_reasoner_classify(PurrdfReasoner *reasoner,
                                 PurrdfBuffer **out_answer,
                                 PurrdfBuffer **out_certificate,
                                 const char *canonical_search,
                                 const PurrdfCancellation *cancellation,
                                 PurrdfBuffer **out_canonicalization_json,
                                 PurrdfError **out_error);

/**
 * The entailed types of the named individuals. See [`purrdf_entail_realize`].
 *
 * `*out_answer` and `*out_certificate` are exactly what [`purrdf_entail_realize`] writes
 * for the same document. **Free BOTH with `purrdf_buffer_free`.**
 *
 * # Safety
 * `reasoner` must be a live session handle; `out_answer` and `out_certificate` must be
 * writable pointers; `out_error` must be null or writable.
 */
int32_t purrdf_reasoner_realize(PurrdfReasoner *reasoner,
                                PurrdfBuffer **out_answer,
                                PurrdfBuffer **out_certificate,
                                const char *canonical_search,
                                const PurrdfCancellation *cancellation,
                                PurrdfBuffer **out_canonicalization_json,
                                PurrdfError **out_error);

/**
 * The individuals entailed to be instances of `class`. See [`purrdf_entail_instances`].
 *
 * `*out_answer` and `*out_certificate` are exactly what [`purrdf_entail_instances`] writes for
 * the same document and `class`. **Free BOTH with `purrdf_buffer_free`.**
 *
 * # Safety
 * `reasoner` must be a live session handle; `class` must be a non-null, NUL-terminated C
 * string; `out_answer` and `out_certificate` must be writable pointers; `out_error` must
 * be null or writable.
 */
int32_t purrdf_reasoner_instances(PurrdfReasoner *reasoner,
                                  const char *class_,
                                  PurrdfBuffer **out_answer,
                                  PurrdfBuffer **out_certificate,
                                  const char *canonical_search,
                                  const PurrdfCancellation *cancellation,
                                  PurrdfBuffer **out_canonicalization_json,
                                  PurrdfError **out_error);

/**
 * Does the ontology entail `axiom`? See [`purrdf_entail_entails`].
 *
 * `*out_answer` and `*out_certificate` are exactly what [`purrdf_entail_entails`] writes for
 * the same document and `axiom`. **Free BOTH with `purrdf_buffer_free`.**
 *
 * # Safety
 * `reasoner` must be a live session handle; `axiom` must be a non-null, NUL-terminated C
 * string; `out_answer` and `out_certificate` must be writable pointers; `out_error` must
 * be null or writable.
 */
int32_t purrdf_reasoner_entails(PurrdfReasoner *reasoner,
                                const char *axiom,
                                PurrdfBuffer **out_answer,
                                PurrdfBuffer **out_certificate,
                                const char *canonical_search,
                                const PurrdfCancellation *cancellation,
                                PurrdfBuffer **out_canonicalization_json,
                                PurrdfError **out_error);

/**
 * A justification for `axiom`. See [`purrdf_entail_justify`].
 *
 * `*out_answer` and `*out_certificate` are exactly what [`purrdf_entail_justify`] writes for
 * the same document and `axiom`. **Free BOTH with `purrdf_buffer_free`.**
 *
 * # Safety
 * `reasoner` must be a live session handle; `axiom` must be a non-null, NUL-terminated C
 * string; `out_answer` and `out_certificate` must be writable pointers; `out_error` must
 * be null or writable.
 */
int32_t purrdf_reasoner_justify(PurrdfReasoner *reasoner,
                                const char *axiom,
                                PurrdfBuffer **out_answer,
                                PurrdfBuffer **out_certificate,
                                const char *canonical_search,
                                const PurrdfCancellation *cancellation,
                                PurrdfBuffer **out_canonicalization_json,
                                PurrdfError **out_error);

/**
 * Which OWL 2 profiles the ontology is provably in. See [`purrdf_entail_profile`].
 *
 * Purely syntactic: never builds a knowledge base, so it answers even for an ontology
 * whose other services would fail. **Free BOTH buffers with `purrdf_buffer_free`.**
 *
 * # Safety
 * As the other session services.
 */
int32_t purrdf_reasoner_profile(const PurrdfReasoner *reasoner,
                                PurrdfBuffer **out_answer,
                                PurrdfBuffer **out_certificate,
                                PurrdfError **out_error);

/**
 * A module for `signature` under `method`. See [`purrdf_entail_extract_module`].
 *
 * **Free BOTH buffers with `purrdf_buffer_free`.**
 *
 * # Safety
 * `reasoner` must be a live session handle; `signature` and `method` must be non-null,
 * NUL-terminated C strings; the out-params must be writable.
 */
int32_t purrdf_reasoner_extract_module(const PurrdfReasoner *reasoner,
                                       const char *signature,
                                       const char *method,
                                       PurrdfBuffer **out_answer,
                                       PurrdfBuffer **out_certificate,
                                       const char *canonical_search,
                                       const PurrdfCancellation *cancellation,
                                       PurrdfBuffer **out_canonicalization_json,
                                       PurrdfError **out_error);

/**
 * Why `conclusion` holds under `regime`. See [`purrdf_entail_explain_conclusion`].
 *
 * **Free BOTH buffers with `purrdf_buffer_free`.**
 *
 * # Safety
 * `reasoner` must be a live session handle; `regime` and `conclusion` must be non-null,
 * NUL-terminated C strings; the out-params must be writable.
 */
int32_t purrdf_reasoner_explain_conclusion(const PurrdfReasoner *reasoner,
                                           const char *regime,
                                           const char *conclusion,
                                           PurrdfBuffer **out_answer,
                                           PurrdfBuffer **out_certificate,
                                           PurrdfError **out_error);

/**
 * Borrow a failed execution's JSON receipt, or null when no execution was attempted.
 *
 * # Safety
 * `error` must be null or a live error handle; the returned text lives with it.
 */
const char *purrdf_error_execution_receipt_json(const PurrdfError *error);

/**
 * Borrow this canonicalization request's receipt JSON, including `[]` if no run
 * started. Null denotes an error from another kind of operation.
 * # Safety
 * `error` must be null or a live error handle. The text lives until that handle is freed.
 */
const char *purrdf_error_canonicalization_json(const PurrdfError *error);

/**
 * Borrow the original native cause's closed fields as JSON.
 * The original native cause and its admission grant remain owned until error_free.
 * Null means no native cause record is available. An inspection failure is
 * reported explicitly by the error status/message and diagnostic, never as success.
 * # Safety
 * `error` must be null or a live error handle. The text lives until that handle is freed.
 */
const char *purrdf_error_native_cause_json(const PurrdfError *error);

/**
 * Return the status code carried by an error, or `Panic` if `err` is null.
 *
 * # Safety
 * `err` must be null or a pointer returned by a libpurrdf entry point and not
 * yet freed.
 */
int32_t purrdf_error_code(const PurrdfError *err);

/**
 * Return the borrowed, NUL-terminated message of an error. Valid until
 * `purrdf_error_free(err)`. Returns null if `err` is null.
 *
 * # Safety
 * Same contract as [`purrdf_error_code`].
 */
const char *purrdf_error_message(const PurrdfError *err);

/**
 * Return a borrowed JSON record of the original RDF diagnostic, including its
 * stable code, optional message identity, typed parameters and logical anchors. Exact integers are decimal strings with type labels.
 * Returns null when the error carries no RDF diagnostic or `err` is null.
 * The pointer remains valid until `purrdf_error_free(err)`.
 *
 * # Safety
 * Same contract as [`purrdf_error_code`].
 */
const char *purrdf_error_presentation_json(const PurrdfError *err);

/**
 * Release an error handle. No-op on null. Idempotent only in the sense that the
 * caller must not pass the same non-null pointer twice.
 *
 * # Safety
 * `err` must be null or a pointer returned by a libpurrdf entry point and not
 * already freed.
 */
void purrdf_error_free(PurrdfError *err);

/**
 * Prepare a strict version-one profile, or the standard profile when null.
 *
 * # Safety
 * `profile` must be null or a live NUL-terminated UTF-8 string. `out_session`
 * and a nonnull `out_error` must be writable. The caller owns the returned handle.
 */
int32_t purrdf_geo_session_create(const char *profile,
                                  PurrdfGeoSession **out_session,
                                  PurrdfError **out_error);

/**
 * Execute a strict version-one request and return the engine's canonical response.
 *
 * A semantic refusal returns its complete response `error` record with status
 * `GEO_ERROR`. An operational refusal returns that status and the original
 * error text while leaving `out_response` null. Free every nonnull response
 * and error handle. No partial result is emitted.
 *
 * # Safety
 * `session` must be a live handle, `request` a live NUL-terminated UTF-8 string,
 * and output pointers writable. Handles may be read concurrently; free requires
 * exclusive ownership after every call has finished.
 */
int32_t purrdf_geo_session_call(const PurrdfGeoSession *session,
                                const char *request,
                                PurrdfBuffer **out_response,
                                PurrdfError **out_error);

/**
 * Release a geographic session; null is a no-op.
 *
 * # Safety
 * `session` must be null or an exclusively owned live handle not already freed.
 */
void purrdf_geo_session_free(PurrdfGeoSession *session);

/**
 * Prepare complete ordered buckets using the session's explicit reference/profile.
 *
 * # Safety
 * `session` must be a live immutable handle and `request` a live UTF-8 C string.
 * `out_index` and nonnull `out_error` must be writable. The output handle is owned.
 */
int32_t purrdf_geo_point_index_create(const PurrdfGeoSession *session,
                                      const char *request,
                                      PurrdfGeoPointIndex **out_index,
                                      PurrdfError **out_error);

/**
 * Execute a strict physical/reported search and return its canonical response.
 * Semantic refusal returns its complete typed response through `out_response`;
 * operational refusal leaves that pointer null and preserves the error cause.
 *
 * # Safety
 * `index` must be a live immutable handle, `request` a live UTF-8 C string and
 * output pointers writable. Read calls may run concurrently; free is exclusive.
 */
int32_t purrdf_geo_point_index_call(const PurrdfGeoPointIndex *index,
                                    const char *request,
                                    PurrdfBuffer **out_response,
                                    PurrdfError **out_error);

/**
 * Free a point index; null is a no-op.
 *
 * # Safety
 * The handle must be null or exclusively owned, live and not previously freed.
 */
void purrdf_geo_point_index_free(PurrdfGeoPointIndex *index);

/**
 * Initialize `*out` as a metered governed call with the default UDF depth limit.
 * Other resource dimensions have no finite caller ceiling.
 *
 * # Safety
 * `out` must be writable.
 */
int32_t purrdf_query_governors_init(PurrdfQueryGovernors *out);

/**
 * Allocate a fresh, uncancelled handle in `*out`.
 *
 * # Safety
 * `out` must be writable.
 */
int32_t purrdf_cancellation_new(PurrdfCancellation **out);

/**
 * Latch `cancellation`. Idempotent and safe to call from another thread.
 *
 * # Safety
 * `cancellation` must be a live handle.
 */
int32_t purrdf_cancellation_cancel(const PurrdfCancellation *cancellation);

/**
 * Write `1` when `cancellation` has latched, otherwise `0`.
 *
 * # Safety
 * `cancellation` must be live and `out` writable.
 */
int32_t purrdf_cancellation_is_cancelled(const PurrdfCancellation *cancellation, uint8_t *out);

/**
 * Release a cancellation handle. No-op on null.
 *
 * # Safety
 * `cancellation` must be null or a live handle not already freed. A handle referenced by
 * an active governed call must remain live until that call returns.
 */
void purrdf_cancellation_free(PurrdfCancellation *cancellation);

/**
 * Branch a single-threaded mutable COW graph off a frozen dataset. `*out_graph`
 * is a caller-owned handle (free with `purrdf_graph_free`); the source dataset
 * is unaffected and may be freed independently. `graph_existence` is an explicit
 * choice: [`PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY`] retains an empty named slot;
 * [`PURRDF_GRAPH_EXISTENCE_IMPLICIT`] withdraws it when its last row is removed.
 * Any other selector returns `PURRDF_STATUS_INVALID_ARGUMENT` without writing
 * `*out_graph`.
 *
 * # Safety
 * `dataset` must be a live handle; `out_graph` must be writable.
 */
int32_t purrdf_graph_from_dataset(const PurrdfDataset *dataset,
                                  int32_t graph_existence,
                                  PurrdfGraph **out_graph);

/**
 * Insert a value-quad into the effective set. `s`/`p`/`o` are required input
 * term views; `g` may be null (default graph). `out_changed` (nullable)
 * receives `1` if the effective set changed, else `0` (an already-present quad
 * is a no-op; inserting a previously-removed base quad un-suppresses it).
 *
 * # Safety
 * `graph` must be a live handle; the view pointers must be valid where
 * non-null; the out-params must be writable.
 */
int32_t purrdf_graph_insert(PurrdfGraph *graph,
                            const PurrdfTermView *s,
                            const PurrdfTermView *p,
                            const PurrdfTermView *o,
                            const PurrdfTermView *g,
                            uint8_t *out_changed,
                            PurrdfError **out_error);

/**
 * Remove a value-quad from the effective set. Removing a delta-added quad drops
 * it; removing a base quad creates a suppression. `out_changed` (nullable)
 * receives `1` if the effective set changed.
 *
 * # Safety
 * Same contract as [`purrdf_graph_insert`].
 */
int32_t purrdf_graph_remove(PurrdfGraph *graph,
                            const PurrdfTermView *s,
                            const PurrdfTermView *p,
                            const PurrdfTermView *o,
                            const PurrdfTermView *g,
                            uint8_t *out_changed,
                            PurrdfError **out_error);

/**
 * Compact the COW delta into a fresh frozen dataset. The graph remains valid
 * (free it separately with `purrdf_graph_free`). `*out_dataset` is a
 * caller-owned handle.
 *
 * # Safety
 * `graph` must be a live handle; `out_dataset` must be writable.
 */
int32_t purrdf_graph_freeze(const PurrdfGraph *graph,
                            PurrdfDataset **out_dataset,
                            PurrdfError **out_error);

/**
 * Release a graph handle. No-op on null.
 *
 * # Safety
 * `graph` must be null or a live graph handle not already freed.
 */
void purrdf_graph_free(PurrdfGraph *graph);

/**
 * Initialize `*out` with the finite limits for hostile input.
 *
 * # Safety
 * `out` must be writable.
 */
int32_t purrdf_gts_read_limits_init(PurrdfGtsReadLimits *out);

/**
 * Read a GTS v1 or v2 container into a fresh frozen dataset without
 * authenticating its signer.
 * Release `*out_dataset` with `purrdf_dataset_free`.
 *
 * This returns the complete RDF 1.2 dataset with native RDF set semantics.
 * Unreadable v2 content or framing fails with diagnostic evidence. Transport
 * metadata and language tag spelling are outside the dataset projection. This
 * is the unauthenticated compatibility entry point; use
 * [`purrdf_from_gts_authenticated_v1`] for caller-pinned trust.
 *
 * # Safety
 * `bytes` must be valid for `len` bytes; the out-params must be writable.
 */
int32_t purrdf_from_gts(const uint8_t *bytes,
                        size_t len,
                        PurrdfDataset **out_dataset,
                        PurrdfError **out_error);

/**
 * Read a GTS v1 container under caller-selected whole-read limits.
 *
 * `limits == NULL` selects finite hostile-input defaults. The legacy
 * [`purrdf_from_gts`] entry point also reads GTS v2 with its finite limits.
 * Zero is a valid inclusive ceiling in every field.
 *
 * # Safety
 * `bytes` must be valid for `len` bytes; non-null `limits` and the out-params
 * must be readable/writable respectively.
 */
int32_t purrdf_from_gts_with_limits(const uint8_t *bytes,
                                    size_t len,
                                    const PurrdfGtsReadLimits *limits,
                                    PurrdfDataset **out_dataset,
                                    PurrdfError **out_error);

/**
 * Authenticate and read a GTS generation 1 or 2 container under contract V1.
 *
 * V1 `signature_policy` must be 1 (every signature and visible segment must
 * authenticate). `expected_head` pins the exact 32-byte final chain state;
 * generation 1 accepts exactly one visible segment because its segments are
 * independently chained.
 * `limits` is required and every ceiling must be finite.
 *
 * # Safety
 * Byte spans and key spans must be readable for their stated lengths; the
 * out-params must be writable and occupy disjoint storage. `keys` must name
 * `key_count` records. Aliased output slots are refused before any output write.
 * That refusal returns `InvalidArgument` without changing any output slot,
 * including `out_error`.
 */
int32_t purrdf_from_gts_authenticated_v1(const uint8_t *bytes,
                                         size_t len,
                                         const PurrdfGtsTrustedKeyV1 *keys,
                                         size_t key_count,
                                         uint32_t signature_policy,
                                         const uint8_t *expected_head,
                                         size_t expected_head_len,
                                         const PurrdfGtsReadLimits *limits,
                                         PurrdfDataset **out_dataset,
                                         PurrdfGtsAuthenticationEvidenceV1 *out_evidence,
                                         PurrdfError **out_error);

/**
 * Certify a public shard set and evaluate a SPARQL evidence request.
 *
 * Supply trusted request JSON and a table of files in request order,
 * publication followed by source for each pair, beginning with the set.
 * The request carries the history, projection, file pins, query, page mode,
 * page parameters, workspace and output ceilings. Successful output is the
 * structured witness JSON, including incomplete coverage and count bounds.
 * Release it with `purrdf_buffer_free`. An invalid request, untrusted file,
 * unsupported query or storage refusal leaves the output unchanged.
 *
 * # Safety
 * Supply aligned initialized inputs readable for their stated lengths,
 * including every nested byte range, throughout this call. Output locations
 * must be writable, disjoint from all input and distinct from one another.
 */
int32_t purrdf_gts_shard_query_v1(const uint8_t *request,
                                  size_t request_len,
                                  const PurrdfGtsShardInputV1 *files,
                                  size_t file_count,
                                  const PurrdfGtsReadLimits *limits,
                                  PurrdfBuffer **out_buffer,
                                  PurrdfError **out_error);

/**
 * Write a frozen dataset to canonical GTS v1 bytes under `profile`
 * (e.g. `"dist"`). The output goes to `*out_buffer` (free with
 * `purrdf_buffer_free`).
 *
 * # Safety
 * `dataset` must be a live handle; `profile` must be a NUL-terminated C string;
 * the out-params must be writable.
 */
int32_t purrdf_to_gts(const PurrdfDataset *dataset,
                      const char *profile,
                      PurrdfBuffer **out_buffer,
                      PurrdfError **out_error);

/**
 * Write a frozen dataset as one committed GTS v2 segment in arrival order.
 * Release the returned `*out_buffer` with `purrdf_buffer_free`.
 *
 * Preserves RDF 1.2 statements, scoped blank identities and empty named graphs.
 * Used composite literals require valid lexical forms and blank-free contents.
 * # Safety
 * `dataset` must be a live handle and the out-params must be writable.
 */
int32_t purrdf_to_gts_v2(const PurrdfDataset *dataset,
                         PurrdfBuffer **out_buffer,
                         PurrdfError **out_error);

/**
 * Release a dataset handle. No-op on null.
 *
 * # Safety
 * `dataset` must be null or a live dataset handle not already freed.
 */
void purrdf_dataset_free(PurrdfDataset *dataset);

/**
 * Write the number of quads in the dataset to `*out`.
 *
 * # Safety
 * `dataset` must be a live handle; `out` must be writable.
 */
int32_t purrdf_dataset_quad_count(const PurrdfDataset *dataset, size_t *out);

/**
 * Write the number of interned terms in the dataset to `*out`.
 *
 * # Safety
 * `dataset` must be a live handle; `out` must be writable.
 */
int32_t purrdf_dataset_term_count(const PurrdfDataset *dataset, size_t *out);

/**
 * Parse `len` bytes of `media_type` (e.g. `"text/turtle"`, `"application/n-quads"`)
 * into a fresh frozen dataset. `base_iri` and `source_name` may be null. On
 * `input_options` is nullable UTF-8 JSON with an explicit byte length. Null requires
 * length zero and retains default parsing. Present options carry either the YAML-LD
 * controls (`yaml_ld`, YAML-LD input only) or a `secure_profile` member that governs
 * every input format, never both. On
 * success `*out_dataset` is a caller-owned handle (free with
 * `purrdf_dataset_free`); on failure `*out_error` is set.
 *
 * # Safety
 * `bytes` must be valid for `len` bytes; the `c_char` pointers must be null or
 * NUL-terminated; `input_options` must be valid for `input_options_len` bytes
 * when non-null; the out-params must be writable.
 */
int32_t purrdf_parse(const uint8_t *bytes,
                     size_t len,
                     const char *media_type,
                     const char *base_iri,
                     const char *source_name,
                     const uint8_t *input_options,
                     size_t input_options_len,
                     PurrdfDataset **out_dataset,
                     PurrdfError **out_error);

/**
 * Project a frozen RDF dataset into a canonical deterministic USTAR carrier.
 *
 * `profile` is a NUL-terminated projection profile name. `config_json` is the
 * mandatory profile-tagged configuration and must be valid for `config_len`
 * bytes. On success, `*out_archive` and `*out_loss_ledger_json` are independent
 * caller-owned buffers released with `purrdf_buffer_free`. The loss ledger is
 * always computed and uses PurRDF's versioned canonical JSON schema.
 * Research-object profiles are `croissant-1.1`, `ro-crate-1.3`,
 * `datacite-4.6`, `dcat-3`, and `frictionless-data-package-1`. The `dcat-rdf`
 * dataset-description view and `void` are also available as write-only profiles.
 *
 * # Safety
 * `dataset` must be a live handle; `profile` must be a valid C string;
 * `config_json` must be readable for `config_len` bytes; the two output pointers
 * must be non-null, distinct, and writable. `out_error` may be null or writable.
 */
int32_t purrdf_project(const PurrdfDataset *dataset,
                       const char *profile,
                       const uint8_t *config_json,
                       size_t config_len,
                       PurrdfBuffer **out_archive,
                       PurrdfBuffer **out_loss_ledger_json,
                       PurrdfError **out_error);

/**
 * Project a frozen RDF dataset and payload-only USTAR into an attached RO-Crate.
 *
 * `assets_archive` is a canonical PurRDF USTAR containing payload members only;
 * metadata and preview names are reserved to the engine. The profile and tagged
 * configuration must select attached `ro-crate-1.3` packaging. Output ownership
 * matches [`purrdf_project`].
 *
 * # Safety
 * `dataset` must be a live handle; `profile` must be a valid C string;
 * `config_json` and `assets_archive` must be readable for their respective lengths;
 * the two output pointers must be non-null, distinct, and writable. `out_error` may
 * be null or writable.
 */
int32_t purrdf_project_with_assets(const PurrdfDataset *dataset,
                                   const char *profile,
                                   const uint8_t *config_json,
                                   size_t config_len,
                                   const uint8_t *assets_archive,
                                   size_t assets_len,
                                   PurrdfBuffer **out_archive,
                                   PurrdfBuffer **out_loss_ledger_json,
                                   PurrdfError **out_error);

/**
 * Lift a canonical USTAR carrier into a fresh frozen RDF dataset.
 *
 * Only the closed bidirectional profiles are accepted; curated CSVW terms, OBO
 * Graphs, and SKOS fail as invalid arguments instead of pretending to round-trip.
 * All five research-object profiles are bidirectional. On success,
 * `*out_dataset` is released with `purrdf_dataset_free` and
 * `*out_loss_ledger_json` with `purrdf_buffer_free`.
 *
 * # Safety
 * `archive` and `config_json` must be readable for their respective lengths;
 * `profile` must be a valid C string; output pointers must be non-null and
 * writable. `out_error` may be null or writable.
 */
int32_t purrdf_lift(const uint8_t *archive,
                    size_t archive_len,
                    const char *profile,
                    const uint8_t *config_json,
                    size_t config_len,
                    PurrdfDataset **out_dataset,
                    PurrdfBuffer **out_loss_ledger_json,
                    PurrdfError **out_error);

/**
 * Set the precision every SPARQL query and UPDATE run over `dataset` forms an
 * `xsd:integer`/`xsd:decimal` quotient at — the `/` operator and `AVG` — on
 * `purrdf_query`, `purrdf_query_json`, `purrdf_query_governed`,
 * `purrdf_query_entailment_governed` and `purrdf_update_governed` alike.
 *
 * `policy` is the one text form every PurRDF surface reads (the command line's
 * `--division`, the WebAssembly `divisionPolicy`, Python's `division=`): `exact`, the
 * exact quotient, leaving a quotient with no finite decimal expansion (`1/3`) unbound
 * as a SPARQL expression error (`err:FOAR0002` in the governed evidence), as division
 * by zero is; `N`, `N` fractional digits truncated toward zero;
 * `N:ROUNDING`, or `exact-or-N[:ROUNDING]`, rounded in direction `ROUNDING` — one of `toward-zero`,
 * `away-from-zero`, `floor`, `ceiling`, `half-even`, `half-away-from-zero`,
 * `half-toward-zero`, `half-ceiling` or `half-floor`. Every handle starts at
 * `exact-or-18:half-even` (exact when terminating, otherwise rounded), and a dataset handle a
 * query returns (a CONSTRUCT/DESCRIBE graph) starts there too.
 *
 * A policy that does not parse fails with `PURRDF_STATUS_INVALID_ARGUMENT` and a
 * message naming the accepted forms, and leaves the policy in force unchanged.
 *
 * # Safety
 * `dataset` must be a live, exclusively borrowed handle: no other call may use it while
 * this one runs, exactly as for `purrdf_update_governed`. `policy` must be a
 * NUL-terminated C string; `out_error` must be null or writable.
 */
int32_t purrdf_dataset_set_division_policy(PurrdfDataset *dataset,
                                           const char *policy,
                                           PurrdfError **out_error);

/**
 * Write the division policy in force on `dataset` to `*out_buffer` (UTF-8, not
 * NUL-terminated; free with `purrdf_buffer_free`), in the canonical text form
 * `purrdf_dataset_set_division_policy` reads: `exact` or `N:ROUNDING`.
 *
 * # Safety
 * `dataset` must be a live handle; `out_buffer` must be writable; `out_error` must be
 * null or writable.
 */
int32_t purrdf_dataset_division_policy(const PurrdfDataset *dataset,
                                       PurrdfBuffer **out_buffer,
                                       PurrdfError **out_error);

/**
 * Bind an execution receipt to the content of the dataset its run read.
 *
 * A query's receipt (`out_receipt`, or `purrdf_error_execution_receipt_json`) carries
 * the run identity only: no query hashes its dataset. This call is the explicit
 * request for the dataset's content identity, which hashes every row of `dataset`
 * on this call, and writes to `*out_receipt` (UTF-8 JSON, not NUL-terminated; free
 * with `purrdf_buffer_free`) the same receipt with `contentIdentity` and
 * `executionIdentity` added. Pass the dataset handle the query ran on: a frozen
 * handle never changes, so binding later is exact.
 *
 * A buffer that is not an execution receipt fails with
 * `PURRDF_STATUS_INVALID_UTF8` or `PURRDF_STATUS_INVALID_ARGUMENT`. A receipt whose
 * run cannot have an execution identity (it never started, or called extension
 * code without a certified implementation identity) fails with
 * `PURRDF_STATUS_QUERY_ERROR`, and nothing is hashed.
 *
 * # Safety
 * `dataset` and `receipt` must be live handles; `out_receipt` must be writable;
 * `out_error` must be null or writable.
 */
int32_t purrdf_execution_receipt_bind(const PurrdfDataset *dataset,
                                      const PurrdfBuffer *receipt,
                                      PurrdfBuffer **out_receipt,
                                      PurrdfError **out_error);

/**
 * Execute a SPARQL query. The result shape is reported in `*out_kind`:
 * `0` = SELECT → `*out_rows` is a `PurrdfRowCursor` (free with
 * `purrdf_rowcursor_free`); `1` = CONSTRUCT/DESCRIBE → `*out_graph` is a
 * `PurrdfDataset` (free with `purrdf_dataset_free`); `2` = ASK → `*out_boolean`
 * is `0`/`1`. Exactly one output is set per kind. `base_iri` may be null. The query runs
 * under the dataset's division policy (`purrdf_dataset_set_division_policy`).
 *
 * `now` supplies an exact `xsd:dateTime` lexical form, including its fractional
 * seconds and timezone. `entropy_seed` supplies an unsigned seed for `RAND`,
 * `UUID` and `STRUUID`; pointed zero is valid. Each null pointer independently
 * requests the native default for this execution. Both inputs are copied before
 * execution; no caller memory is retained by results. Malformed time returns
 * `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 returns `PURRDF_STATUS_INVALID_UTF8`.
 *
 * # Safety
 * `now` must be null or a NUL-terminated UTF-8 C string live for the call.
 * `entropy_seed` must be null or point to a readable, aligned `uint64_t`.
 * `dataset` must be a live handle; `query` must be a NUL-terminated C string;
 * the out-params must be writable.
 */
int32_t purrdf_query(const PurrdfDataset *dataset,
                     const char *query,
                     const char *base_iri,
                     const char *now,
                     const uint64_t *entropy_seed,
                     PurrdfBuffer **out_receipt,
                     int32_t *out_kind,
                     PurrdfRowCursor **out_rows,
                     PurrdfDataset **out_graph,
                     uint8_t *out_boolean,
                     PurrdfError **out_error);

/**
 * [`purrdf_query`] under a caller-selected regular-expression law.
 *
 * `regex_profile` (nullable, NUL-terminated UTF-8) names the dated XPath law that
 * `REGEX`, `REPLACE` and the other pattern built-ins compile and match under:
 * exactly `xpath-2.0-2010-12-14` (XPath F&O 2.0 Second Edition) or
 * `xpath-3.1-2017-03-21` (XPath F&O 3.1), run under the production native limits.
 * NULL is [`purrdf_query`]: the compatibility regular expressions, unchanged. Any
 * other name — an undated `xpath-3.1`, another letter case, the empty string — is
 * `PURRDF_STATUS_INVALID_ARGUMENT`, and the message lists the accepted names.
 *
 * A pattern the selected law does not admit is a SPARQL expression error, exactly as
 * an invalid pattern is under compatibility: a `FILTER` keeps no row for it. A
 * pattern or input the law cannot process within its limits is not: the call fails
 * with `PURRDF_STATUS_REGEX_RESOURCE_ERROR` and returns no result.
 *
 * # Safety
 * As [`purrdf_query`]; `regex_profile` must be null or a NUL-terminated C string
 * live for the call.
 */
int32_t purrdf_query_xpath_regex(const PurrdfDataset *dataset,
                                 const char *query,
                                 const char *base_iri,
                                 const char *regex_profile,
                                 const char *now,
                                 const uint64_t *entropy_seed,
                                 PurrdfBuffer **out_receipt,
                                 int32_t *out_kind,
                                 PurrdfRowCursor **out_rows,
                                 PurrdfDataset **out_graph,
                                 uint8_t *out_boolean,
                                 PurrdfError **out_error);

/**
 * Execute a SPARQL query and serialize the result to the SPARQL 1.1 Query
 * Results JSON format (SELECT and ASK) into `*out_buffer` (UTF-8). A
 * CONSTRUCT/DESCRIBE graph is rendered as N-Quads inside a documented
 * `{"graph": "..."}` envelope. The simple/robust path — no row cursor needed. The
 * query runs under the dataset's division policy (`purrdf_dataset_set_division_policy`).
 *
 * The envelope carries EVERYTHING the result holds: the base quads, the RDF 1.2
 * statement layer (reifier declarations and annotations), and every row's named
 * graph. A `CONSTRUCT { GRAPH <g> { … } }` or a `DESCRIBE` over a TriG dataset is
 * therefore readable through this entry point without loss, and needs no loss
 * out-param, because nothing is dropped. A default-graph-only result is
 * byte-identical to the N-Triples this member used to hold: an N-Quads line with
 * no graph term IS the N-Triples line.
 *
 * This is deliberately the WIDENING answer rather than the refusal
 * `purrdf_core::named_graph` supplies on the QUERY lane — the CLI's `query` and
 * `describe`, the wasm query surface, and Python's query results. Those three
 * refuse because their caller asked a QUESTION whose own text names the graph
 * (`CONSTRUCT { GRAPH <g> { … } }`) and then named a single-graph RDF syntax
 * (`turtle`, `RdfFormat.TURTLE`) to receive the answer in: the two halves of one
 * request contradict, and answering in a syntax that cannot hold the answer would
 * report a partial answer as a complete one. Here the caller names no RDF syntax at
 * all: `{"graph": …}` is PurRDF's own envelope member, not a W3C SPARQL-Results
 * member and not a selectable format. With no request to contradict, MAXIMAL
 * UTILITY makes carrying the graph strictly better than refusing — and refusing
 * would leave this ABI with no JSON path at all for a quad-template CONSTRUCT.
 *
 * `purrdf_serialize` does NOT refuse, and is not a counter-example to any of that:
 * it is the TRANSCODE lane, where the caller hands over a dataset and a target
 * syntax and nothing in the request contradicts anything else in it. It FLATTENS —
 * every graph-scoped row is DROPPED, never folded into the default graph — and
 * charges the whole of that loss to `out_named_graph_rows_dropped`, the same
 * number the CLI's `convert` records as a `named-graph-rows-dropped` ledger entry,
 * wasm's `serializeWithLoss` returns as `namedGraphRowsDropped`, and Python's
 * `dump_with_loss` returns as `named_graph_rows_dropped`. No host refuses on that
 * lane. Two consequences a C caller must plan for: the count out-param is
 * independently nullable, so passing null DECLINES a report this call computes
 * either way; and a dataset whose rows are ALL graph-scoped flattens to a
 * well-formed EMPTY document with status `Ok`, which is the correct rendering of an
 * empty default graph and not an error. Use `purrdf_query` + `purrdf_serialize`
 * when a specific RDF media type is required, and READ
 * `out_named_graph_rows_dropped` when you do: it is the only place that lane says
 * what the media type could not hold.
 *
 * `provenance_prefix`/`provenance_iri` (both nullable, both-or-neither) anchor the
 * additive `purrdf` provenance extension on a SELECT/ASK emission under that
 * `PREFIX`/`IRI`. Null leaves the output pure W3C SRJ, exactly as before these
 * parameters existed; a CONSTRUCT/DESCRIBE result never carries the extension
 * (it is not a SPARQL-results document). Read the extension back with
 * `purrdf_sparql_results::provenance_from_json` under the SAME namespace.
 *
 * `now` supplies an exact `xsd:dateTime` lexical form, including its fractional
 * seconds and timezone. `entropy_seed` supplies an unsigned seed for `RAND`,
 * `UUID` and `STRUUID`; pointed zero is valid. Each null pointer independently
 * requests the native default for this execution. Both inputs are copied before
 * execution; no caller memory is retained by results. Malformed time returns
 * `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 returns `PURRDF_STATUS_INVALID_UTF8`.
 *
 * # Safety
 * `now` must be null or a NUL-terminated UTF-8 C string live for the call.
 * `entropy_seed` must be null or point to a readable, aligned `uint64_t`.
 * `dataset` must be a live handle; `query` must be a NUL-terminated C string;
 * the out-params must be writable. `provenance_prefix`/`provenance_iri`, if non-null,
 * must be NUL-terminated UTF-8 C strings live for the call.
 */
int32_t purrdf_query_json(const PurrdfDataset *dataset,
                          const char *query,
                          const char *base_iri,
                          const char *provenance_prefix,
                          const char *provenance_iri,
                          const char *now,
                          const uint64_t *entropy_seed,
                          PurrdfBuffer **out_receipt,
                          PurrdfBuffer **out_buffer,
                          PurrdfError **out_error);

/**
 * [`purrdf_query_json`] under a caller-selected regular-expression law.
 *
 * `regex_profile` is [`purrdf_query_xpath_regex`]'s: NULL is [`purrdf_query_json`]
 * unchanged, `xpath-2.0-2010-12-14` or `xpath-3.1-2017-03-21` selects that dated
 * XPath law, any other name is `PURRDF_STATUS_INVALID_ARGUMENT`, and a law's
 * resource refusal is `PURRDF_STATUS_REGEX_RESOURCE_ERROR` with no buffer written.
 *
 * # Safety
 * As [`purrdf_query_json`]; `regex_profile` must be null or a NUL-terminated C
 * string live for the call.
 */
int32_t purrdf_query_json_xpath_regex(const PurrdfDataset *dataset,
                                      const char *query,
                                      const char *base_iri,
                                      const char *provenance_prefix,
                                      const char *provenance_iri,
                                      const char *regex_profile,
                                      const char *now,
                                      const uint64_t *entropy_seed,
                                      PurrdfBuffer **out_receipt,
                                      PurrdfBuffer **out_buffer,
                                      PurrdfError **out_error);

/**
 * Execute a SPARQL query under caller-supplied governors.
 *
 * `*out_outcome` is a [`PurrdfQueryOutcomeKind`]. A complete outcome writes the ordinary
 * typed result and `partial.kind == NONE`. An exhausted outcome is still status `OK`:
 * `*out_evidence` names the trip, and `*out_partial` says whether the typed result is a
 * certain lower bound, an at-most upper bound, or withheld (`UNKNOWN`, `out_kind == -1`).
 * Result kinds retain `purrdf_query`'s `0` solutions / `1` graph / `2` boolean values.
 * The query runs under the dataset's division policy
 * (`purrdf_dataset_set_division_policy`); a numeric expression error it absorbs into an
 * unbound value is counted in the evidence's `expression_errors`.
 *
 * `aggregate_namespace` (nullable) registers purrdf's first-party statistical aggregate
 * set under that IRI namespace, so the query text can call
 * `AGG(<{NAMESPACE}NAME>, args…)` for `MEDIAN`/`PERCENTILE`/`STDDEV`/`STDDEV_POP`/
 * `VARIANCE`/`VAR_POP`/`MODE`/`FIRST`/`LAST`/`TOPK`. Null leaves every one of the ten
 * names an ordinary unregistered custom-aggregate IRI, exactly as before this parameter
 * existed.
 *
 * `now` supplies an exact `xsd:dateTime` lexical form, including its fractional
 * seconds and timezone. `entropy_seed` supplies an unsigned seed for `RAND`,
 * `UUID` and `STRUUID`; pointed zero is valid. Each null pointer independently
 * requests the native default for this execution. Both inputs are copied before
 * execution; no caller memory is retained by results. Malformed time returns
 * `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 returns `PURRDF_STATUS_INVALID_UTF8`.
 *
 * # Safety
 * `now` must be null or a NUL-terminated UTF-8 C string live for the call.
 * `entropy_seed` must be null or point to a readable, aligned `uint64_t`.
 * `dataset`, `query`, and `governors` must remain live for the call. `out_outcome`,
 * `out_kind`, `out_evidence`, and `out_partial` must be writable. The shape-specific
 * result pointer must be writable when that shape is returned. Any enabled cancellation
 * handle must remain live until the call returns. `aggregate_namespace`, if non-null,
 * must be a NUL-terminated UTF-8 C string live for the call.
 */
int32_t purrdf_query_governed(const PurrdfDataset *dataset,
                              const char *query,
                              const char *base_iri,
                              const char *aggregate_namespace,
                              const PurrdfQueryGovernors *governors,
                              const char *now,
                              const uint64_t *entropy_seed,
                              PurrdfBuffer **out_receipt,
                              int32_t *out_outcome,
                              int32_t *out_kind,
                              PurrdfRowCursor **out_rows,
                              PurrdfDataset **out_graph,
                              uint8_t *out_boolean,
                              PurrdfGovernorEvidence *out_evidence,
                              PurrdfPartialCertificate *out_partial,
                              PurrdfError **out_error);

/**
 * [`purrdf_query_governed`] under a caller-selected regular-expression law.
 *
 * `regex_profile` is [`purrdf_query_xpath_regex`]'s: NULL is
 * [`purrdf_query_governed`] unchanged, `xpath-2.0-2010-12-14` or
 * `xpath-3.1-2017-03-21` selects that dated XPath law, and any other name is
 * `PURRDF_STATUS_INVALID_ARGUMENT`. The law's own limits are independent of
 * `governors`: a governor trip is still status `OK` with its certificate, while a
 * law's resource refusal is `PURRDF_STATUS_REGEX_RESOURCE_ERROR` and leaves the
 * result kind `-1`.
 *
 * # Safety
 * As [`purrdf_query_governed`]; `regex_profile` must be null or a NUL-terminated C
 * string live for the call.
 */
int32_t purrdf_query_governed_xpath_regex(const PurrdfDataset *dataset,
                                          const char *query,
                                          const char *base_iri,
                                          const char *aggregate_namespace,
                                          const char *regex_profile,
                                          const PurrdfQueryGovernors *governors,
                                          const char *now,
                                          const uint64_t *entropy_seed,
                                          PurrdfBuffer **out_receipt,
                                          int32_t *out_outcome,
                                          int32_t *out_kind,
                                          PurrdfRowCursor **out_rows,
                                          PurrdfDataset **out_graph,
                                          uint8_t *out_boolean,
                                          PurrdfGovernorEvidence *out_evidence,
                                          PurrdfPartialCertificate *out_partial,
                                          PurrdfError **out_error);

/**
 * Execute SPARQL over an explicitly named entailment closure under governors.
 *
 * `regime` uses the shared spellings (`simple`, `rdf`, `rdfs`, `owl-rl`,
 * `owl-direct`, `rif`, `d`). `program` must be empty except for `rif`, where it is the
 * required RIF-in-XML document. On `COMPLETE` or `QUERY_BUDGET_EXHAUSTED`,
 * `*out_report` owns a byte-stable reasoning report (free with `purrdf_buffer_free`) and
 * the ordinary result/partial carriers describe phase two. On `CLOSURE_STOPPED`, no
 * query ran: result kind is `-1`, report is null, and `closure_trip` names the stop.
 * The query over the closure runs under `dataset`'s division policy
 * (`purrdf_dataset_set_division_policy`).
 *
 * `aggregate_namespace` (nullable) behaves exactly as on [`purrdf_query_governed`]:
 * it registers purrdf's first-party statistical aggregate set under that IRI namespace
 * for the closure query's PARSE and its evaluation, so `AGG(<{NAMESPACE}NAME>, args…)`
 * reaches the entailment-aware lane exactly as it reaches the ordinary one. Null leaves
 * every one of the ten names an ordinary unregistered custom-aggregate IRI.
 *
 * `import_iris`, `import_documents`, `import_count`, `premise_iris` and
 * `premise_iri_count` are `purrdf_entail_certain_answers`'s, and apply to `dataset`: OWL 2
 * defines an ontology's imports closure to BE the ontology, so the closure the query runs
 * over is materialized over the dataset merged with every N-Quads document the table
 * supplies, and the report then states `ontology-import-resolved`. An `owl:imports` the
 * table does not resolve, and the dataset does not already hold, fails the call naming it
 * — never a closure of a smaller premise — and so does a table entry the closure never
 * reaches. `import_count == 0` and `premise_iri_count == 0`, with NULL arrays, is the
 * ordinary "imports nothing" case.
 *
 * `max_stored_facts` and `max_join_steps` are the closure's evaluation limits, exactly as
 * `purrdf_entail_materialize_to_nquads` takes them, for the `rdf`, `rdfs`, `owl-rl` and `d`
 * regimes: each may be NULL for the target's default or point at an exact limit. A closure
 * past one fails the call naming the limit, the numbers and this function's parameter
 * (`purrdf_query_entailment_governed's max_stored_facts`, …); the query governors price the
 * evaluation over the closure and never become a limit on it.
 *
 * `now` supplies an exact `xsd:dateTime` lexical form, including its fractional
 * seconds and timezone. `entropy_seed` supplies an unsigned seed for `RAND`,
 * `UUID` and `STRUUID`; pointed zero is valid. Each null pointer independently
 * requests the native default for this execution. Both inputs are copied before
 * execution; no caller memory is retained by results. Malformed time returns
 * `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 returns `PURRDF_STATUS_INVALID_UTF8`.
 *
 * # Safety
 * `now` must be null or a NUL-terminated UTF-8 C string live for the call.
 * `entropy_seed` must be null or point to a readable, aligned `uint64_t`.
 * All input strings and handles must remain live for the synchronous call. Required
 * out-pointers must be writable; any enabled cancellation handle must remain live until
 * return. Shape-specific result pointers are required when that shape is returned.
 * `aggregate_namespace`, if non-null, must be a NUL-terminated UTF-8 C string live for
 * the call. When `import_count` is non-zero, `import_iris` and `import_documents` must
 * each address at least `import_count` non-null, NUL-terminated C strings; when
 * `premise_iri_count` is non-zero, `premise_iris` must address that many.
 * `max_stored_facts`, `max_join_steps` and `max_term_arena_bytes` must each be null or readable.
 */
int32_t purrdf_query_entailment_governed(const PurrdfDataset *dataset,
                                         const char *query,
                                         const char *base_iri,
                                         const char *regime,
                                         const char *program,
                                         const char *const *import_iris,
                                         const char *const *import_documents,
                                         size_t import_count,
                                         const char *const *premise_iris,
                                         size_t premise_iri_count,
                                         const uint64_t *max_stored_facts,
                                         const uint64_t *max_join_steps,
                                         const uint64_t *max_term_arena_bytes,
                                         const char *aggregate_namespace,
                                         const PurrdfQueryGovernors *governors,
                                         const char *now,
                                         const uint64_t *entropy_seed,
                                         PurrdfBuffer **out_receipt,
                                         int32_t *out_outcome,
                                         int32_t *out_kind,
                                         PurrdfRowCursor **out_rows,
                                         PurrdfDataset **out_graph,
                                         uint8_t *out_boolean,
                                         PurrdfGovernedEntailmentEvidence *out_evidence,
                                         PurrdfPartialCertificate *out_partial,
                                         PurrdfBuffer **out_report,
                                         PurrdfError **out_error);

/**
 * [`purrdf_query_entailment_governed`] under a caller-selected regular-expression law.
 *
 * `regex_profile` is [`purrdf_query_xpath_regex`]'s and governs the query phase over
 * the closure: NULL is [`purrdf_query_entailment_governed`] unchanged,
 * `xpath-2.0-2010-12-14` or `xpath-3.1-2017-03-21` selects that dated XPath law, and
 * any other name is `PURRDF_STATUS_INVALID_ARGUMENT`. A law's resource refusal is
 * `PURRDF_STATUS_REGEX_RESOURCE_ERROR`, with no result and no report.
 *
 * # Safety
 * As [`purrdf_query_entailment_governed`]; `regex_profile` must be null or a
 * NUL-terminated C string live for the call.
 */
int32_t purrdf_query_entailment_governed_xpath_regex(const PurrdfDataset *dataset,
                                                     const char *query,
                                                     const char *base_iri,
                                                     const char *regime,
                                                     const char *program,
                                                     const char *const *import_iris,
                                                     const char *const *import_documents,
                                                     size_t import_count,
                                                     const char *const *premise_iris,
                                                     size_t premise_iri_count,
                                                     const uint64_t *max_stored_facts,
                                                     const uint64_t *max_join_steps,
                                                     const uint64_t *max_term_arena_bytes,
                                                     const char *aggregate_namespace,
                                                     const char *regex_profile,
                                                     const PurrdfQueryGovernors *governors,
                                                     const char *now,
                                                     const uint64_t *entropy_seed,
                                                     PurrdfBuffer **out_receipt,
                                                     int32_t *out_outcome,
                                                     int32_t *out_kind,
                                                     PurrdfRowCursor **out_rows,
                                                     PurrdfDataset **out_graph,
                                                     uint8_t *out_boolean,
                                                     PurrdfGovernedEntailmentEvidence *out_evidence,
                                                     PurrdfPartialCertificate *out_partial,
                                                     PurrdfBuffer **out_report,
                                                     PurrdfError **out_error);

/**
 * Apply one SPARQL UPDATE request under caller-supplied governors and an explicit
 * named-graph lifetime. `graph_existence` is
 * [`PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY`](crate::graph::PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY)
 * or [`PURRDF_GRAPH_EXISTENCE_IMPLICIT`](crate::graph::PURRDF_GRAPH_EXISTENCE_IMPLICIT).
 * The former preserves empty slots through CLEAR and last-row deletion until DROP;
 * the latter opts out and ties graph lifetime to physical rows. Any other value
 * is `PURRDF_STATUS_INVALID_ARGUMENT` before reading the request or publishing
 * a dataset, outcome or evidence.
 *
 * `*out_outcome` is a [`PurrdfUpdateOutcomeKind`]. On `APPLIED`, the dataset handle now
 * owns the new frozen snapshot. On `BUDGET_EXHAUSTED`, the handle retains the exact same
 * `Arc` and no mutation applied. Both outcomes return status `OK` plus evidence. An
 * enabled `MAX_ANSWERS` flag is invalid because UPDATE has no answer sequence. The request
 * runs under the dataset's division policy (`purrdf_dataset_set_division_policy`).
 *
 * `aggregate_namespace` (nullable) behaves exactly as on [`purrdf_query_governed`],
 * reachable from a `DELETE`/`INSERT … WHERE` clause through a nested
 * `SELECT … GROUP BY` — the only place SPARQL UPDATE's grammar admits an aggregate.
 *
 * `now` and `entropy_seed` are independently nullable: NULL selects a fresh native
 * default for this request, while a pointed zero supplies seed zero. Time uses the
 * exact native `xsd:dateTime` lexical form, retaining fractional seconds and timezone.
 * Supplied coordinates give the request one fixed time and one progressing random
 * stream across its operations. Omitted coordinates preserve native defaults. Inputs
 * are owned before execution; inserted values retain no caller memory.
 * Invalid time is `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 is
 * `PURRDF_STATUS_INVALID_UTF8`. A refusal leaves the dataset, outcome and evidence
 * unchanged, including when the request would otherwise mutate it.
 *
 * # Safety
 * `dataset` must be a live, exclusively borrowed handle; `request` a NUL-terminated C
 * string; `governors` live for the call; and both output pointers writable. Any enabled
 * cancellation handle must remain live until the call returns. `aggregate_namespace`, if
 * non-null, must be a NUL-terminated UTF-8 C string live for the call. `now` must be
 * null or a NUL-terminated C string live for the call; `entropy_seed` must be null
 * or point to a readable, aligned `uint64_t` live for the call.
 */
int32_t purrdf_update_governed(PurrdfDataset *dataset,
                               const char *request,
                               const char *base_iri,
                               const char *aggregate_namespace,
                               int32_t graph_existence,
                               const PurrdfQueryGovernors *governors,
                               const char *now,
                               const uint64_t *entropy_seed,
                               PurrdfBuffer **out_receipt,
                               int32_t *out_outcome,
                               PurrdfGovernorEvidence *out_evidence,
                               PurrdfError **out_error);

/**
 * [`purrdf_update_governed`] under a caller-selected regular-expression law.
 *
 * `regex_profile` is [`purrdf_query_xpath_regex`]'s and governs every pattern
 * built-in the request's `WHERE` clauses and templates evaluate: NULL is
 * [`purrdf_update_governed`] unchanged, `xpath-2.0-2010-12-14` or
 * `xpath-3.1-2017-03-21` selects that dated XPath law, and any other name is
 * `PURRDF_STATUS_INVALID_ARGUMENT`. A law's resource refusal is
 * `PURRDF_STATUS_REGEX_RESOURCE_ERROR`, and the dataset handle keeps its snapshot:
 * no mutation applies.
 *
 * # Safety
 * As [`purrdf_update_governed`]; `regex_profile` must be null or a NUL-terminated C
 * string live for the call.
 */
int32_t purrdf_update_governed_xpath_regex(PurrdfDataset *dataset,
                                           const char *request,
                                           const char *base_iri,
                                           const char *aggregate_namespace,
                                           const char *regex_profile,
                                           int32_t graph_existence,
                                           const PurrdfQueryGovernors *governors,
                                           const char *now,
                                           const uint64_t *entropy_seed,
                                           PurrdfBuffer **out_receipt,
                                           int32_t *out_outcome,
                                           PurrdfGovernorEvidence *out_evidence,
                                           PurrdfError **out_error);

/**
 * [`purrdf_query_xpath_regex`] with an explicit immutable geographic session.
 * A null session selects standard `CRS84`; `regex_profile` retains the original
 * dated-law selector, so both selections reach the same native query path.
 *
 * # Safety
 * As [`purrdf_query_xpath_regex`]. A nonnull `geo` must remain live and immutable
 * for the entire call, including result preparation and execution.
 */
int32_t purrdf_query_with_geo(const PurrdfGeoSession *geo,
                              const PurrdfDataset *dataset,
                              const char *query,
                              const char *base_iri,
                              const char *regex_profile,
                              const char *now,
                              const uint64_t *entropy_seed,
                              PurrdfBuffer **out_receipt,
                              int32_t *out_kind,
                              PurrdfRowCursor **out_rows,
                              PurrdfDataset **out_graph,
                              uint8_t *out_boolean,
                              PurrdfError **out_error);

/**
 * [`purrdf_query_json_xpath_regex`] with an explicit immutable geographic session.
 * A null session selects standard `CRS84`; `regex_profile` retains the original
 * dated-law selector, so both selections reach the same native query path.
 *
 * # Safety
 * As [`purrdf_query_json_xpath_regex`]. A nonnull `geo` must remain live and immutable
 * for the entire call, including result preparation and execution.
 */
int32_t purrdf_query_json_with_geo(const PurrdfGeoSession *geo,
                                   const PurrdfDataset *dataset,
                                   const char *query,
                                   const char *base_iri,
                                   const char *provenance_prefix,
                                   const char *provenance_iri,
                                   const char *regex_profile,
                                   const char *now,
                                   const uint64_t *entropy_seed,
                                   PurrdfBuffer **out_receipt,
                                   PurrdfBuffer **out_buffer,
                                   PurrdfError **out_error);

/**
 * [`purrdf_query_governed_xpath_regex`] with an explicit immutable geographic session.
 * A null session selects standard `CRS84`; `regex_profile` retains the original
 * dated-law selector, so both selections reach the same native query path.
 *
 * # Safety
 * As [`purrdf_query_governed_xpath_regex`]. A nonnull `geo` must remain live and immutable
 * for the entire call, including result preparation and execution.
 */
int32_t purrdf_query_governed_with_geo(const PurrdfGeoSession *geo,
                                       const PurrdfDataset *dataset,
                                       const char *query,
                                       const char *base_iri,
                                       const char *aggregate_namespace,
                                       const char *regex_profile,
                                       const PurrdfQueryGovernors *governors,
                                       const char *now,
                                       const uint64_t *entropy_seed,
                                       PurrdfBuffer **out_receipt,
                                       int32_t *out_outcome,
                                       int32_t *out_kind,
                                       PurrdfRowCursor **out_rows,
                                       PurrdfDataset **out_graph,
                                       uint8_t *out_boolean,
                                       PurrdfGovernorEvidence *out_evidence,
                                       PurrdfPartialCertificate *out_partial,
                                       PurrdfError **out_error);

/**
 * [`purrdf_query_entailment_governed_xpath_regex`] with an explicit immutable geographic session.
 * A null session selects standard `CRS84`; `regex_profile` retains the original
 * dated-law selector, so both selections reach the same native query path.
 *
 * # Safety
 * As [`purrdf_query_entailment_governed_xpath_regex`]. A nonnull `geo` must remain live and immutable
 * for the entire call, including result preparation and execution.
 */
int32_t purrdf_query_entailment_governed_with_geo(const PurrdfGeoSession *geo,
                                                  const PurrdfDataset *dataset,
                                                  const char *query,
                                                  const char *base_iri,
                                                  const char *regime,
                                                  const char *program,
                                                  const char *const *import_iris,
                                                  const char *const *import_documents,
                                                  size_t import_count,
                                                  const char *const *premise_iris,
                                                  size_t premise_iri_count,
                                                  const uint64_t *max_stored_facts,
                                                  const uint64_t *max_join_steps,
                                                  const uint64_t *max_term_arena_bytes,
                                                  const char *aggregate_namespace,
                                                  const char *regex_profile,
                                                  const PurrdfQueryGovernors *governors,
                                                  const char *now,
                                                  const uint64_t *entropy_seed,
                                                  PurrdfBuffer **out_receipt,
                                                  int32_t *out_outcome,
                                                  int32_t *out_kind,
                                                  PurrdfRowCursor **out_rows,
                                                  PurrdfDataset **out_graph,
                                                  uint8_t *out_boolean,
                                                  PurrdfGovernedEntailmentEvidence *out_evidence,
                                                  PurrdfPartialCertificate *out_partial,
                                                  PurrdfBuffer **out_report,
                                                  PurrdfError **out_error);

/**
 * [`purrdf_update_governed_xpath_regex`] with an explicit immutable geographic session.
 * A null session selects standard `CRS84`; `regex_profile` retains the original
 * dated-law selector, so both selections reach the same native query path.
 *
 * # Safety
 * As [`purrdf_update_governed_xpath_regex`]. A nonnull `geo` must remain live and immutable
 * for the entire call, including result preparation and execution.
 */
int32_t purrdf_update_governed_with_geo(const PurrdfGeoSession *geo,
                                        PurrdfDataset *dataset,
                                        const char *request,
                                        const char *base_iri,
                                        const char *aggregate_namespace,
                                        const char *regex_profile,
                                        int32_t graph_existence,
                                        const PurrdfQueryGovernors *governors,
                                        const char *now,
                                        const uint64_t *entropy_seed,
                                        PurrdfBuffer **out_receipt,
                                        int32_t *out_outcome,
                                        PurrdfGovernorEvidence *out_evidence,
                                        PurrdfError **out_error);

/**
 * Write the number of result variables (columns) to `*out`.
 *
 * # Safety
 * `rc` must be a live row cursor; `out` must be writable.
 */
int32_t purrdf_rowcursor_variable_count(const PurrdfRowCursor *rc, size_t *out);

/**
 * Write a borrowed, NUL-terminated variable name for column `i` to `*out`.
 * Valid until `purrdf_rowcursor_free`. `InvalidArgument` if `i` is out of range.
 *
 * # Safety
 * `rc` must be a live row cursor; `out` must be writable.
 */
int32_t purrdf_rowcursor_variable_name(const PurrdfRowCursor *rc, size_t i, const char **out);

/**
 * Advance to the next solution row. Returns `PurrdfStatus::CursorExhausted`
 * (a non-error terminal signal, `> 0`) when no rows remain.
 *
 * # Safety
 * `rc` must be a live row cursor.
 */
int32_t purrdf_rowcursor_next(PurrdfRowCursor *rc);

/**
 * Read the term in `column` of the CURRENT row. `out_bound` receives `0` when
 * the variable is UNBOUND in this row (the view is then a zeroed placeholder),
 * else `1`. The view's `PurrdfStr` pointers are valid until the next
 * `purrdf_rowcursor_next` or `purrdf_rowcursor_free`. `InvalidArgument` if no
 * row is current (call `_next` first) or `column` is out of range.
 *
 * # Safety
 * `rc` must be a live row cursor; the out-params must be writable.
 */
int32_t purrdf_rowcursor_term(const PurrdfRowCursor *rc,
                              size_t column,
                              PurrdfTermView *out_view,
                              uint8_t *out_bound);

/**
 * Release a row cursor handle. No-op on null.
 *
 * # Safety
 * `rc` must be null or a live row cursor not already freed.
 */
void purrdf_rowcursor_free(PurrdfRowCursor *rc);

/**
 * Write every secure profile at its defaults, as one JSON array, to `*out_buffer`.
 * Release the buffer with `purrdf_buffer_free`.
 *
 * # Safety
 * `out_buffer` must be a writable pointer; `out_error` must be null or writable.
 */
int32_t purrdf_secure_profiles(PurrdfBuffer **out_buffer, PurrdfError **out_error);

/**
 * Select the profile `id` at `version`, apply `request` (null, or a NUL-terminated JSON
 * object of budget names to lowered values) and write the admitted profile as a JSON
 * object to `*out_buffer`. A budget may be lowered and never raised.
 *
 * Returns `PURRDF_STATUS_INVALID_ARGUMENT` for an unknown identifier or version, an
 * unknown budget, a budget above its ceiling and a malformed request. Release the buffer
 * with `purrdf_buffer_free` and the error with `purrdf_error_free`.
 *
 * # Safety
 * `id` must be a NUL-terminated C string; `request` must be null or a NUL-terminated C
 * string; `out_buffer` must be a writable pointer; `out_error` must be null or writable.
 */
int32_t purrdf_secure_profile_admit(const char *id,
                                    uint32_t version,
                                    const char *request,
                                    PurrdfBuffer **out_buffer,
                                    PurrdfError **out_error);

/**
 * Compile a reusable context from a versioned JSON-LD options document.
 *
 * # Safety
 * `options_json` must point to `options_len` readable bytes; the output pointers
 * must be writable. On success, free `*out_context` with
 * `purrdf_jsonld_context_free`.
 */
int32_t purrdf_jsonld_context_compile(const uint8_t *options_json,
                                      size_t options_len,
                                      PurrdfJsonLdContext **out_context,
                                      PurrdfError **out_error);

/**
 * Release a compiled JSON-LD context handle. No-op on null.
 *
 * # Safety
 * `context` must be null or a live handle not already freed.
 */
void purrdf_jsonld_context_free(PurrdfJsonLdContext *context);

/**
 * Serialize JSON-LD or YAML-LD with exactly one versioned options document or
 * reusable compiled context. `yaml_schema_url` may be null and overrides the
 * options document for YAML-LD when supplied.
 *
 * # `base_iri` — the EGRESS base, in the same slot and with the same contract it has on
 * `purrdf_serialize`
 *
 * `base_iri` is the document base the output is *written under*, sits immediately after
 * `media_type` exactly as it does on `purrdf_serialize`, and may be null. It is not
 * advisory and it is not discarded:
 *
 * - **JSON-LD and YAML-LD express a base, so they emit it and relativize against it.**
 *   Both carry `emits_base` in the format registry: serializing under
 *   `"http://example.org/dir/"` writes `"@base": "http://example.org/dir/"` into the
 *   emitted `@context` (`'@base': …` for YAML-LD) and spells
 *   `http://example.org/dir/a` as `a`. A caller context composes with it rather than
 *   being dropped — the base joins as a later context member, which is JSON-LD 1.1's own
 *   composition.
 * - **A context that already declares `@base` keeps it.** The document's own base wins
 *   over the caller-supplied one, matching the precedence the parse leg applies to an
 *   in-document `@context.@base`.
 * - **A malformed base is a hard failure.** A `base_iri` that is not an absolute IRI
 *   returns `PURRDF_STATUS_SERIALIZE_ERROR` carrying the shared `iri-*` diagnostic code,
 *   rather than being absorbed into plausible-looking output.
 * - **Null means absolute output**, not "guess a base": PurRDF never invents a retrieval
 *   IRI a C host did not supply.
 *
 * This parameter exists so a C host is not the one surface that can express an egress
 * base for Turtle but not for the JSON-LD family. There is no base-less variant of this
 * entry point.
 *
 * # Safety
 * `dataset` and `media_type` must be live/non-null. If `options_json` is not
 * null it points to `options_len` readable bytes and `context` must be null; if
 * `options_json` is null, `options_len` must be zero and `context` must be live.
 * `base_iri` must be null or a NUL-terminated C string. Output pointers must be writable.
 */
int32_t purrdf_serialize_jsonld_configured(const PurrdfDataset *dataset,
                                           const char *media_type,
                                           const char *base_iri,
                                           const uint8_t *options_json,
                                           size_t options_len,
                                           const PurrdfJsonLdContext *context,
                                           const char *yaml_schema_url,
                                           PurrdfBuffer **out_buffer,
                                           PurrdfError **out_error);

/**
 * Serialize the frozen dataset to `media_type` (e.g. `"text/turtle"`,
 * `"application/n-quads"`). `base_iri` may be null. The output bytes go to
 * `*out_buffer` (free with `purrdf_buffer_free`).
 *
 * The three count out-params are the WHOLE realized loss of this call, partitioned by
 * CAUSE so their sum is the total and no row is charged twice. Each is independently
 * nullable: pass null for a count you do not want, exactly as before.
 *
 * * `out_statement_rows_dropped` — RDF-1.2 statement-layer rows (reifier bindings +
 *   annotation triples) dropped because the target format cannot represent quoted
 *   triples (`0` for star-capable formats).
 * * `out_directional_literals_dropped` — object literals whose RDF-1.2 base direction
 *   the target has no surface for (TriX / HexTuples keep the language tag but cannot
 *   carry `--ltr` / `--rtl`); `0` for every direction-capable format.
 * * `out_named_graph_rows_dropped` — rows the single-graph flattening dropped because
 *   the target has no named-graph construct: base quads asserted in a named graph plus
 *   the statement-layer rows scoped to one. `0` for every dataset-capable format
 *   (TriG, N-Quads, TriX, HexTuples, JSON-LD, YAML-LD). The rows are DROPPED, not
 *   folded into the default graph.
 *
 * Why all three rather than the statement count alone: the counts partition the loss,
 * so a caller reading only one of them cannot tell "nothing was lost" from "the loss
 * was charged to a cause I am not reading". A star-capable single-graph target
 * (Turtle, N-Triples) reports `out_statement_rows_dropped == 0` while discarding every
 * named graph it was handed, and a direction-carrying star-incapable target reports
 * nothing about a dropped base direction — each silent unless its own count is read.
 *
 *
 * # `base_iri` — the EGRESS base, read rather than accepted-and-dropped
 *
 * `base_iri` is the document base the output is *written under*, and may be
 * null. It is not advisory and it is not discarded:
 *
 * - **A syntax that can express a base emits it and relativizes against it.**
 *   Serializing to `"text/turtle"` or `"application/trig"` under
 *   `"http://example.org/dir/"` writes a leading `@base <http://example.org/dir/> .`
 *   and spells `http://example.org/dir/a` as `<a>`.
 * - **A syntax that cannot express one emits absolute IRIs.** N-Triples,
 *   N-Quads, TriX and HexTuples admit no relative IRI by grammar, so passing a
 *   base changes nothing in their bytes. That is the only output those grammars
 *   admit — decided once from the format registry, not swallowed per codec.
 * - **A malformed base is a hard failure, for every format.** A `base_iri` that
 *   is not an absolute IRI returns `PURRDF_STATUS_SERIALIZE_ERROR` with the
 *   shared `iri-*` diagnostic code, even for a format that would not have
 *   applied it. The caller is told their base is wrong instead of having the
 *   mistake absorbed into plausible-looking output.
 * - **Null means absolute output**, not "guess a base": PurRDF never invents a
 *   retrieval IRI a C host did not supply.
 *
 * # This lane FLATTENS and COUNTS; it never refuses
 *
 * `purrdf_core::named_graph`'s refusal belongs to the QUERY lane (the CLI's `query`
 * and `describe`, the wasm query surface, Python's query results), where the caller's
 * own query text names a graph and the caller then names a single-graph syntax to
 * receive it in — two halves of one request that contradict. A transcode names only a
 * dataset and a target syntax, so there is nothing to contradict: "this dataset's
 * default graph, as Turtle" is a legitimate request, and no host's transcode lane
 * refuses it
 * (`purrdf convert --to turtle` writes it and records a `named-graph-rows-dropped`
 * ledger entry; wasm's `serializeWithLoss` and Python's `dump_with_loss` return the
 * same three numbers this call writes).
 *
 * The degenerate case follows and is NOT an error: a dataset whose every row is
 * graph-scoped serializes to a single-graph syntax as a well-formed EMPTY document
 * with status `Ok`, the whole of the loss in `out_named_graph_rows_dropped`. That is
 * the correct rendering of an empty default graph. Passing null for a count declines a
 * report this call computes either way — it does not suppress one — so a caller that
 * passes null for all three has asked for the document alone and gets exactly that,
 * empty included. Read `out_named_graph_rows_dropped` if the difference matters.
 *
 * # Safety
 * `dataset` must be a live handle; the `c_char` pointers must be null or
 * NUL-terminated; the out-params must be null or writable.
 */
int32_t purrdf_serialize(const PurrdfDataset *dataset,
                         const char *media_type,
                         const char *base_iri,
                         PurrdfBuffer **out_buffer,
                         size_t *out_statement_rows_dropped,
                         size_t *out_directional_literals_dropped,
                         size_t *out_named_graph_rows_dropped,
                         PurrdfError **out_error);

/**
 * Write to `*out_count` how many declared named graphs a whole-dataset
 * serialization of `dataset` to `media_type` drops: graphs the dataset declares with
 * no row (a TriG `<g> { }`) that the target has no spelling for. N-Quads and
 * HexTuples name a graph only on a row and the single-graph syntaxes (Turtle,
 * N-Triples, RDF/XML) have no graph at all, so `purrdf_serialize` to one of them
 * omits each such graph — and none of its three row counts can see a graph that owns
 * no row. `0` for TriG, TriX, JSON-LD and YAML-LD, which write an empty graph, and
 * for a dataset that declares none.
 *
 * The fourth realized count of `purrdf_serialize`, answered for the same dataset and
 * target without serializing again: it is the same number the wasm
 * `SerializeLoss.emptyNamedGraphsDropped` and Python's
 * `SerializeLoss.empty_named_graphs_dropped` report, and the count of
 * `empty-named-graph-dropped` entries `purrdf convert --loss-ledger` records. An
 * added entry point rather than a fourth out-param, so `purrdf_serialize`'s
 * prototype is unchanged.
 *
 * Status: `PURRDF_STATUS_NULL_POINTER` for a null `dataset`, `media_type` or
 * `out_count`; `PURRDF_STATUS_UNSUPPORTED_FORMAT` for a media type the registry does
 * not know, exactly as `purrdf_serialize` refuses it.
 *
 * # Safety
 * `dataset` must be a live handle; `media_type` must be NUL-terminated; `out_count`
 * must be writable; `out_error` must be null or writable.
 */
int32_t purrdf_serialize_empty_named_graphs_dropped(const PurrdfDataset *dataset,
                                                    const char *media_type,
                                                    size_t *out_count,
                                                    PurrdfError **out_error);

/**
 * Serialize a dataset INCREMENTALLY, handing each window to `on_chunk`.
 *
 * The streaming twin of [`purrdf_serialize`], and the reason the sink's destination
 * is a trait rather than a Rust writer: a C function pointer is not `io::Write`, and
 * a caller embedding PurRDF behind a C boundary otherwise had to take delivery of the
 * whole document before it could write a byte of it. Peak memory here tracks the
 * serializer's staging window instead of the document's size.
 *
 * The bytes are IDENTICAL to what [`purrdf_serialize`] produces; only the delivery
 * differs. The loss counts mean exactly what they mean there.
 *
 * # Safety
 * `dataset` must be a live handle; the `c_char` pointers must be null or
 * NUL-terminated; `on_chunk` must be callable with `user_data` for the duration of
 * the call; the out-params must be null or writable.
 */
int32_t purrdf_serialize_to_callback(const PurrdfDataset *dataset,
                                     const char *media_type,
                                     const char *base_iri,
                                     PurrdfWriteCallback on_chunk,
                                     void *user_data,
                                     size_t *out_statement_rows_dropped,
                                     size_t *out_directional_literals_dropped,
                                     size_t *out_named_graph_rows_dropped,
                                     PurrdfError **out_error);

/**
 * Validate a data graph (N-Triples) against a shapes graph (Turtle) and write
 * the SARIF 2.1.0 report bytes to `*out_buffer` (free with `purrdf_buffer_free`).
 *
 * `shapes_base_iri` is the base IRI the SHAPES document's relative IRI references
 * resolve against, and may be NULL. It is a real parameter and is read: a C host was
 * handed a string and has no retrieval IRI, so PurRDF will not invent one, and NULL
 * leaves a relative reference a hard `iri-relative-no-base` rather than a silent
 * mis-parse. `data_nt` needs no counterpart — N-Triples admits no relative IRI by
 * grammar, so a base there could only be ignored.
 *
 * `conformance_disallows` / `conformance_disallows_count` name the
 * conformance-disallow set: the severity IRIs whose results make the data
 * non-conforming — the report's verdict and every nested `sh:node` / `sh:not` /
 * `sh:and` / `sh:or` / `sh:xone` check alike. `count == 0` (the array may then be
 * NULL) is SHACL's default set, `sh:Violation`, `sh:Warning` and `sh:Info`; a
 * value that is not an absolute IRI is a `ParseError`. The SARIF run carries
 * `properties.shaclConforms`, `properties.shaclConformanceDisallows` and
 * `properties.shaclShapesGraphWellFormed` (the report's `sh:shapesGraphWellFormed`), because the
 * results alone cannot say whether the data conforms: an `sh:Debug` / `sh:Trace`
 * result (SARIF `kind` `informational`, `level` `none`) appears in the log of a
 * conforming report. A result's `message.text` is its untagged `sh:resultMessage`
 * when it has one, else the first in canonical order; whenever that text alone
 * would lose something (several messages, a language tag, a direction, an
 * `rdf:HTML` message) the result's `properties.shaclMessages` lists every message
 * as `{"text", "language"?, "direction"?, "datatype"?}`.
 *
 * `import_iris` / `import_documents` / `import_count` are the shapes graph's
 * `owl:imports` table: entry `i` declares that `import_iris[i]` names the Turtle document
 * `import_documents[i]`, parsed with that IRI as its base. `import_count == 0` (the
 * arrays may then be NULL) is the empty table. An `owl:imports` is an import only on the
 * shapes graph's own IRI (`shapes_base_iri`, or the document's own `@base`), on an
 * `owl:Ontology` header, on a `sh:ShapesGraph` (`sh:RulesGraph` and subclasses included),
 * or on a node naming one of those as its `owl:versionIRI`; on any other node — one that is
 * only a `sh:DataGraph` among them — it is data. An import is resolved by a table entry, by
 * `shapes_base_iri` (or the document's own `@base`) naming the imported document, or by the
 * closure declaring it (`<X> a owl:Ontology`, `<X> a sh:ShapesGraph`, or an ontology whose
 * `owl:versionIRI` is `<X>`); anything else — or a table entry
 * nothing imports — returns `PURRDF_STATUS_SHAPES_IMPORT_ERROR` rather than a report about a
 * smaller shapes graph than the one named. Read its kind and IRIs with
 * `purrdf_shapes_import_error_kind` / `_iri_count` / `_iri`.
 *
 * `shapes_graph_iri` is the IRI SHACL-SPARQL sees the shapes graph under, and may be
 * NULL — `purrdf validate --shapes-graph`. `$shapesGraph` is pre-bound to it and `GRAPH
 * $shapesGraph { … }` reads the shapes graph: SHACL 1.0's pre-binding, which SHACL 1.2
 * removed. NULL names no graph, and `$shapesGraph` is then an ordinary variable. A
 * relative IRI resolves against `shapes_base_iri`; one with no base is a `ParseError`
 * (`iri-relative-no-base`).
 *
 * `subclass_of_in_shapes_graph` is SHACL 1.2 Core §6.3's `subClassOfInShapesGraph`:
 * `true` reads the shapes graph's `rdfs:subClassOf` triples, in addition to the data
 * graph's, wherever SHACL type decides class membership (`sh:targetClass`, implicit class
 * targets, `sh:class`, `sh:rootClass`, `shnex:instancesOf`); `false`, the specification's
 * default, reads the data graph alone. Only class membership changes: `rdf:type` triples
 * are always read from the data graph.
 *
 * # Safety
 * `shapes_ttl` and `data_nt` must be non-null, NUL-terminated C strings;
 * `shapes_base_iri` and `shapes_graph_iri` must each be null or a NUL-terminated C
 * string; when `conformance_disallows_count` is non-zero, `conformance_disallows` must address
 * that many NUL-terminated C strings; when `import_count` is non-zero, `import_iris` and `import_documents` must each
 * address that many NUL-terminated C strings; `out_buffer` must be a writable
 * pointer; `out_error` must be null or writable.
 */
int32_t purrdf_shacl_validate_to_sarif(const char *shapes_ttl,
                                       const char *shapes_base_iri,
                                       const char *shapes_graph_iri,
                                       const char *data_nt,
                                       const char *const *conformance_disallows,
                                       size_t conformance_disallows_count,
                                       const char *const *import_iris,
                                       const char *const *import_documents,
                                       size_t import_count,
                                       bool subclass_of_in_shapes_graph,
                                       PurrdfBuffer **out_buffer,
                                       PurrdfError **out_error);

/**
 * [`purrdf_shacl_validate_to_sarif`] under a caller-selected regular-expression law.
 *
 * `regex_profile` (nullable, NUL-terminated UTF-8) names the dated XPath law every
 * `sh:pattern` constraint, and every SPARQL pattern built-in a SHACL-SPARQL target,
 * constraint or rule evaluates, compiles and matches under: exactly
 * `xpath-2.0-2010-12-14` (XPath F&O 2.0 Second Edition) or `xpath-3.1-2017-03-21`
 * (XPath F&O 3.1), run under the production native limits. NULL is
 * [`purrdf_shacl_validate_to_sarif`]: the compatibility regular expressions,
 * unchanged. Any other name — an undated `xpath-3.1`, another letter case, the empty
 * string — is `PURRDF_STATUS_INVALID_ARGUMENT`, and the message lists the accepted
 * names.
 *
 * An `sh:pattern` the selected law does not admit is reported as SHACL reports an
 * ill-formed pattern, in the SARIF log. A pattern or value the law cannot process
 * within its limits is not: the call fails with `PURRDF_STATUS_REGEX_RESOURCE_ERROR`
 * and writes no report, so a refusal is never read as a conforming graph.
 *
 * # Safety
 * As [`purrdf_shacl_validate_to_sarif`]; `regex_profile` must be null or a
 * NUL-terminated C string live for the call.
 */
int32_t purrdf_shacl_validate_to_sarif_xpath_regex(const char *shapes_ttl,
                                                   const char *shapes_base_iri,
                                                   const char *shapes_graph_iri,
                                                   const char *data_nt,
                                                   const char *const *conformance_disallows,
                                                   size_t conformance_disallows_count,
                                                   const char *const *import_iris,
                                                   const char *const *import_documents,
                                                   size_t import_count,
                                                   bool subclass_of_in_shapes_graph,
                                                   const char *regex_profile,
                                                   PurrdfBuffer **out_buffer,
                                                   PurrdfError **out_error);

/**
 * [`purrdf_shacl_validate_to_sarif_xpath_regex`] under a caller-selected SHACL law.
 *
 * `shacl_profile` (nullable, NUL-terminated UTF-8) is the stable id of one exact, dated
 * SHACL law the validation runs under: `shacl-rec-2017-07-20` (the 2017 Recommendation),
 * `shacl-wd-2026-09-18` (the SHACL 1.2 working draft) or `shacl-ed-2026-10-16` (the
 * data-shapes editor's draft the W3C SHACL 1.2 test suite is graded under). The id is
 * decoded once, exactly, by `purrdf_validate::complete_profile`, the one home for that
 * decoding, and it is the law `purrdf validate --shacl-profile` selects. NULL is
 * [`purrdf_shacl_validate_to_sarif_xpath_regex`]: the compatibility law, unchanged.
 *
 * An id that names no law (`shacl-ed-2026-10-17`, another letter case, the empty string)
 * is `PURRDF_STATUS_INVALID_ARGUMENT` whose message leads with the `unsupported-profile`
 * status; no nearby edition is substituted. A dated law carries its own XPath bundle, so a
 * `regex_profile` naming another law is `PURRDF_STATUS_INVALID_ARGUMENT`; naming the same
 * law, or NULL, runs the dated law under its own. A shapes graph the law's text refuses
 * (the working draft refuses a prefix declared through a version-IRI path that the
 * editor's draft admits) is refused at load with the shapes-graph status, never validated
 * under another law.
 *
 * # Safety
 * As [`purrdf_shacl_validate_to_sarif_xpath_regex`]; `shacl_profile` must be null or a
 * NUL-terminated C string live for the call.
 */
int32_t purrdf_shacl_validate_to_sarif_law(const char *shapes_ttl,
                                           const char *shapes_base_iri,
                                           const char *shapes_graph_iri,
                                           const char *data_nt,
                                           const char *const *conformance_disallows,
                                           size_t conformance_disallows_count,
                                           const char *const *import_iris,
                                           const char *const *import_documents,
                                           size_t import_count,
                                           bool subclass_of_in_shapes_graph,
                                           const char *regex_profile,
                                           const char *shacl_profile,
                                           PurrdfBuffer **out_buffer,
                                           PurrdfError **out_error);

/**
 * Validate as [`purrdf_shacl_validate_to_sarif_law`] with explicit fixed-point recursion.
 *
 * Pass NULL for all three recursion inputs to retain the default refusal of recursive
 * shapes. Otherwise pass `lfp` or `gfp` and both work limits. Zero is a limit.
 * An incomplete or unknown selection returns `PURRDF_STATUS_INVALID_ARGUMENT`.
 * A recursion refusal leaves the report output untouched and carries a native diagnostic.
 *
 * # Safety
 * As [`purrdf_shacl_validate_to_sarif_law`]. The mode must be null or a live, NUL-terminated
 * UTF-8 string. Each limit must be null or point to a live, aligned and readable `uint64_t`.
 */
int32_t purrdf_shacl_validate_to_sarif_with_recursion(const char *shapes_ttl,
                                                      const char *shapes_base_iri,
                                                      const char *shapes_graph_iri,
                                                      const char *data_nt,
                                                      const char *const *conformance_disallows,
                                                      size_t conformance_disallows_count,
                                                      const char *const *import_iris,
                                                      const char *const *import_documents,
                                                      size_t import_count,
                                                      bool subclass_of_in_shapes_graph,
                                                      const char *regex_profile,
                                                      const char *shacl_profile,
                                                      const char *recursion_mode,
                                                      const uint64_t *recursion_max_pairs,
                                                      const uint64_t *recursion_max_iterations,
                                                      PurrdfBuffer **out_buffer,
                                                      PurrdfError **out_error);

/**
 * Validate a CHANGE to a data graph (N-Triples) against a shapes graph (Turtle),
 * writing the SARIF 2.1.0 report bytes to `*out_buffer` and the scope that report
 * describes to `*out_scope`, `*out_focus_nodes` and `*out_reason`.
 *
 * The incremental twin of `purrdf_shacl_validate_to_sarif`. `added_nt` and
 * `removed_nt` are the two halves of the delta — rows joining and rows leaving
 * `data_nt` — and each may be NULL for "nothing on this half". Both halves are
 * real: a verdict moves when a row leaves the graph as readily as when one joins,
 * and one parameter would be half a delta. Additions apply before removals, so a
 * change set naming the same row on both halves settles on *removed*. A removal
 * naming a row `data_nt` does not carry retracts nothing rather than failing: a
 * change set describes what moved, it does not assert what the base contained.
 *
 * `shapes_base_iri` carries the same meaning it does on
 * `purrdf_shacl_validate_to_sarif` — the shapes document's own base IRI, nullable.
 * The three N-Triples documents need no counterpart; N-Triples admits no relative
 * IRI by grammar.
 *
 * `import_iris` / `import_documents` / `import_count` are the shapes graph's
 * `owl:imports` table (see `purrdf_shacl_validate_to_sarif`).
 *
 * `conformance_disallows` / `conformance_disallows_count` and
 * `subclass_of_in_shapes_graph` carry exactly the meaning they do on
 * `purrdf_shacl_validate_to_sarif`: the severity IRIs whose results make the data
 * non-conforming (`count == 0`, the array then possibly NULL, is SHACL's default set;
 * a value that is not an absolute IRI is a `ParseError`), and SHACL 1.2 Core §6.3's
 * `subClassOfInShapesGraph` (`false` is the specification's default). The report of a
 * change is judged exactly as the report of the whole graph would be.
 *
 * # Read the scope before the report
 *
 * `*out_scope` is a `PurrdfShaclChangeScopeKind` and it decides what the SARIF log
 * MEANS. On `PURRDF_SHACL_CHANGE_SCOPE_KIND_BOUNDED` the log covers the focus
 * nodes the change could move — for those nodes it is identical, results and
 * ordering alike, to a full validation of the mutated graph — and is silent about
 * a pre-existing violation the change cannot reach, so an empty log means *this
 * change introduced no violation*. On
 * `PURRDF_SHACL_CHANGE_SCOPE_KIND_EVERYTHING` the shapes graph reads through
 * SPARQL query text, no bounded footprint exists for it, the call fell back to a
 * FULL validation of the mutated graph, and an empty log means *the graph
 * conforms*. The fallback is not optional, and a caller that cannot tell the two
 * apart has been handed the more dangerous of the two readings.
 *
 * `*out_focus_nodes` is how many focus nodes a bounded expansion named. It is
 * written `0` on the `EVERYTHING` arm, where it is NOT a node count: "every focus
 * node in the graph" is not a number, so branch on the kind, never on this.
 *
 * `*out_reason` is a `PurrdfBuffer` of UTF-8 prose naming the construct that made
 * the footprint unbounded — actionable rather than decorative, because it names
 * what to change to get incremental validation back. It is NULL — never an empty
 * buffer — on the `BOUNDED` arm. Free a non-NULL one with `purrdf_buffer_free`,
 * exactly as `*out_buffer` is freed.
 *
 * `shapes_graph_iri` carries the meaning it does on `purrdf_shacl_validate_to_sarif`.
 *
 * # Safety
 * `shapes_ttl` and `data_nt` must be non-null, NUL-terminated C strings;
 * `shapes_base_iri`, `shapes_graph_iri`, `added_nt` and `removed_nt` must be null or
 * NUL-terminated C strings; when `conformance_disallows_count` is non-zero,
 * `conformance_disallows` must address that many NUL-terminated C strings; when
 * `import_count` is non-zero, `import_iris` and `import_documents` must each
 * address that many NUL-terminated C strings; `out_buffer`, `out_scope`, `out_focus_nodes` and
 * `out_reason` must be writable pointers; `out_error` must be null or writable.
 */
int32_t purrdf_shacl_validate_changes_to_sarif(const char *shapes_ttl,
                                               const char *shapes_base_iri,
                                               const char *shapes_graph_iri,
                                               const char *data_nt,
                                               const char *added_nt,
                                               const char *removed_nt,
                                               const char *const *conformance_disallows,
                                               size_t conformance_disallows_count,
                                               const char *const *import_iris,
                                               const char *const *import_documents,
                                               size_t import_count,
                                               bool subclass_of_in_shapes_graph,
                                               PurrdfBuffer **out_buffer,
                                               int32_t *out_scope,
                                               size_t *out_focus_nodes,
                                               PurrdfBuffer **out_reason,
                                               PurrdfError **out_error);

/**
 * [`purrdf_shacl_validate_changes_to_sarif`] under a caller-selected
 * regular-expression law.
 *
 * `regex_profile` is [`purrdf_shacl_validate_to_sarif_xpath_regex`]'s: NULL is
 * [`purrdf_shacl_validate_changes_to_sarif`] unchanged, `xpath-2.0-2010-12-14` or
 * `xpath-3.1-2017-03-21` selects that dated XPath law for the bound expansion and its
 * validation alike, and any other name is `PURRDF_STATUS_INVALID_ARGUMENT`. A law's
 * resource refusal is `PURRDF_STATUS_REGEX_RESOURCE_ERROR`; no report, scope or reason
 * is written.
 *
 * # Safety
 * As [`purrdf_shacl_validate_changes_to_sarif`]; `regex_profile` must be null or a
 * NUL-terminated C string live for the call.
 */
int32_t purrdf_shacl_validate_changes_to_sarif_xpath_regex(const char *shapes_ttl,
                                                           const char *shapes_base_iri,
                                                           const char *shapes_graph_iri,
                                                           const char *data_nt,
                                                           const char *added_nt,
                                                           const char *removed_nt,
                                                           const char *const *conformance_disallows,
                                                           size_t conformance_disallows_count,
                                                           const char *const *import_iris,
                                                           const char *const *import_documents,
                                                           size_t import_count,
                                                           bool subclass_of_in_shapes_graph,
                                                           const char *regex_profile,
                                                           PurrdfBuffer **out_buffer,
                                                           int32_t *out_scope,
                                                           size_t *out_focus_nodes,
                                                           PurrdfBuffer **out_reason,
                                                           PurrdfError **out_error);

/**
 * Validate a change as [`purrdf_shacl_validate_changes_to_sarif_xpath_regex`] with
 * explicit fixed-point recursion. The mode and limits follow
 * [`purrdf_shacl_validate_to_sarif_with_recursion`]. A recursion refusal leaves the
 * report, scope, focus count and reason outputs untouched.
 *
 * # Safety
 * As [`purrdf_shacl_validate_changes_to_sarif_xpath_regex`]. The mode must be null or a
 * live, NUL-terminated UTF-8 string. Each limit must be null or point to a live, aligned
 * and readable `uint64_t`.
 */
int32_t purrdf_shacl_validate_changes_to_sarif_with_recursion(const char *shapes_ttl,
                                                              const char *shapes_base_iri,
                                                              const char *shapes_graph_iri,
                                                              const char *data_nt,
                                                              const char *added_nt,
                                                              const char *removed_nt,
                                                              const char *const *conformance_disallows,
                                                              size_t conformance_disallows_count,
                                                              const char *const *import_iris,
                                                              const char *const *import_documents,
                                                              size_t import_count,
                                                              bool subclass_of_in_shapes_graph,
                                                              const char *regex_profile,
                                                              const char *recursion_mode,
                                                              const uint64_t *recursion_max_pairs,
                                                              const uint64_t *recursion_max_iterations,
                                                              PurrdfBuffer **out_buffer,
                                                              int32_t *out_scope,
                                                              size_t *out_focus_nodes,
                                                              PurrdfBuffer **out_reason,
                                                              PurrdfError **out_error);

/**
 * Entail a data graph (N-Triples) under a shapes graph (Turtle) and write the
 * materialized dataset (base graph plus every inferred triple) as canonical
 * N-Triples bytes to `*out_buffer` (free with `purrdf_buffer_free`).
 *
 * `shapes_base_iri` carries the same meaning it does on
 * `purrdf_shacl_validate_to_sarif`: the shapes document's own base IRI, nullable,
 * and read rather than accepted-and-dropped. `shapes_graph_iri` is the nullable
 * shapes-graph IRI the SHACL rules see the shapes graph under, as on
 * `purrdf_shacl_apply_rules`: a `sh:SPARQLRule`'s `$shapesGraph` is pre-bound to it; NULL
 * leaves `$shapesGraph` an ordinary variable.
 *
 * Nothing is dropped on the way out: the underlying writer is the graph-carrying
 * canonical N-Quads serializer, and the output is N-Triples because BOTH inputs
 * are single-graph syntaxes, not because a graph slot was discarded.
 *
 * `import_iris` / `import_documents` / `import_count` are the shapes graph's
 * `owl:imports` table (see `purrdf_shacl_validate_to_sarif`). An imported document's rules
 * run.
 *
 * `max_term_generating_rounds`, `max_generated_terms`, `max_stored_facts` and
 * `max_join_steps` are the four rule-evaluation limits, exactly as
 * `purrdf_shacl_apply_rules` takes them and with the same defaults: each may be NULL for
 * the engine or target default — 16384 term-generating rounds, max(65536, 4 × N)
 * generated terms for N distinct input terms, 4194304 stored facts and 1048576 join steps
 * natively — or point at an exact limit. A run past one fails the call naming the limit,
 * the numbers and the parameter that raises it
 * (`purrdf_shacl_entail_to_ntriples's max_stored_facts`, …).
 *
 * `out_diagnostics` asks for the shapes graph's mandatory diagnostics: NULL skips them;
 * non-NULL receives a buffer (free with `purrdf_buffer_free`) of one `diagnostic RULE
 * SHAPE` line per shape with an empty `sh:in` or `sh:xone` list — empty when there is none
 * — which every run reports beside its outcome.
 * Each line is `diagnostic `, the RULE (`in-minListLength` or `xone-minListLength`), one
 * space, then the SHAPE as an N-Triples term, then `\n` — the rule first and the shape
 * second, the field order every host's structured value (`{rule, shape}`) carries.
 *
 * # Safety
 * `shapes_ttl` and `data_nt` must be non-null, NUL-terminated C strings;
 * `shapes_base_iri` and `shapes_graph_iri` must each be null or a NUL-terminated C string;
 * when `import_count` is non-zero, `import_iris` and `import_documents` must each
 * address that many NUL-terminated C strings; `max_term_generating_rounds`,
 * `max_generated_terms`, `max_stored_facts` and `max_join_steps` must each be null or
 * readable; `out_buffer` must be a writable pointer; `out_diagnostics` and `out_error`
 * must each be null or writable.
 *
 * `now` and `entropy_seed` are independently nullable execution inputs. A supplied
 * time retains the exact native `xsd:dateTime` value; a pointed zero is a seed.
 * The seed selects the reproducible sequence of the rule execution's queries.
 * Omitted inputs retain native defaults. Invalid time returns
 * `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 returns `PURRDF_STATUS_INVALID_UTF8`.
 * Coordinate decoding follows the existing pointer, UTF-8, import-array, limit and
 * XPath checks and precedes document parsing. Failure leaves non-error output slots untouched.
 * Successful buffers own their values after input storage is released.
 *
 * The coordinate pointers must be null or live for this call: `now` points to a
 * NUL-terminated string and `entropy_seed` to a readable, aligned `uint64_t`.
 */
int32_t purrdf_shacl_entail_to_ntriples(const char *shapes_ttl,
                                        const char *shapes_base_iri,
                                        const char *shapes_graph_iri,
                                        const char *data_nt,
                                        const char *const *import_iris,
                                        const char *const *import_documents,
                                        size_t import_count,
                                        const uint64_t *max_term_generating_rounds,
                                        const uint64_t *max_generated_terms,
                                        const uint64_t *max_stored_facts,
                                        const uint64_t *max_join_steps,
                                        const char *now,
                                        const uint64_t *entropy_seed,
                                        PurrdfBuffer **out_receipt,
                                        PurrdfBuffer **out_buffer,
                                        PurrdfBuffer **out_diagnostics,
                                        const char *canonical_search,
                                        const PurrdfCancellation *cancellation,
                                        PurrdfBuffer **out_canonicalization_json,
                                        PurrdfError **out_error);

/**
 * [`purrdf_shacl_entail_to_ntriples`] under a caller-selected regular-expression law.
 *
 * `regex_profile` is [`purrdf_shacl_validate_to_sarif_xpath_regex`]'s: NULL is
 * [`purrdf_shacl_entail_to_ntriples`] unchanged, `xpath-2.0-2010-12-14` or
 * `xpath-3.1-2017-03-21` selects that dated XPath law for every `REGEX`/`REPLACE` a
 * `sh:SPARQLRule`, a SHACL-AF function or a node expression evaluates and every
 * `sh:pattern` a rule condition decides, under the production native limits, and any
 * other name is `PURRDF_STATUS_INVALID_ARGUMENT`, listing the accepted names. A pattern
 * the law does not define behaves as an ill-formed pattern does on the compatibility
 * path; a pattern or value the law cannot process within its limits fails the call with
 * `PURRDF_STATUS_REGEX_RESOURCE_ERROR` and writes no dataset.
 *
 * # Safety
 * As [`purrdf_shacl_entail_to_ntriples`]; `regex_profile` must be null or a
 * NUL-terminated C string live for the call.
 */
int32_t purrdf_shacl_entail_to_ntriples_xpath_regex(const char *shapes_ttl,
                                                    const char *shapes_base_iri,
                                                    const char *shapes_graph_iri,
                                                    const char *data_nt,
                                                    const char *const *import_iris,
                                                    const char *const *import_documents,
                                                    size_t import_count,
                                                    const uint64_t *max_term_generating_rounds,
                                                    const uint64_t *max_generated_terms,
                                                    const uint64_t *max_stored_facts,
                                                    const uint64_t *max_join_steps,
                                                    const char *regex_profile,
                                                    const char *now,
                                                    const uint64_t *entropy_seed,
                                                    PurrdfBuffer **out_receipt,
                                                    PurrdfBuffer **out_buffer,
                                                    PurrdfBuffer **out_diagnostics,
                                                    const char *canonical_search,
                                                    const PurrdfCancellation *cancellation,
                                                    PurrdfBuffer **out_canonicalization_json,
                                                    PurrdfError **out_error);

/**
 * Run a rule set over a data graph (N-Triples) and write the INFERENCE GRAPH — the
 * inferred triples only, never the data graph — as N-Triples 1.2 bytes, one triple per
 * line in canonical order, to `*out_inferred` (free with `purrdf_buffer_free`).
 *
 * The rule source is exactly one of `shapes_ttl` — a SHACL shapes graph (Turtle), whose
 * default rule set runs — and `srl`, a SPARQL 1.2 RL rule set; both NULL, or both
 * non-NULL, is a `ParseError`. `shapes_base_iri` / `srl_base_iri` are the documents' base
 * IRIs and may be NULL (a C host has no retrieval IRI, so PurRDF invents none).
 *
 * `shapes_graph_iri` is the nullable shapes-graph IRI the SHACL rules see the shapes graph
 * under, as `purrdf rules --shapes-graph` names it: a `sh:SPARQLRule`'s `$shapesGraph` is
 * pre-bound to it and `GRAPH $shapesGraph { … }` reads the shapes graph. A relative one
 * resolves against `shapes_base_iri`; NULL leaves `$shapesGraph` an ordinary variable.
 * Non-NULL beside `srl` is a `ParseError`: a SPARQL 1.2 RL rule set has no shapes graph.
 *
 * `max_term_generating_rounds` bounds the evaluation rounds that infer a term the graph
 * did not hold, and `max_generated_terms` the terms inferred beyond the input's. Each may
 * be NULL for the engine default — 16384 rounds, and max(65536, 4 × N) terms for N
 * distinct input terms — or point at an exact limit. A run past either fails the call
 * naming the limit, the numbers, the rules that inferred a new term last, and the
 * parameter that raises it.
 *
 * `max_stored_facts` bounds the facts the evaluation store may hold — the data graph, a
 * rule set's data and every inferred triple — and `max_join_steps` the candidate
 * solutions the rule bodies may enumerate. Each may be NULL for the target's default —
 * 4194304 facts and 1048576 join steps natively — or point at an exact limit. A run
 * past either fails the call naming the limit, the numbers and the parameter that raises
 * it.
 *
 * `out_proof` asks for the proof: NULL skips it; non-NULL receives a buffer with the
 * proof of every inferred triple (`derived S P O .`, then `  rule R` and one
 * `  premise S P O .` per matched fact, or `  data-block` for a SPARQL 1.2 RL data-block
 * triple), freed with `purrdf_buffer_free`.
 *
 * `import_iris` / `import_documents` / `import_count` are the rule source's import table:
 * the shapes graph's `owl:imports` table (Turtle documents, see
 * `purrdf_shacl_validate_to_sarif`) beside `shapes_ttl`, the rule set's `IMPORTS` table
 * (SPARQL 1.2 RL texts) beside `srl`, followed transitively. An imported document's rules
 * run. An import no entry supplies, and an entry the import closure never names, are a
 * `ParseError`.
 *
 * # Safety
 * `data_nt` must be a non-null NUL-terminated C string; `shapes_ttl`, `shapes_base_iri`,
 * `shapes_graph_iri`, `srl` and `srl_base_iri` must each be null or a NUL-terminated C
 * string;
 * `max_term_generating_rounds`, `max_generated_terms`, `max_stored_facts` and
 * `max_join_steps` must each be null or readable; when `import_count` is non-zero,
 * `import_iris` and `import_documents` must each
 * address that many NUL-terminated C strings; `out_inferred`
 * must be writable; `out_proof`, `out_diagnostics` and `out_error` must each be null or
 * writable.
 *
 * `out_diagnostics` asks for the shapes graph's mandatory diagnostics: NULL skips them;
 * non-NULL receives a buffer (free with `purrdf_buffer_free`) of one `diagnostic RULE
 * SHAPE` line per shape with an empty `sh:in` or `sh:xone` list — empty when there is
 * none, and always for an `srl` rule set, which has no shapes graph.
 * Each line is `diagnostic `, the RULE (`in-minListLength` or `xone-minListLength`), one
 * space, then the SHAPE as an N-Triples term, then `\n` — the rule first and the shape
 * second, the field order every host's structured value (`{rule, shape}`) carries.
 *
 * `now` and `entropy_seed` are independently nullable execution inputs. A supplied
 * time retains the exact native `xsd:dateTime` value; a pointed zero is a seed.
 * The seed selects the reproducible sequence of the rule execution's queries.
 * Omitted inputs retain native defaults. Invalid time returns
 * `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 returns `PURRDF_STATUS_INVALID_UTF8`.
 * Coordinate decoding follows the existing pointer, UTF-8, import-array, limit and
 * XPath checks and precedes document parsing. Failure leaves non-error output slots untouched.
 * Successful buffers own their values after input storage is released.
 *
 * The coordinate pointers must be null or live for this call: `now` points to a
 * NUL-terminated string and `entropy_seed` to a readable, aligned `uint64_t`.
 */
int32_t purrdf_shacl_apply_rules(const char *data_nt,
                                 const char *shapes_ttl,
                                 const char *shapes_base_iri,
                                 const char *shapes_graph_iri,
                                 const char *srl,
                                 const char *srl_base_iri,
                                 const uint64_t *max_term_generating_rounds,
                                 const uint64_t *max_generated_terms,
                                 const uint64_t *max_stored_facts,
                                 const uint64_t *max_join_steps,
                                 const char *const *import_iris,
                                 const char *const *import_documents,
                                 size_t import_count,
                                 const char *now,
                                 const uint64_t *entropy_seed,
                                 PurrdfBuffer **out_receipt,
                                 PurrdfBuffer **out_inferred,
                                 PurrdfBuffer **out_proof,
                                 PurrdfBuffer **out_diagnostics,
                                 PurrdfError **out_error);

/**
 * [`purrdf_shacl_apply_rules`] under a caller-selected regular-expression law.
 *
 * `regex_profile` is [`purrdf_shacl_validate_to_sarif_xpath_regex`]'s: NULL is
 * [`purrdf_shacl_apply_rules`] unchanged, `xpath-2.0-2010-12-14` or
 * `xpath-3.1-2017-03-21` selects that dated XPath law for either rule source — every
 * `REGEX`/`REPLACE` a SHACL rule, a SHACL-AF function, a node expression or a SPARQL 1.2
 * RL filter or assignment evaluates, and every `sh:pattern` a rule condition decides —
 * under the production native limits, and any other name is
 * `PURRDF_STATUS_INVALID_ARGUMENT`, listing the accepted names. A pattern the law does not
 * define behaves as an ill-formed pattern does on the compatibility path; a pattern or
 * value the law cannot process within its limits fails the call with
 * `PURRDF_STATUS_REGEX_RESOURCE_ERROR` and writes no inference.
 *
 * # Safety
 * As [`purrdf_shacl_apply_rules`]; `regex_profile` must be null or a NUL-terminated C
 * string live for the call.
 */
int32_t purrdf_shacl_apply_rules_xpath_regex(const char *data_nt,
                                             const char *shapes_ttl,
                                             const char *shapes_base_iri,
                                             const char *shapes_graph_iri,
                                             const char *srl,
                                             const char *srl_base_iri,
                                             const uint64_t *max_term_generating_rounds,
                                             const uint64_t *max_generated_terms,
                                             const uint64_t *max_stored_facts,
                                             const uint64_t *max_join_steps,
                                             const char *const *import_iris,
                                             const char *const *import_documents,
                                             size_t import_count,
                                             const char *regex_profile,
                                             const char *now,
                                             const uint64_t *entropy_seed,
                                             PurrdfBuffer **out_receipt,
                                             PurrdfBuffer **out_inferred,
                                             PurrdfBuffer **out_proof,
                                             PurrdfBuffer **out_diagnostics,
                                             PurrdfError **out_error);

/**
 * Check a SPARQL 1.2 RL rule set WITHOUT evaluating it — the grammar, the `IMPORTS`
 * closure resolved from the import table, well-formedness and stratification, every static
 * check `purrdf_shacl_apply_rules` applies before it runs — with no data graph read and no
 * rule run, and write the one-line summary every PurRDF host reports to `*out_summary`
 * (free with `purrdf_buffer_free`).
 *
 * `level` is a `PurrdfSrlCheckLevel`: `PURRDF_SRL_CHECK_LEVEL_SYNTAX` (the grammar, for the
 * rule set and every document its imports read), `PURRDF_SRL_CHECK_LEVEL_WELL_FORMED`
 * (every rule, imported ones included, is well formed) or
 * `PURRDF_SRL_CHECK_LEVEL_STRATIFIED` (the combined rule set can be stratified). Any other
 * value is a `ParseError`. `srl_base_iri` is the rule set's base IRI and may be NULL.
 *
 * `import_iris` / `import_documents` / `import_count` are the rule set's `IMPORTS` table
 * (SPARQL 1.2 RL texts), exactly as `purrdf_shacl_apply_rules` takes it beside `srl`. A
 * rule set a check refuses — a syntax error, an import no entry supplies or an entry its
 * closure never names, an ill-formed rule, a rule set that cannot be stratified — is a
 * `ParseError` whose message names the stage; `*out_summary` is then left untouched.
 *
 * # Safety
 * `srl` must be a non-null NUL-terminated C string; `srl_base_iri` must be null or a
 * NUL-terminated C string; when `import_count` is non-zero, `import_iris` and
 * `import_documents` must each address that many NUL-terminated C strings; `out_summary`
 * must be writable; `out_error` must be null or writable.
 */
int32_t purrdf_shacl_check_rules(const char *srl,
                                 const char *srl_base_iri,
                                 int32_t level,
                                 const char *const *import_iris,
                                 const char *const *import_documents,
                                 size_t import_count,
                                 PurrdfBuffer **out_summary,
                                 PurrdfError **out_error);

/**
 * Evaluate ONE node expression of a shapes graph (Turtle) against a focus node of a data
 * graph (N-Triples) — SHACL 1.2 Node Expressions' `evalExpr(expr, focusGraph, focusNode,
 * scope)` — and write its output nodes to `*out_terms` (free with `purrdf_buffer_free`):
 * one N-Triples 1.2 term per line, in the order the expression's sequence semantics
 * define. N-Triples escapes every line break inside a term, so each line is one term; an
 * expression with no output writes an empty buffer.
 *
 * The expression is named exactly one way: exactly one of `expr`, `expr_at` and
 * `expr_turtle` is non-NULL. `expr` is an absolute IRI or `_:label` for a blank node the
 * shapes document labels so. `expr_at` names a node and `expr_via` / `expr_via_count` the
 * predicate IRIs a walk from it follows, each step reaching exactly one value — how an
 * anonymous `[ … ]` expression is named (`expr_via_count == 0` with `expr_at` is
 * refused; `expr_via` may be NULL only when the count is 0). `expr_turtle` is the
 * expression as a Turtle document, read under the shapes document's prefixes and base and
 * merged into the shapes graph, whose one root blank node is the expression. None or
 * several selectors, walk predicates with no `expr_at`, a walk step reaching no value or
 * several, and an inline document without exactly one root are a `ParseError`.
 *
 * `focus` is an absolute IRI or any N-Triples term. `scope` / `scope_count` are
 * `NAME=TERM` bindings read by `shnex:var "NAME"`, the term spelled as `focus` is;
 * `scope_count == 0` binds nothing (`scope` may then be NULL). A label the shapes
 * document never wrote, a binding named `focusNode` or bound twice (neither could ever
 * be read), and any parse or evaluation failure are a `ParseError`.
 *
 * `import_iris` / `import_documents` / `import_count` are the shapes graph's
 * `owl:imports` table (see `purrdf_shacl_validate_to_sarif`). An imported document's functions
 * and shapes are in scope.
 *
 * `out_diagnostics` asks for the shapes graph's mandatory diagnostics, exactly as on
 * `purrdf_shacl_apply_rules`: NULL skips them; non-NULL receives a buffer (free with
 * `purrdf_buffer_free`) of one `diagnostic RULE SHAPE` line per shape of the shapes graph's
 * `owl:imports` closure with an empty `sh:in` or `sh:xone` list — empty when there is none
 * — which every run reports. They change no output.
 * Each line is `diagnostic `, the RULE (`in-minListLength` or `xone-minListLength`), one
 * space, then the SHAPE as an N-Triples term, then `\n` — the rule first and the shape
 * second, the field order every host's structured value (`{rule, shape}`) carries.
 *
 * # Safety
 * `shapes_ttl`, `data_nt` and `focus` must be non-null NUL-terminated C strings;
 * `shapes_base_iri`, `expr`, `expr_at` and `expr_turtle` must each be null or a
 * NUL-terminated C string; when `expr_via_count` is non-zero, `expr_via` must address
 * that many NUL-terminated C strings; when `scope_count` is
 * non-zero, `scope` must address that many NUL-terminated C strings; when `import_count` is non-zero, `import_iris` and `import_documents` must each
 * address that many NUL-terminated C strings;
 * `out_terms` must be writable; `out_diagnostics` and `out_error` must each be null or
 * writable.
 */
int32_t purrdf_shacl_eval_node_expr(const char *shapes_ttl,
                                    const char *shapes_base_iri,
                                    const char *data_nt,
                                    const char *expr,
                                    const char *expr_at,
                                    const char *const *expr_via,
                                    size_t expr_via_count,
                                    const char *expr_turtle,
                                    const char *focus,
                                    const char *const *scope,
                                    size_t scope_count,
                                    const char *const *import_iris,
                                    const char *const *import_documents,
                                    size_t import_count,
                                    PurrdfBuffer **out_terms,
                                    PurrdfBuffer **out_diagnostics,
                                    PurrdfError **out_error);

/**
 * [`purrdf_shacl_eval_node_expr`] under a caller-selected regular-expression law.
 *
 * `regex_profile` is [`purrdf_shacl_validate_to_sarif_xpath_regex`]'s: NULL is
 * [`purrdf_shacl_eval_node_expr`] unchanged, `xpath-2.0-2010-12-14` or
 * `xpath-3.1-2017-03-21` selects that dated XPath law for every `sh:pattern` a filter
 * shape decides and every `REGEX`/`REPLACE` a function call or SPARQL-based expression
 * evaluates, under the production native limits, and any other name is
 * `PURRDF_STATUS_INVALID_ARGUMENT`, listing the accepted names. A pattern the law does not
 * define behaves as an ill-formed pattern does on the compatibility path; a pattern or
 * value the law cannot process within its limits fails the call with
 * `PURRDF_STATUS_REGEX_RESOURCE_ERROR` and writes no output.
 *
 * # Safety
 * As [`purrdf_shacl_eval_node_expr`]; `regex_profile` must be null or a NUL-terminated C
 * string live for the call.
 */
int32_t purrdf_shacl_eval_node_expr_xpath_regex(const char *shapes_ttl,
                                                const char *shapes_base_iri,
                                                const char *data_nt,
                                                const char *expr,
                                                const char *expr_at,
                                                const char *const *expr_via,
                                                size_t expr_via_count,
                                                const char *expr_turtle,
                                                const char *focus,
                                                const char *const *scope,
                                                size_t scope_count,
                                                const char *const *import_iris,
                                                const char *const *import_documents,
                                                size_t import_count,
                                                const char *regex_profile,
                                                PurrdfBuffer **out_terms,
                                                PurrdfBuffer **out_diagnostics,
                                                PurrdfError **out_error);

/**
 * Certify a shapes graph (Turtle) COLD — the loader's verdict, every result of validating
 * it against the W3C `shacl-shacl.ttl`, and which implementation every node-expression
 * function call binds to — and write the report's deterministic text to `*out_report`
 * (free with `purrdf_buffer_free`): the `load`, `shacl-shacl` (`result …` lines,
 * `superseded NAME` where SHACL 1.2 Core makes the flagged graph well-formed),
 * `functions` (`call BINDING <IRI> in OWNER`), `validators` (`alternative
 * <COMPONENT> <ATTACHMENT> VALIDATOR LANGUAGE superseded-by-native`, one per validator
 * declared for a built-in component), `unexecuted` (`violation DECLARATION`, one
 * per query that violates a pre-binding restriction and that nothing executes),
 * `diagnostics` (`diagnostic RULE SHAPE`, one per shape whose `sh:in` or `sh:xone` list is
 * empty, `RULE` being `in-minListLength` or `xone-minListLength`; each a finding, and the
 * `shacl-shacl` warning on the same list is marked `diagnosed RULE` and not counted) and
 * `unanchored-imports` (`unanchored SUBJECT OBJECT document -|<IRI>`, one per
 * `owl:imports` triple of the closure whose subject is no anchor of its document — not
 * the IRI it was read or imported under, not an ontology header, not a shapes graph — so
 * it is data and imported nothing; never a finding) sections, then `findings N` and
 * `clean true|false`.
 *
 * `*out_clean` receives 1 when the report carries no finding — the loader accepted the
 * graph, every `shacl-shacl.ttl` result is superseded, no unexecuted query violates a
 * pre-binding restriction and no mandatory diagnostic applies — and 0 otherwise;
 * `*out_findings` receives the finding count. A malformed shapes graph is a report with
 * findings and status `Ok`; only a document that is not Turtle is a `ParseError`.
 *
 * `import_iris` / `import_documents` / `import_count` are the shapes graph's
 * `owl:imports` table (see `purrdf_shacl_validate_to_sarif`). The report certifies the
 * whole closure; one that is not in hand returns `PURRDF_STATUS_SHAPES_IMPORT_ERROR` and
 * no report — never a report about the importing document alone, which would call a
 * shapes graph clean that validation refuses.
 *
 * `shapes_graph_iri` is the shapes-graph IRI the loader is configured with, nullable —
 * `purrdf shapes lint --shapes-graph` (see `purrdf_shacl_validate_to_sarif`).
 *
 * # Safety
 * `shapes_ttl` must be a non-null NUL-terminated C string; `shapes_base_iri` and
 * `shapes_graph_iri` must each be null or a NUL-terminated C string; when `import_count` is non-zero, `import_iris` and `import_documents` must each
 * address that many NUL-terminated C strings; `out_report`, `out_clean` and
 * `out_findings` must be writable; `out_error` must be null or writable.
 */
int32_t purrdf_shacl_lint_shapes(const char *shapes_ttl,
                                 const char *shapes_base_iri,
                                 const char *shapes_graph_iri,
                                 const char *const *import_iris,
                                 const char *const *import_documents,
                                 size_t import_count,
                                 PurrdfBuffer **out_report,
                                 int32_t *out_clean,
                                 size_t *out_findings,
                                 PurrdfError **out_error);

/**
 * Compile a Turtle shapes graph into a PREPARED PRODUCT and write its bytes to
 * `*out_buffer` (free with `purrdf_buffer_free`).
 *
 * The parse-and-analyze work `purrdf_shacl_validate_to_sarif` performs on every call,
 * done once and written to a container a host can cache on disk or ship between
 * processes. Byte-deterministic: no clock, no randomness and no hash-iteration order
 * reach the writer, so two calls over the same shapes graph and base produce identical
 * bytes and a content-addressed cache key over them is stable.
 *
 * `shapes_base_iri` carries the same meaning it does on
 * `purrdf_shacl_validate_to_sarif` — the shapes document's own base IRI, nullable —
 * and is RECORDED in the product, so a restore resolves the same relative references
 * without the document.
 *
 * Returns `PURRDF_STATUS_SHAPES_PRODUCT_ERROR` when the shapes graph declares something the
 * product format cannot carry; the error's dimension is then readable with
 * `purrdf_shapes_product_error_dimension`, and is NULL when the shapes document simply
 * did not parse (no product existed to name a dimension of).
 *
 * `import_iris` / `import_documents` / `import_count` are the shapes graph's
 * `owl:imports` table (see `purrdf_shacl_validate_to_sarif`). The product carries the merged
 * closure, so a restore needs no documents; one that is not in hand returns
 * `PURRDF_STATUS_SHAPES_IMPORT_ERROR`, exactly as validation does.
 *
 * `shapes_graph_iri` (see `purrdf_shacl_validate_to_sarif`) is nullable, RECORDED in the
 * product and bound by its identity — `purrdf shacl pack --shapes-graph` — so a restore
 * exposes the shapes graph under it.
 *
 * # Safety
 * `shapes_ttl` must be a non-null, NUL-terminated C string; `shapes_base_iri` and
 * `shapes_graph_iri` must each be null or a NUL-terminated C string; when `import_count` is non-zero, `import_iris` and `import_documents` must each
 * address that many NUL-terminated C strings; `out_buffer` must be a writable
 * pointer; `out_error` must be null or writable.
 */
int32_t purrdf_shapes_product_encode(const char *shapes_ttl,
                                     const char *shapes_base_iri,
                                     const char *shapes_graph_iri,
                                     const char *const *import_iris,
                                     const char *const *import_documents,
                                     size_t import_count,
                                     PurrdfBuffer **out_buffer,
                                     const char *canonical_search,
                                     const PurrdfCancellation *cancellation,
                                     PurrdfBuffer **out_canonicalization_json,
                                     PurrdfError **out_error);

/**
 * Encode a prepared product with the fixed-point request from
 * [`purrdf_shacl_validate_to_sarif_with_recursion`].
 * The product records the shapes, while validation supplies its own request.
 *
 * # Safety
 * As [`purrdf_shapes_product_encode`]. The mode must be null or a live,
 * NUL-terminated UTF-8 string. Each limit must be null or point to a live,
 * aligned and readable `uint64_t`.
 */
int32_t purrdf_shapes_product_encode_with_recursion(const char *shapes_ttl,
                                                    const char *shapes_base_iri,
                                                    const char *shapes_graph_iri,
                                                    const char *const *import_iris,
                                                    const char *const *import_documents,
                                                    size_t import_count,
                                                    const char *recursion_mode,
                                                    const uint64_t *recursion_max_pairs,
                                                    const uint64_t *recursion_max_iterations,
                                                    PurrdfBuffer **out_buffer,
                                                    const char *canonical_search,
                                                    const PurrdfCancellation *cancellation,
                                                    PurrdfBuffer **out_canonicalization_json,
                                                    PurrdfError **out_error);

/**
 * OPEN a prepared product — verify its envelope and decode what it says it was
 * compiled from — and write that description to `*out_buffer` (free with
 * `purrdf_buffer_free`). Nothing is admitted.
 *
 * The description is deterministic UTF-8 `key value` lines: the container format
 * version, the preparation stage id and whether this build knows it, the identity
 * digest and every labelled identity component, then the recorded base,
 * `sh:shapesGraph` IRI and prefix map. It is the identical text the CLI's
 * `purrdf shacl explain` prints and the WebAssembly host receives.
 *
 * This is what makes a named refusal actionable: an admit refused on `prefixes` is
 * answered by reading which prefix map the product actually carries, rather than
 * guessing or re-encoding blindly.
 *
 * # Safety
 * `product` must be valid for reads of `product_len` bytes; `out_buffer` must be a
 * writable pointer; `out_error` must be null or writable.
 */
int32_t purrdf_shapes_product_open(const uint8_t *product,
                                   size_t product_len,
                                   PurrdfBuffer **out_buffer,
                                   PurrdfError **out_error);

/**
 * ADMIT a prepared product, validate `data_nt` (N-Triples) with it, and write the
 * SARIF 2.1.0 report bytes to `*out_buffer` (free with `purrdf_buffer_free`).
 *
 * The point of a product: restore the preparation rather than re-parse the shapes
 * graph. The verdict is the identical one `purrdf_shacl_validate_to_sarif` reaches
 * over the shapes document the product was encoded from — the same engine entry point
 * runs, over the same restored shapes.
 *
 * Admission runs first and in full, and the product is restored against the EMPTY
 * host bindings; see this module's documentation for why a C host cannot supply
 * others, and why a product that needs them is refused rather than mis-executed.
 *
 * A malformed `data_nt` also returns `PURRDF_STATUS_SHAPES_PRODUCT_ERROR`, with a NULL
 * dimension: the data graph is not a product, so no admission dimension names it, and
 * borrowing one would claim the product was at fault.
 *
 * # Safety
 * `product` must be valid for reads of `product_len` bytes; `data_nt` must be a
 * non-null, NUL-terminated C string; `out_buffer` must be a writable pointer;
 * `out_error` must be null or writable.
 */
int32_t purrdf_shapes_product_admit(const uint8_t *product,
                                    size_t product_len,
                                    const char *data_nt,
                                    PurrdfBuffer **out_buffer,
                                    PurrdfError **out_error);

/**
 * [`purrdf_shapes_product_admit`] under a caller-selected regular-expression law.
 *
 * `regex_profile` is [`purrdf_shacl_validate_to_sarif_xpath_regex`]'s: NULL is
 * [`purrdf_shapes_product_admit`] unchanged, `xpath-2.0-2010-12-14` or
 * `xpath-3.1-2017-03-21` validates the restored preparation under that dated XPath
 * law, and any other name is `PURRDF_STATUS_INVALID_ARGUMENT`. The law is request
 * configuration, not product content: the same product admits under either law and
 * its identity does not change. A law's resource refusal is
 * `PURRDF_STATUS_REGEX_RESOURCE_ERROR`, with no report.
 *
 * # Safety
 * As [`purrdf_shapes_product_admit`]; `regex_profile` must be null or a
 * NUL-terminated C string live for the call.
 */
int32_t purrdf_shapes_product_admit_xpath_regex(const uint8_t *product,
                                                size_t product_len,
                                                const char *data_nt,
                                                const char *regex_profile,
                                                PurrdfBuffer **out_buffer,
                                                PurrdfError **out_error);

/**
 * Validate a prepared product with the fixed-point request from
 * [`purrdf_shacl_validate_to_sarif_with_recursion`].
 * Set `rebuild` to derive preparation from the carried shapes graph.
 * Supply an expected identity to bind validation to that product. A null
 * expected identity leaves this check unspecified. The XPath law follows
 * [`purrdf_shapes_product_admit_xpath_regex`].
 *
 * # Safety
 * As [`purrdf_shapes_product_admit`]. Each string pointer specific to this
 * entry must be null or a live, NUL-terminated UTF-8 string. Each limit
 * must be null or point to a live, aligned and readable `uint64_t`. The
 * report and error output slots must be distinct.
 */
int32_t purrdf_shapes_product_validate_with_recursion(const uint8_t *product,
                                                      size_t product_len,
                                                      const char *data_nt,
                                                      bool rebuild,
                                                      const char *expect_identity,
                                                      const char *regex_profile,
                                                      const char *recursion_mode,
                                                      const uint64_t *recursion_max_pairs,
                                                      const uint64_t *recursion_max_iterations,
                                                      PurrdfBuffer **out_buffer,
                                                      PurrdfError **out_error);

/**
 * ADMIT a prepared product ONLY IF its input binding is `expect_identity`, validate
 * `data_nt` (N-Triples) with it, and write the SARIF 2.1.0 report bytes to
 * `*out_buffer` (free with `purrdf_buffer_free`).
 *
 * Everything `purrdf_shapes_product_admit` checks is a question about the executing
 * process — its build, its registries, its class analysis. None of them asks whether
 * these are the bytes the caller meant, because nothing in a product states which
 * product was wanted. A host that mmaps a cache entry, reads a product a deployment
 * placed on disk, or builds its path from a configuration string has no other way to
 * say so, and admitting the wrong one produces a decided, well-formed SARIF log about
 * a shapes graph nobody asked about.
 *
 * `expect_identity` is the 64 hexadecimal digits `purrdf_shapes_product_open` renders
 * on its `identity-digest` line, passed back unchanged — one spelling, readable off
 * the artifact, so the selector can be pinned beside the product it names.
 *
 * A product carrying a different binding returns `PURRDF_STATUS_SHAPES_PRODUCT_ERROR`
 * with the dimension `shapes-graph`. An `expect_identity` that is not 64 hexadecimal
 * digits returns `PURRDF_STATUS_INVALID_ARGUMENT` instead, and not as a product
 * refusal: no product was ever opened, so there is nothing for an admission dimension
 * to name, and reporting the caller's own argument as a product failure would send
 * them to inspect an artifact that is not at fault.
 *
 * # Safety
 * `product` must be valid for reads of `product_len` bytes; `data_nt` and
 * `expect_identity` must be non-null, NUL-terminated C strings; `out_buffer` must be a
 * writable pointer; `out_error` must be null or writable.
 */
int32_t purrdf_shapes_product_admit_expecting(const uint8_t *product,
                                              size_t product_len,
                                              const char *data_nt,
                                              const char *expect_identity,
                                              PurrdfBuffer **out_buffer,
                                              PurrdfError **out_error);

/**
 * [`purrdf_shapes_product_admit_expecting`] under a caller-selected
 * regular-expression law, exactly as [`purrdf_shapes_product_admit_xpath_regex`] adds
 * one to [`purrdf_shapes_product_admit`]. The identity comparison is unchanged and
 * runs before any validation.
 *
 * # Safety
 * As [`purrdf_shapes_product_admit_expecting`]; `regex_profile` must be null or a
 * NUL-terminated C string live for the call.
 */
int32_t purrdf_shapes_product_admit_expecting_xpath_regex(const uint8_t *product,
                                                          size_t product_len,
                                                          const char *data_nt,
                                                          const char *expect_identity,
                                                          const char *regex_profile,
                                                          PurrdfBuffer **out_buffer,
                                                          PurrdfError **out_error);

/**
 * REBUILD a prepared product — re-deriving its preparation from the shapes
 * dataset it carries, ignoring its memo — validate `data_nt` (N-Triples) with it,
 * and write the SARIF 2.1.0 report bytes to `*out_buffer` (free with
 * `purrdf_buffer_free`).
 *
 * The forward-compatibility path: a product whose stage id this build does not
 * know refuses `purrdf_shapes_product_admit` with the dimension `stage-id`, and
 * this is the remedy it names. No RDF text is parsed and no file other than the
 * product itself is read — the shapes dataset travels inside the product under
 * the envelope's own digests, and this re-derives the shapes graph from it.
 *
 * Also correct, and does the identical work, over a CURRENT product whose stage
 * id this build already knows: rebuilding re-derives from the SAME carried
 * dataset `purrdf_shapes_product_admit` restores a memo of, so the two reach the
 * byte-identical report. This entry point is a second DOOR onto one product,
 * never a second, divergent answer.
 *
 * Admission runs against the EMPTY host bindings, for the same reason
 * `purrdf_shapes_product_admit` does; see this module's documentation.
 *
 * A malformed `data_nt` also returns `PURRDF_STATUS_SHAPES_PRODUCT_ERROR`, with a NULL
 * dimension: the data graph is not a product, so no admission dimension names it.
 *
 * # Safety
 * `product` must be valid for reads of `product_len` bytes; `data_nt` must be a
 * non-null, NUL-terminated C string; `out_buffer` must be a writable pointer;
 * `out_error` must be null or writable.
 */
int32_t purrdf_shapes_product_rebuild(const uint8_t *product,
                                      size_t product_len,
                                      const char *data_nt,
                                      PurrdfBuffer **out_buffer,
                                      PurrdfError **out_error);

/**
 * [`purrdf_shapes_product_rebuild`] under a caller-selected regular-expression law,
 * exactly as [`purrdf_shapes_product_admit_xpath_regex`] adds one to
 * [`purrdf_shapes_product_admit`].
 *
 * # Safety
 * As [`purrdf_shapes_product_rebuild`]; `regex_profile` must be null or a
 * NUL-terminated C string live for the call.
 */
int32_t purrdf_shapes_product_rebuild_xpath_regex(const uint8_t *product,
                                                  size_t product_len,
                                                  const char *data_nt,
                                                  const char *regex_profile,
                                                  PurrdfBuffer **out_buffer,
                                                  PurrdfError **out_error);

/**
 * REBUILD a prepared product ONLY IF its input binding is `expect_identity` —
 * re-deriving its preparation from the shapes dataset it carries, ignoring its
 * memo — validate `data_nt` (N-Triples) with it, and write the SARIF 2.1.0
 * report bytes to `*out_buffer` (free with `purrdf_buffer_free`).
 *
 * The bound twin of `purrdf_shapes_product_rebuild`, for the same reason
 * `purrdf_shapes_product_admit_expecting` exists beside
 * `purrdf_shapes_product_admit`: the forward-compatibility rescue is not a
 * reason to stop asking *is this the product I asked for?* — a cache entry from
 * another build, or a product a deployment placed on disk under a stage id this
 * build does not recognize, is still just a file that could be the wrong one.
 * The 32-byte comparison runs FIRST, ahead of the re-derivation, exactly as it
 * does on `purrdf_shapes_product_admit_expecting`, so a product that is not the
 * one required is named as such rather than re-derived and validated against.
 *
 * `expect_identity` carries the same meaning it does on
 * `purrdf_shapes_product_admit_expecting` — the 64 hexadecimal digits
 * `purrdf_shapes_product_open` renders on its `identity-digest` line, passed
 * back unchanged.
 *
 * Admission runs against the EMPTY host bindings, for the same reason
 * `purrdf_shapes_product_admit` does; see this module's documentation.
 *
 * A product carrying a different binding returns `PURRDF_STATUS_SHAPES_PRODUCT_ERROR`
 * with the dimension `shapes-graph`. An `expect_identity` that is not 64
 * hexadecimal digits returns `PURRDF_STATUS_INVALID_ARGUMENT` instead, and not
 * as a product refusal: no product was ever opened, so there is nothing for an
 * admission dimension to name.
 *
 * # Safety
 * `product` must be valid for reads of `product_len` bytes; `data_nt` and
 * `expect_identity` must be non-null, NUL-terminated C strings; `out_buffer`
 * must be a writable pointer; `out_error` must be null or writable.
 */
int32_t purrdf_shapes_product_rebuild_expecting(const uint8_t *product,
                                                size_t product_len,
                                                const char *data_nt,
                                                const char *expect_identity,
                                                PurrdfBuffer **out_buffer,
                                                PurrdfError **out_error);

/**
 * [`purrdf_shapes_product_rebuild_expecting`] under a caller-selected
 * regular-expression law, exactly as [`purrdf_shapes_product_admit_xpath_regex`] adds
 * one to [`purrdf_shapes_product_admit`]. The identity comparison is unchanged and
 * runs before the re-derivation.
 *
 * # Safety
 * As [`purrdf_shapes_product_rebuild_expecting`]; `regex_profile` must be null or a
 * NUL-terminated C string live for the call.
 */
int32_t purrdf_shapes_product_rebuild_expecting_xpath_regex(const uint8_t *product,
                                                            size_t product_len,
                                                            const char *data_nt,
                                                            const char *expect_identity,
                                                            const char *regex_profile,
                                                            PurrdfBuffer **out_buffer,
                                                            PurrdfError **out_error);

/**
 * CERTIFY a prepared product: independently re-derive its shapes dataset's canonical
 * identity and compare it against the one the product's own binding claims.
 *
 * The codec's COLD path, and deliberately unreachable from a restore —
 * canonicalization is a graph-isomorphism computation over the shapes graph's blank
 * nodes and can cost more than the shapes parse a product exists to eliminate. Call it
 * from a build step or a test, never before every validation:
 * `purrdf_shapes_product_admit` already verifies every section digest and the whole
 * container.
 *
 * The answer is the status: `PURRDF_STATUS_OK` means the product's dataset
 * canonicalizes to the digest it claims. The separate required
 * `out_canonicalization_json` buffer records the actual search and must be freed
 * with `purrdf_buffer_free`.
 *
 * # Safety
 * `product` must be valid for reads of `product_len` bytes; `out_error` must be null
 * or writable.
 */
int32_t purrdf_shapes_product_certify(const uint8_t *product,
                                      size_t product_len,
                                      const char *canonical_search,
                                      const PurrdfCancellation *cancellation,
                                      PurrdfBuffer **out_canonicalization_json,
                                      PurrdfError **out_error);

/**
 * The prepared-shapes-product admission DIMENSION `err` names, or NULL.
 *
 * A borrowed, NUL-terminated string valid until `purrdf_error_free(err)`; the C side
 * must not free it. It is one of the codec's pinned kebab-case labels — `magic`,
 * `format-version`, `stage-id`, `profile`, `truncated`, `trailer`, `section-digest`,
 * `container-digest`, `dataset-identity`, `shapes-graph`, `prefixes`, `base`,
 * `vocabulary`, `function-registry`, `aggregate-registry`,
 * `property-function-registry`, `class-catalog`, `parse-configuration`,
 * `included-graphs`, `unsupported-capability`, `depth-limit`, `malformed`.
 *
 * NULL — never an empty string — when `err` is null, when it is not a product refusal
 * at all, or when the failure happened before any product existed (a shapes or data
 * document that did not parse was never admitted). An empty string would be a label a
 * caller could compare against and believe.
 *
 * This is the stable, matchable half of a refusal. Branch on it rather than on
 * `purrdf_error_message`, whose prose names the fix and may be reworded.
 *
 * # Safety
 * `err` must be null or a pointer returned by a libpurrdf entry point and not yet
 * freed.
 */
const char *purrdf_shapes_product_error_dimension(const PurrdfError *err);

/**
 * The KIND of the shapes-graph `owl:imports` refusal `err` is, or NULL.
 *
 * A borrowed, NUL-terminated string valid until `purrdf_error_free(err)`; the C side
 * must not free it. One of `unresolved-import` (the closure imports ontologies nothing
 * in hand resolves — pass their documents in the import table), `unreached-import` (the
 * table supplies documents neither an import nor a data-graph link names),
 * `incompatible-import-versions` (the closure holds two versions of one series, or a graph
 * another declares `owl:incompatibleWith`, SHACL 1.2 Core sections 1.3 and 6.1),
 * `invalid-import` (a key that is not an absolute IRI, a key named twice, or a document
 * that is not Turtle), `unresolved-shapes-graph-link` (the data graph links a graph with
 * `sh:shapesGraph`, SHACL 1.2 Core section 6.4, that nothing in hand resolves — pass it in
 * the import table), `unheld-shapes-graph-link` (a prepared product does not hold a graph the data
 * graph links) or `invalid-shapes-graph-link` (a data-graph `sh:shapesGraph` value that
 * is not an IRI).
 *
 * NULL — never an empty string — when `err` is null or is not a
 * `PURRDF_STATUS_SHAPES_IMPORT_ERROR`. Branch on it rather than on
 * `purrdf_error_message`, whose prose names the fix and may be reworded.
 *
 * # Safety
 * `err` must be null or a pointer returned by a libpurrdf entry point and not yet
 * freed.
 */
const char *purrdf_shapes_import_error_kind(const PurrdfError *err);

/**
 * How many IRIs the shapes-graph `owl:imports` refusal `err` names: 0 when `err` is
 * null or is not a `PURRDF_STATUS_SHAPES_IMPORT_ERROR`.
 *
 * # Safety
 * Same contract as [`purrdf_shapes_import_error_kind`].
 */
size_t purrdf_shapes_import_error_iri_count(const PurrdfError *err);

/**
 * The `index`-th IRI the shapes-graph `owl:imports` refusal `err` names, in the
 * engine's order, or NULL when `err` is null, is not a
 * `PURRDF_STATUS_SHAPES_IMPORT_ERROR`, or `index` is out of range.
 *
 * A borrowed, NUL-terminated string valid until `purrdf_error_free(err)`.
 *
 * # Safety
 * Same contract as [`purrdf_shapes_import_error_kind`].
 */
const char *purrdf_shapes_import_error_iri(const PurrdfError *err, size_t index);

/**
 * Render a single term view to one N-Triples term token (e.g. `<iri>`, `_:b`,
 * `"lex"^^<dt>`, or `<<( s p o )>>` for a non-asserting quoted-triple term)
 * into `*out_buffer` (UTF-8, no trailing dot). When the view carries a dataset
 * `term_id`, the term is resolved against `dataset` (so quoted triples
 * materialize recursively); otherwise the token is built from the view fields
 * (non-triple only).
 *
 * # Safety
 * `dataset` must be the live handle the view's `term_id` came from (when
 * non-zero); `view` and the out-params must be valid.
 */
int32_t purrdf_term_to_ntriples(const PurrdfDataset *dataset,
                                const PurrdfTermView *view,
                                PurrdfBuffer **out_buffer,
                                PurrdfError **out_error);

/**
 * Write the libpurrdf ABI version to `*out`.
 *
 * # Safety
 * `out` must be null-checked-writable for one `PurrdfAbiVersion`.
 */
int32_t purrdf_abi_version(PurrdfAbiVersion *out);

/**
 * Write the dataset's capability flags to `*out`.
 *
 * # Safety
 * `dataset` must be a live handle; `out` must be writable.
 */
int32_t purrdf_capabilities(const PurrdfDataset *dataset, PurrdfCapabilities *out);

/**
 * Write the XSD canonical lexical form of `lexical`, read as the datatype IRI
 * `datatype`, to `*out_buffer` as UTF-8 with no terminating NUL (`"+007"` as
 * `xsd:integer` is `7`, `"1.50"` as `xsd:decimal` is `1.5`). Integers and decimals are
 * exact at any length.
 *
 * Returns `PURRDF_STATUS_INVALID_ARGUMENT` when `datatype` is not an XSD datatype the
 * engine maps, and `PURRDF_STATUS_PARSE_ERROR` when `lexical` is not in its lexical
 * space; `*out_buffer` is left untouched on any error. Release the buffer with
 * `purrdf_buffer_free`.
 *
 * # Safety
 * `lexical` and `datatype` must be NUL-terminated C strings; `out_buffer` must be
 * writable; `out_error` must be null or writable.
 */
int32_t purrdf_xsd_canonical_lexical(const char *lexical,
                                     const char *datatype,
                                     PurrdfBuffer **out_buffer,
                                     PurrdfError **out_error);

/**
 * Compare two typed values in the XSD value space. On success `*out_comparable` is `1`
 * and `*out_order` is `-1` when the left value is the smaller, `0` when they are equal
 * and `1` when it is the larger; or `*out_comparable` is `0` and `*out_order` is `0`
 * when the two values are incomparable (a `NaN`, or two value-space families such as a
 * number and a string). Numeric datatypes compare across each other, exactly at any
 * length.
 *
 * Returns `PURRDF_STATUS_INVALID_ARGUMENT` when either datatype is not an XSD datatype
 * the engine maps, and `PURRDF_STATUS_PARSE_ERROR` when either lexical form is not in
 * its datatype's lexical space; the out-params are left untouched on any error.
 *
 * # Safety
 * The four string arguments must be NUL-terminated C strings; `out_comparable` and
 * `out_order` must be writable; `out_error` must be null or writable.
 */
int32_t purrdf_xsd_value_compare(const char *left_lexical,
                                 const char *left_datatype,
                                 const char *right_lexical,
                                 const char *right_datatype,
                                 uint8_t *out_comparable,
                                 int32_t *out_order,
                                 PurrdfError **out_error);

/**
 * Export original YAML bytes to a frozen dataset and its computed stream root.
 *
 * `profile_json` is mandatory version-one profile JSON. Source and profile are
 * borrowed only during this synchronous call. On success both results are owned
 * independently: release the dataset with `purrdf_dataset_free`, and the root
 * with `purrdf_buffer_free`. The root buffer contains exact UTF-8 IRI bytes,
 * without a trailing NUL or newline. Both handles are prepared before either
 * output is published. Valid output slots are cleared before input processing;
 * failure publishes neither result. Host handle/buffer controls and the native
 * profile, parser, partition and projection accounts remain separate.
 *
 * # Safety
 * Non-null source/profile pointers must be readable for their admitted lengths.
 * Null inputs are rejected even at zero length; oversized lengths are rejected
 * before constructing a slice. Non-null `source_iri` points to a live
 * NUL-terminated C string whose UTF-8 is checked. Non-null output/error slots
 * are writable and initially empty. Aliasing error slots are rejected by status alone,
 * without writing an error through the aliased pointer. No allocator abort can
 * be converted to a returned status by the existing FFI panic guard.
 */
int32_t purrdf_yaml_source_export(const uint8_t *source,
                                  size_t source_len,
                                  const char *source_iri,
                                  const uint8_t *profile_json,
                                  size_t profile_len,
                                  PurrdfDataset **out_dataset,
                                  PurrdfBuffer **out_root,
                                  PurrdfError **out_error);

/**
 * Reconstruct exact verified YAML source bytes from an existing frozen dataset.
 *
 * Supply the exact expected root and matching explicit profile. The returned
 * source has no added newline or NUL and lives independently of the input
 * dataset/profile/root. Release it with `purrdf_buffer_free`. Caller RDF storage,
 * native decode/reparse/reprojection, and host buffer control are separate.
 * Valid output slots are cleared before work; no source is published on refusal.
 *
 * # Safety
 * Non-null `dataset` is a live dataset handle; non-null `root` points to a live
 * NUL-terminated C string whose UTF-8 is checked. Non-null profile bytes are
 * readable for their admitted length. Non-null output/error slots are writable
 * and initially empty. Null required inputs and outputs are rejected; an
 * aliased error slot is rejected without writing it.
 */
int32_t purrdf_yaml_source_reconstruct(const PurrdfDataset *dataset,
                                       const char *root,
                                       const uint8_t *profile_json,
                                       size_t profile_len,
                                       PurrdfBuffer **out_source,
                                       PurrdfError **out_error);

#ifdef __cplusplus
}  // extern "C"
#endif  // __cplusplus

#endif  /* PURRDF_H */
