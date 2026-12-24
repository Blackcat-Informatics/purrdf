// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf_query` (typed result + row cursor) and `purrdf_query_json` (the
//! SPARQL 1.1/1.2 Query Results JSON convenience path).

//! Execution entries require writable `out_receipt` storage. A successful call
//! transfers an owned JSON buffer to it; release that buffer with `purrdf_buffer_free`.
//! On failure, the error owns any observed receipt and exposes it through
//! `purrdf_error_execution_receipt_json` until the error is freed.

use std::os::raw::c_char;

use purrdf_rs::{
    ClosureRelations, EntailmentClosure, GovernedEntailment, QueryEntailmentPlan, SparqlRequest,
    SparqlResult, query_with_entailment_closure_governed,
};
use purrdf_sparql_eval::{
    AggregateRegistry, BudgetExhausted, DivisionPolicy, GovernedOutcome, GovernedUpdateOutcome,
    PartialAnswers, QueryOptions,
};

use crate::buffer::PurrdfBuffer;
use crate::error::PurrdfError;
use crate::governor::{
    PurrdfGovernorEvidence, PurrdfGovernorTrip, PurrdfQueryGovernors, decode_governors,
    decode_update_governors, encode_evidence, encode_trip,
};
use crate::handles::PurrdfDataset;
use crate::handles::into_handle;
use crate::regex_profile::{Profile, decode_regex_profile, query_error};
use crate::rowcursor::PurrdfRowCursor;
use crate::status::PurrdfStatus;
use crate::term::PurrdfStr;
use crate::{cstr_to_str, opt_cstr_to_str};
use purrdf_validate::query::CoordinateInputs;
use purrdf_validate::xpath_regex::{query_options, sparql_engine};

/// The result-form discriminant written to every query entry point's `out_kind`.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurrdfResultKind {
    /// A SELECT solution sequence returned through `PurrdfRowCursor`.
    Solutions = 0,
    /// A CONSTRUCT or DESCRIBE graph returned through `PurrdfDataset`.
    Graph = 1,
    /// An ASK boolean returned through `uint8_t`.
    Boolean = 2,
}

const KIND_SOLUTIONS: i32 = PurrdfResultKind::Solutions as i32;
const KIND_GRAPH: i32 = PurrdfResultKind::Graph as i32;
const KIND_BOOLEAN: i32 = PurrdfResultKind::Boolean as i32;
const KIND_NONE: i32 = -1;

/// Own the caller's exact time and copy its optional seed for one execution.
///
/// # Safety
/// `now` must be null or a NUL-terminated C string live for the call.
/// `entropy_seed` must be null or point to a readable, aligned `u64`.
pub(crate) unsafe fn decode_coordinates(
    now: *const c_char,
    entropy_seed: *const u64,
) -> Result<CoordinateInputs, PurrdfError> {
    unsafe {
        CoordinateInputs::from_time_and_seed(opt_cstr_to_str(now)?, entropy_seed.as_ref().copied())
            .map_err(|error| {
                PurrdfError::native(PurrdfStatus::InvalidArgument, "query-coordinates", error)
            })
    }
}

/// The outcome discriminant written by [`purrdf_query_governed`].
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurrdfQueryOutcomeKind {
    /// The query completed and the returned result is exhaustive.
    Complete = 0,
    /// A governor stopped the query; consult the partial certificate and evidence.
    BudgetExhausted = 1,
}

/// The outcome discriminant written by [`purrdf_update_governed`].
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurrdfUpdateOutcomeKind {
    /// The entire request applied.
    Applied = 0,
    /// A governor stopped the request and no mutation applied.
    BudgetExhausted = 1,
}

/// The two-phase outcome discriminant written by [`purrdf_query_entailment_governed`].
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurrdfEntailmentQueryOutcomeKind {
    /// Closure and query both completed.
    Complete = 0,
    /// Closure completed, but a query governor tripped; partial certificate is available.
    QueryBudgetExhausted = 1,
    /// A cancellation/deadline stopped closure; no query ran and no report exists.
    ClosureStopped = 2,
}

/// Evidence for both phases of a governed entailment-aware query.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PurrdfGovernedEntailmentEvidence {
    /// `1` when closure completed and phase two ran; `0` on closure stop.
    pub query_ran: u8,
    /// Reserved for ABI-compatible extension; must be zero.
    pub reserved: [u8; 7],
    /// Phase-two evidence, or an all-zero carrier when `query_ran == 0`.
    pub query: PurrdfGovernorEvidence,
    /// Closure-phase stop, or `kind == NONE` when closure completed.
    pub closure_trip: PurrdfGovernorTrip,
}

/// What a governed query's partial result certifies.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurrdfPartialKind {
    /// A complete query has no partial certificate.
    None = 0,
    /// Every returned item is certainly an answer; more may exist.
    Certain = 1,
    /// Every true answer is in the returned result; some returned items may be extra.
    AtMost = 2,
    /// No sound bound survived; no result item crosses the ABI.
    Unknown = 3,
}

/// The certificate paired with a governed query result.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PurrdfPartialCertificate {
    /// [`PurrdfPartialKind`] discriminant.
    pub kind: i32,
    /// `1` when the returned items are the true output's ordered prefix.
    pub positional_prefix: u8,
    /// Operator label when `kind == UNKNOWN`; process-lifetime borrowed UTF-8 otherwise empty.
    pub barrier: PurrdfStr,
}

impl PurrdfPartialCertificate {
    fn none() -> Self {
        Self {
            kind: PurrdfPartialKind::None as i32,
            positional_prefix: 0,
            barrier: PurrdfStr::empty(),
        }
    }
}

/// Decode `aggregate_namespace` (nullable, `opt_cstr_to_str`'s convention for every
/// other optional string parameter on this ABI) and build the statistical-aggregate
/// registry it requests, or `None` for a null pointer.
///
/// This is the ENTIRE C ABI surface for purrdf's first-party statistical aggregate set
/// (`MEDIAN`, `PERCENTILE`, `STDDEV`, `STDDEV_POP`, `VARIANCE`, `VAR_POP`, `MODE`,
/// `FIRST`, `LAST`, `TOPK` — see `purrdf_sparql_eval::stat_agg`):
/// `AggregateRegistry::register_statistical_aggregates` takes only an IRI namespace
/// string, so it crosses the ABI as one nullable `const char*`, with no callback and no
/// per-aggregate marshaling. The GENERAL custom-aggregate seam
/// (`purrdf_sparql_eval::agg_fn::AggregateRegistry::register`, an arbitrary
/// `init`/`step`/`combine`/`finish` closure) is Rust-host-only and genuinely cannot cross
/// a C boundary as a string at all — this crate exposes no surface for it, with or
/// without this parameter.
///
/// # Safety
/// Same contract as [`opt_cstr_to_str`].
unsafe fn decode_aggregate_namespace(
    aggregate_namespace: *const c_char,
) -> Result<Option<AggregateRegistry>, PurrdfError> {
    unsafe {
        Ok(purrdf_validate::query::statistical_aggregates(
            opt_cstr_to_str(aggregate_namespace)?,
        ))
    }
}

/// Set the precision every SPARQL query and UPDATE run over `dataset` forms an
/// `xsd:integer`/`xsd:decimal` quotient at — the `/` operator and `AVG` — on
/// `purrdf_query`, `purrdf_query_json`, `purrdf_query_governed`,
/// `purrdf_query_entailment_governed` and `purrdf_update_governed` alike.
///
/// `policy` is the one text form every PurRDF surface reads (the command line's
/// `--division`, the WebAssembly `divisionPolicy`, Python's `division=`): `exact`, the
/// exact quotient, leaving a quotient with no finite decimal expansion (`1/3`) unbound
/// as a SPARQL expression error (`err:FOAR0002` in the governed evidence), as division
/// by zero is; `N`, `N` fractional digits truncated toward zero;
/// `N:ROUNDING`, or `exact-or-N[:ROUNDING]`, rounded in direction `ROUNDING` — one of `toward-zero`,
/// `away-from-zero`, `floor`, `ceiling`, `half-even`, `half-away-from-zero`,
/// `half-toward-zero`, `half-ceiling` or `half-floor`. Every handle starts at
/// `exact-or-18:half-even` (exact when terminating, otherwise rounded), and a dataset handle a
/// query returns (a CONSTRUCT/DESCRIBE graph) starts there too.
///
/// A policy that does not parse fails with `PURRDF_STATUS_INVALID_ARGUMENT` and a
/// message naming the accepted forms, and leaves the policy in force unchanged.
///
/// # Safety
/// `dataset` must be a live, exclusively borrowed handle: no other call may use it while
/// this one runs, exactly as for `purrdf_update_governed`. `policy` must be a
/// NUL-terminated C string; `out_error` must be null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_dataset_set_division_policy(
    dataset: *mut PurrdfDataset,
    policy: *const c_char,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            if dataset.is_null() || policy.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_dataset_set_division_policy",
                ));
            }
            let parsed = cstr_to_str(policy)?
                .parse::<DivisionPolicy>()
                .map_err(|error| {
                    PurrdfError::native(PurrdfStatus::InvalidArgument, "division-policy", error)
                })?;
            (*dataset).1 = parsed;
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Write the division policy in force on `dataset` to `*out_buffer` (UTF-8, not
/// NUL-terminated; free with `purrdf_buffer_free`), in the canonical text form
/// `purrdf_dataset_set_division_policy` reads: `exact` or `N:ROUNDING`.
///
/// # Safety
/// `dataset` must be a live handle; `out_buffer` must be writable; `out_error` must be
/// null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_dataset_division_policy(
    dataset: *const PurrdfDataset,
    out_buffer: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            if dataset.is_null() || out_buffer.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_dataset_division_policy",
                ));
            }
            let text = PurrdfDataset::division(dataset).to_string();
            *out_buffer = into_handle(PurrdfBuffer::from(text.into_bytes()));
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Run a SPARQL query over a frozen dataset, materializing the result.
unsafe fn run_query(
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    regex: Option<Profile>,
    geo: &purrdf_validate::geo::GeoProfile,
    coordinates: &CoordinateInputs,
) -> Result<(SparqlResult, purrdf_sparql_eval::QueryCoordinates), PurrdfError> {
    unsafe {
        let query = cstr_to_str(query)?;
        let base_iri = opt_cstr_to_str(base_iri)?;
        // Evaluate over the frozen `Arc<RdfDataset>` directly via the native engine —
        // no store round-trip — on the engine's ungoverned entry, exactly as its
        // `SparqlEngine::query` runs it (the plan, then its evaluation with no governor
        // state), with the handle's division policy and the caller's dated XPath law in
        // force.
        let capture = purrdf_validate::query::ExecutionReceiptCapture::default();
        let options = coordinates.apply(query_options(
            QueryOptions::new()
                .with_coordinate_observer(&capture)
                .with_geo(geo)
                .with_division(PurrdfDataset::division(dataset)),
            regex,
        ));
        let engine = sparql_engine(regex);
        let result = engine
            .prepare_query_with_options(query, base_iri, &options)
            .and_then(|prepared| {
                engine.query_prepared_view(
                    PurrdfDataset::handle(dataset).as_ref(),
                    &prepared,
                    &[],
                    &options,
                )
            })
            .map_err(query_error);
        let receipt = capture.into_coordinates().map_err(|error| {
            PurrdfError::native(PurrdfStatus::QueryError, "execution-coordinates", error)
        })?;
        result
            .map(|result| (result, receipt.clone()))
            .map_err(|error| {
                error.with_execution_receipt(&purrdf_validate::query::execution_receipt_json(
                    &receipt,
                ))
            })
    }
}

/// Bind an execution receipt to the content of the dataset its run read.
///
/// A query's receipt (`out_receipt`, or `purrdf_error_execution_receipt_json`) carries
/// the run identity only: no query hashes its dataset. This call is the explicit
/// request for the dataset's content identity, which hashes every row of `dataset`
/// on this call, and writes to `*out_receipt` (UTF-8 JSON, not NUL-terminated; free
/// with `purrdf_buffer_free`) the same receipt with `contentIdentity` and
/// `executionIdentity` added. Pass the dataset handle the query ran on: a frozen
/// handle never changes, so binding later is exact.
///
/// A buffer that is not an execution receipt fails with
/// `PURRDF_STATUS_INVALID_UTF8` or `PURRDF_STATUS_INVALID_ARGUMENT`. A receipt whose
/// run cannot have an execution identity (it never started, or called extension
/// code without a certified implementation identity) fails with
/// `PURRDF_STATUS_QUERY_ERROR`, and nothing is hashed.
///
/// # Safety
/// `dataset` and `receipt` must be live handles; `out_receipt` must be writable;
/// `out_error` must be null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_execution_receipt_bind(
    dataset: *const PurrdfDataset,
    receipt: *const PurrdfBuffer,
    out_receipt: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            if dataset.is_null() || receipt.is_null() || out_receipt.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_execution_receipt_bind",
                ));
            }
            let text = std::str::from_utf8((*receipt).as_bytes()).map_err(|_| {
                PurrdfError::new(
                    PurrdfStatus::InvalidUtf8,
                    "the execution receipt is not UTF-8",
                )
            })?;
            let bound = purrdf_validate::query::bind_execution_receipt(
                text,
                PurrdfDataset::dataset(dataset),
            )
            .map_err(|error| {
                let status = match error {
                    purrdf_validate::query::ReceiptBindError::Refused(_)
                    | purrdf_validate::query::ReceiptBindError::Identity(_) => {
                        PurrdfStatus::QueryError
                    }
                    _ => PurrdfStatus::InvalidArgument,
                };
                PurrdfError::native(status, "receipt-binding", error)
            })?;
            *out_receipt = into_handle(PurrdfBuffer::from(bound.into_bytes()));
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Publish one independently owned receipt buffer after the result is prepared.
pub(crate) unsafe fn store_execution_receipt(
    out: *mut *mut PurrdfBuffer,
    coordinates: &purrdf_sparql_eval::QueryCoordinates,
) {
    unsafe {
        *out = into_handle(PurrdfBuffer::from(
            purrdf_validate::query::execution_receipt_json(coordinates).into_bytes(),
        ));
    }
}

fn captured_error(
    error: PurrdfError,
    capture: &purrdf_validate::query::ExecutionReceiptCapture,
) -> PurrdfError {
    match capture.coordinates() {
        Ok(coordinates) => error.with_execution_receipt(
            &purrdf_validate::query::execution_receipt_json(&coordinates),
        ),
        Err(error) => PurrdfError::native(PurrdfStatus::QueryError, "execution-coordinates", error),
    }
}

/// Clear whichever optional result outputs the caller supplied.
unsafe fn clear_result_outputs(
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
) {
    unsafe {
        *out_kind = KIND_NONE;
        if !out_rows.is_null() {
            *out_rows = std::ptr::null_mut();
        }
        if !out_graph.is_null() {
            *out_graph = std::ptr::null_mut();
        }
        if !out_boolean.is_null() {
            *out_boolean = 0;
        }
    }
}

/// Store one ordinary complete-or-certified-partial result through the existing C result
/// carriers.
unsafe fn store_result(
    result: SparqlResult,
    receipt: &purrdf_sparql_eval::QueryCoordinates,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
) -> Result<(), PurrdfError> {
    unsafe {
        match result {
            SparqlResult::Solutions {
                variables, rows, ..
            } => {
                if out_rows.is_null() {
                    return Err(PurrdfError::new(
                        PurrdfStatus::NullPointer,
                        "out_rows is null for a SELECT result",
                    )
                    .with_execution_receipt(
                        &purrdf_validate::query::execution_receipt_json(receipt),
                    ));
                }
                *out_kind = KIND_SOLUTIONS;
                *out_rows = into_handle(PurrdfRowCursor::new(variables, rows));
            }
            SparqlResult::Graph(graph) => {
                if out_graph.is_null() {
                    return Err(PurrdfError::new(
                        PurrdfStatus::NullPointer,
                        "out_graph is null for a CONSTRUCT/DESCRIBE result",
                    )
                    .with_execution_receipt(
                        &purrdf_validate::query::execution_receipt_json(receipt),
                    ));
                }
                *out_kind = KIND_GRAPH;
                *out_graph = into_handle(PurrdfDataset::new(graph));
            }
            SparqlResult::Boolean(value) => {
                *out_kind = KIND_BOOLEAN;
                if !out_boolean.is_null() {
                    *out_boolean = u8::from(value);
                }
            }
        }
        Ok(())
    }
}

/// Store either arm of a governed query through the common C result/certificate carriers.
unsafe fn store_governed_query_outcome(
    outcome: GovernedOutcome,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_partial: *mut PurrdfPartialCertificate,
) -> Result<(PurrdfQueryOutcomeKind, PurrdfGovernorEvidence), PurrdfError> {
    let receipt = outcome.coordinates().clone();
    unsafe {
        match outcome {
            GovernedOutcome::Complete {
                result, evidence, ..
            } => {
                store_result(result, &receipt, out_kind, out_rows, out_graph, out_boolean)?;
                Ok((PurrdfQueryOutcomeKind::Complete, encode_evidence(&evidence)))
            }
            GovernedOutcome::BudgetExhausted(BudgetExhausted {
                evidence, partial, ..
            }) => {
                match partial {
                    PartialAnswers::Certain(partial) => {
                        *out_partial = PurrdfPartialCertificate {
                            kind: PurrdfPartialKind::Certain as i32,
                            positional_prefix: u8::from(partial.is_positional_prefix()),
                            barrier: PurrdfStr::empty(),
                        };
                        store_result(
                            partial.into_result(),
                            &receipt,
                            out_kind,
                            out_rows,
                            out_graph,
                            out_boolean,
                        )?;
                    }
                    PartialAnswers::AtMost(partial) => {
                        *out_partial = PurrdfPartialCertificate {
                            kind: PurrdfPartialKind::AtMost as i32,
                            positional_prefix: u8::from(partial.is_positional_prefix()),
                            barrier: PurrdfStr::empty(),
                        };
                        store_result(
                            partial.into_result(),
                            &receipt,
                            out_kind,
                            out_rows,
                            out_graph,
                            out_boolean,
                        )?;
                    }
                    PartialAnswers::Unknown(barrier) => {
                        *out_partial = PurrdfPartialCertificate {
                            kind: PurrdfPartialKind::Unknown as i32,
                            positional_prefix: 0,
                            barrier: PurrdfStr::from_str(barrier.operator()),
                        };
                    }
                }
                Ok((
                    PurrdfQueryOutcomeKind::BudgetExhausted,
                    encode_evidence(&evidence),
                ))
            }
        }
    }
}

/// Execute a SPARQL query. The result shape is reported in `*out_kind`:
/// `0` = SELECT → `*out_rows` is a `PurrdfRowCursor` (free with
/// `purrdf_rowcursor_free`); `1` = CONSTRUCT/DESCRIBE → `*out_graph` is a
/// `PurrdfDataset` (free with `purrdf_dataset_free`); `2` = ASK → `*out_boolean`
/// is `0`/`1`. Exactly one output is set per kind. `base_iri` may be null. The query runs
/// under the dataset's division policy (`purrdf_dataset_set_division_policy`).
///
/// `now` supplies an exact `xsd:dateTime` lexical form, including its fractional
/// seconds and timezone. `entropy_seed` supplies an unsigned seed for `RAND`,
/// `UUID` and `STRUUID`; pointed zero is valid. Each null pointer independently
/// requests the native default for this execution. Both inputs are copied before
/// execution; no caller memory is retained by results. Malformed time returns
/// `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 returns `PURRDF_STATUS_INVALID_UTF8`.
///
/// # Safety
/// `now` must be null or a NUL-terminated UTF-8 C string live for the call.
/// `entropy_seed` must be null or point to a readable, aligned `uint64_t`.
/// `dataset` must be a live handle; `query` must be a NUL-terminated C string;
/// the out-params must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query(
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_entry(
                &purrdf_validate::geo::STANDARD_PROFILE,
                "purrdf_query",
                dataset,
                query,
                base_iri,
                std::ptr::null(),
                now,
                entropy_seed,
                out_receipt,
                out_kind,
                out_rows,
                out_graph,
                out_boolean,
            )
        })
    }
}

/// [`purrdf_query`] under a caller-selected regular-expression law.
///
/// `regex_profile` (nullable, NUL-terminated UTF-8) names the dated XPath law that
/// `REGEX`, `REPLACE` and the other pattern built-ins compile and match under:
/// exactly `xpath-2.0-2010-12-14` (XPath F&O 2.0 Second Edition) or
/// `xpath-3.1-2017-03-21` (XPath F&O 3.1), run under the production native limits.
/// NULL is [`purrdf_query`]: the compatibility regular expressions, unchanged. Any
/// other name — an undated `xpath-3.1`, another letter case, the empty string — is
/// `PURRDF_STATUS_INVALID_ARGUMENT`, and the message lists the accepted names.
///
/// A pattern the selected law does not admit is a SPARQL expression error, exactly as
/// an invalid pattern is under compatibility: a `FILTER` keeps no row for it. A
/// pattern or input the law cannot process within its limits is not: the call fails
/// with `PURRDF_STATUS_REGEX_RESOURCE_ERROR` and returns no result.
///
/// # Safety
/// As [`purrdf_query`]; `regex_profile` must be null or a NUL-terminated C string
/// live for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_xpath_regex(
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    regex_profile: *const c_char,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_entry(
                &purrdf_validate::geo::STANDARD_PROFILE,
                "purrdf_query_xpath_regex",
                dataset,
                query,
                base_iri,
                regex_profile,
                now,
                entropy_seed,
                out_receipt,
                out_kind,
                out_rows,
                out_graph,
                out_boolean,
            )
        })
    }
}

/// The one body of [`purrdf_query`] and [`purrdf_query_xpath_regex`]. `regex_profile`
/// is null for the entry point that has no such parameter.
#[allow(
    clippy::too_many_arguments,
    reason = "the C entry points' inputs and outputs, passed through unchanged"
)]
unsafe fn query_entry(
    geo: &purrdf_validate::geo::GeoProfile,
    entry: &str,
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    regex_profile: *const c_char,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
) -> Result<PurrdfStatus, PurrdfError> {
    unsafe {
        if dataset.is_null() || query.is_null() || out_kind.is_null() || out_receipt.is_null() {
            return Err(PurrdfError::new(
                PurrdfStatus::NullPointer,
                format!("null pointer argument to {entry}"),
            ));
        }
        let regex = decode_regex_profile(regex_profile)?;
        let coordinates = decode_coordinates(now, entropy_seed)?;
        let (result, receipt) = run_query(dataset, query, base_iri, regex, geo, &coordinates)?;
        match result {
            SparqlResult::Solutions {
                variables, rows, ..
            } => {
                if out_rows.is_null() {
                    return Err(PurrdfError::new(
                        PurrdfStatus::NullPointer,
                        "out_rows is null for a SELECT result",
                    )
                    .with_execution_receipt(
                        &purrdf_validate::query::execution_receipt_json(&receipt),
                    ));
                }
                *out_kind = KIND_SOLUTIONS;
                *out_rows = into_handle(PurrdfRowCursor::new(variables, rows));
            }
            SparqlResult::Graph(graph) => {
                if out_graph.is_null() {
                    return Err(PurrdfError::new(
                        PurrdfStatus::NullPointer,
                        "out_graph is null for a CONSTRUCT/DESCRIBE result",
                    )
                    .with_execution_receipt(
                        &purrdf_validate::query::execution_receipt_json(&receipt),
                    ));
                }
                *out_kind = KIND_GRAPH;
                *out_graph = into_handle(PurrdfDataset::new(graph));
            }
            SparqlResult::Boolean(value) => {
                *out_kind = KIND_BOOLEAN;
                if !out_boolean.is_null() {
                    *out_boolean = u8::from(value);
                }
            }
        }
        store_execution_receipt(out_receipt, &receipt);
        Ok(PurrdfStatus::Ok)
    }
}

/// Decode `provenance_prefix`/`provenance_iri` (both nullable) into an optional
/// [`purrdf_sparql_results::ProvenanceNamespace`] anchoring the additive `purrdf`
/// provenance extension on a JSON emission. Both null → `None` (pure W3C output,
/// unchanged from before these parameters existed). Exactly one null is a usage error:
/// a namespace needs both halves, and silently treating a lone prefix or IRI as "no
/// namespace" would be the exact silent-drop this ABI refuses everywhere else.
///
/// # Safety
/// Same contract as [`opt_cstr_to_str`].
unsafe fn decode_provenance_namespace(
    provenance_prefix: *const c_char,
    provenance_iri: *const c_char,
) -> Result<Option<purrdf_sparql_results::ProvenanceNamespace>, PurrdfError> {
    unsafe {
        let prefix = opt_cstr_to_str(provenance_prefix)?;
        let iri = opt_cstr_to_str(provenance_iri)?;
        match (prefix, iri) {
            (None, None) => Ok(None),
            (Some(prefix), Some(iri)) => {
                let namespace = purrdf_sparql_results::ProvenanceNamespace::new(prefix, iri)
                    .map_err(|e| {
                        PurrdfError::native(PurrdfStatus::ParseError, "provenance-namespace", e)
                    })?;
                Ok(Some(namespace))
            }
            (Some(prefix), None) => Err(incomplete_namespace(
                prefix,
                purrdf_sparql_results::NamespaceRefusal::MissingIri,
            )),
            (None, Some(iri)) => Err(incomplete_namespace(
                iri,
                purrdf_sparql_results::NamespaceRefusal::MissingPrefix,
            )),
        }
    }
}

fn incomplete_namespace(
    value: &str,
    refusal: fn(String) -> purrdf_sparql_results::NamespaceRefusal,
) -> PurrdfError {
    use purrdf_lex::allocation::{Memory, Resident};

    let diagnostic = Memory::new(&mut Resident)
        .string(value)
        .and_then(|value| {
            purrdf_core::RdfDiagnostic::from_native_error(
                "provenance-namespace",
                "provenance_prefix and provenance_iri must be both null or both non-null",
                refusal(value),
            )
        })
        .unwrap_or_else(Into::into);
    PurrdfError::from_owned_diagnostic_plain(PurrdfStatus::NullPointer, diagnostic)
}

/// Execute a SPARQL query and serialize the result to the SPARQL 1.1 Query
/// Results JSON format (SELECT and ASK) into `*out_buffer` (UTF-8). A
/// CONSTRUCT/DESCRIBE graph is rendered as N-Quads inside a documented
/// `{"graph": "..."}` envelope. The simple/robust path — no row cursor needed. The
/// query runs under the dataset's division policy (`purrdf_dataset_set_division_policy`).
///
/// The envelope carries EVERYTHING the result holds: the base quads, the RDF 1.2
/// statement layer (reifier declarations and annotations), and every row's named
/// graph. A `CONSTRUCT { GRAPH <g> { … } }` or a `DESCRIBE` over a TriG dataset is
/// therefore readable through this entry point without loss, and needs no loss
/// out-param, because nothing is dropped. A default-graph-only result is
/// byte-identical to the N-Triples this member used to hold: an N-Quads line with
/// no graph term IS the N-Triples line.
///
/// This is deliberately the WIDENING answer rather than the refusal
/// `purrdf_core::named_graph` supplies on the QUERY lane — the CLI's `query` and
/// `describe`, the wasm query surface, and Python's query results. Those three
/// refuse because their caller asked a QUESTION whose own text names the graph
/// (`CONSTRUCT { GRAPH <g> { … } }`) and then named a single-graph RDF syntax
/// (`turtle`, `RdfFormat.TURTLE`) to receive the answer in: the two halves of one
/// request contradict, and answering in a syntax that cannot hold the answer would
/// report a partial answer as a complete one. Here the caller names no RDF syntax at
/// all: `{"graph": …}` is PurRDF's own envelope member, not a W3C SPARQL-Results
/// member and not a selectable format. With no request to contradict, MAXIMAL
/// UTILITY makes carrying the graph strictly better than refusing — and refusing
/// would leave this ABI with no JSON path at all for a quad-template CONSTRUCT.
///
/// `purrdf_serialize` does NOT refuse, and is not a counter-example to any of that:
/// it is the TRANSCODE lane, where the caller hands over a dataset and a target
/// syntax and nothing in the request contradicts anything else in it. It FLATTENS —
/// every graph-scoped row is DROPPED, never folded into the default graph — and
/// charges the whole of that loss to `out_named_graph_rows_dropped`, the same
/// number the CLI's `convert` records as a `named-graph-rows-dropped` ledger entry,
/// wasm's `serializeWithLoss` returns as `namedGraphRowsDropped`, and Python's
/// `dump_with_loss` returns as `named_graph_rows_dropped`. No host refuses on that
/// lane. Two consequences a C caller must plan for: the count out-param is
/// independently nullable, so passing null DECLINES a report this call computes
/// either way; and a dataset whose rows are ALL graph-scoped flattens to a
/// well-formed EMPTY document with status `Ok`, which is the correct rendering of an
/// empty default graph and not an error. Use `purrdf_query` + `purrdf_serialize`
/// when a specific RDF media type is required, and READ
/// `out_named_graph_rows_dropped` when you do: it is the only place that lane says
/// what the media type could not hold.
///
/// `provenance_prefix`/`provenance_iri` (both nullable, both-or-neither) anchor the
/// additive `purrdf` provenance extension on a SELECT/ASK emission under that
/// `PREFIX`/`IRI`. Null leaves the output pure W3C SRJ, exactly as before these
/// parameters existed; a CONSTRUCT/DESCRIBE result never carries the extension
/// (it is not a SPARQL-results document). Read the extension back with
/// `purrdf_sparql_results::provenance_from_json` under the SAME namespace.
///
/// `now` supplies an exact `xsd:dateTime` lexical form, including its fractional
/// seconds and timezone. `entropy_seed` supplies an unsigned seed for `RAND`,
/// `UUID` and `STRUUID`; pointed zero is valid. Each null pointer independently
/// requests the native default for this execution. Both inputs are copied before
/// execution; no caller memory is retained by results. Malformed time returns
/// `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 returns `PURRDF_STATUS_INVALID_UTF8`.
///
/// # Safety
/// `now` must be null or a NUL-terminated UTF-8 C string live for the call.
/// `entropy_seed` must be null or point to a readable, aligned `uint64_t`.
/// `dataset` must be a live handle; `query` must be a NUL-terminated C string;
/// the out-params must be writable. `provenance_prefix`/`provenance_iri`, if non-null,
/// must be NUL-terminated UTF-8 C strings live for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_json(
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    provenance_prefix: *const c_char,
    provenance_iri: *const c_char,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_buffer: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_json_entry(
                &purrdf_validate::geo::STANDARD_PROFILE,
                "purrdf_query_json",
                dataset,
                query,
                base_iri,
                provenance_prefix,
                provenance_iri,
                std::ptr::null(),
                now,
                entropy_seed,
                out_receipt,
                out_buffer,
            )
        })
    }
}

/// [`purrdf_query_json`] under a caller-selected regular-expression law.
///
/// `regex_profile` is [`purrdf_query_xpath_regex`]'s: NULL is [`purrdf_query_json`]
/// unchanged, `xpath-2.0-2010-12-14` or `xpath-3.1-2017-03-21` selects that dated
/// XPath law, any other name is `PURRDF_STATUS_INVALID_ARGUMENT`, and a law's
/// resource refusal is `PURRDF_STATUS_REGEX_RESOURCE_ERROR` with no buffer written.
///
/// # Safety
/// As [`purrdf_query_json`]; `regex_profile` must be null or a NUL-terminated C
/// string live for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_json_xpath_regex(
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    provenance_prefix: *const c_char,
    provenance_iri: *const c_char,
    regex_profile: *const c_char,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_buffer: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_json_entry(
                &purrdf_validate::geo::STANDARD_PROFILE,
                "purrdf_query_json_xpath_regex",
                dataset,
                query,
                base_iri,
                provenance_prefix,
                provenance_iri,
                regex_profile,
                now,
                entropy_seed,
                out_receipt,
                out_buffer,
            )
        })
    }
}

/// The one body of [`purrdf_query_json`] and [`purrdf_query_json_xpath_regex`].
#[allow(
    clippy::too_many_arguments,
    reason = "the C entry points' inputs and outputs, passed through unchanged"
)]
unsafe fn query_json_entry(
    geo: &purrdf_validate::geo::GeoProfile,
    entry: &str,
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    provenance_prefix: *const c_char,
    provenance_iri: *const c_char,
    regex_profile: *const c_char,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_buffer: *mut *mut PurrdfBuffer,
) -> Result<PurrdfStatus, PurrdfError> {
    unsafe {
        if dataset.is_null() || query.is_null() || out_buffer.is_null() || out_receipt.is_null() {
            return Err(PurrdfError::new(
                PurrdfStatus::NullPointer,
                format!("null pointer argument to {entry}"),
            ));
        }
        let query_text = cstr_to_str(query)?;
        let namespace = decode_provenance_namespace(provenance_prefix, provenance_iri)?;
        let regex = decode_regex_profile(regex_profile)?;
        let coordinates = decode_coordinates(now, entropy_seed)?;
        let (result, receipt) = run_query(dataset, query, base_iri, regex, geo, &coordinates)?;
        // Delegate to the canonical SPARQL-Results serializer. An
        // empty `ResultProvenance` (no namespace supplied) yields byte-identical
        // pure W3C SRJ for SELECT/ASK; the CONSTRUCT-graph path is rendered by the
        // crate's wasm-clean rdf-core N-QUADS writer — graph slots and the RDF 1.2
        // statement layer included — and never carries the extension (`to_json`
        // only appends it for `Solutions`/`Boolean`; a `Graph` result serializes
        // as `{"graph": "..."}` regardless).
        let provenance = purrdf_validate::query::provenance(namespace.as_ref(), query_text);
        let outcome = purrdf_sparql_results::to_json(&result, &provenance, namespace.as_ref())
            .map_err(|e| {
                let message = format!("SPARQL results JSON serialization failed: {e}");
                let diagnostic =
                    purrdf_validate::native_error::diagnostic("sparql-results-serialize", e, None);
                PurrdfError::from_owned_diagnostic_with_message(
                    PurrdfStatus::QueryError,
                    diagnostic,
                    &message,
                )
                .with_execution_receipt(&purrdf_validate::query::execution_receipt_json(&receipt))
            })?;
        *out_buffer = into_handle(PurrdfBuffer::from(outcome.bytes));
        store_execution_receipt(out_receipt, &receipt);
        Ok(PurrdfStatus::Ok)
    }
}

/// Execute a SPARQL query under caller-supplied governors.
///
/// `*out_outcome` is a [`PurrdfQueryOutcomeKind`]. A complete outcome writes the ordinary
/// typed result and `partial.kind == NONE`. An exhausted outcome is still status `OK`:
/// `*out_evidence` names the trip, and `*out_partial` says whether the typed result is a
/// certain lower bound, an at-most upper bound, or withheld (`UNKNOWN`, `out_kind == -1`).
/// Result kinds retain `purrdf_query`'s `0` solutions / `1` graph / `2` boolean values.
/// The query runs under the dataset's division policy
/// (`purrdf_dataset_set_division_policy`); a numeric expression error it absorbs into an
/// unbound value is counted in the evidence's `expression_errors`.
///
/// `aggregate_namespace` (nullable) registers purrdf's first-party statistical aggregate
/// set under that IRI namespace, so the query text can call
/// `AGG(<{NAMESPACE}NAME>, args…)` for `MEDIAN`/`PERCENTILE`/`STDDEV`/`STDDEV_POP`/
/// `VARIANCE`/`VAR_POP`/`MODE`/`FIRST`/`LAST`/`TOPK`. Null leaves every one of the ten
/// names an ordinary unregistered custom-aggregate IRI, exactly as before this parameter
/// existed.
///
/// `now` supplies an exact `xsd:dateTime` lexical form, including its fractional
/// seconds and timezone. `entropy_seed` supplies an unsigned seed for `RAND`,
/// `UUID` and `STRUUID`; pointed zero is valid. Each null pointer independently
/// requests the native default for this execution. Both inputs are copied before
/// execution; no caller memory is retained by results. Malformed time returns
/// `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 returns `PURRDF_STATUS_INVALID_UTF8`.
///
/// # Safety
/// `now` must be null or a NUL-terminated UTF-8 C string live for the call.
/// `entropy_seed` must be null or point to a readable, aligned `uint64_t`.
/// `dataset`, `query`, and `governors` must remain live for the call. `out_outcome`,
/// `out_kind`, `out_evidence`, and `out_partial` must be writable. The shape-specific
/// result pointer must be writable when that shape is returned. Any enabled cancellation
/// handle must remain live until the call returns. `aggregate_namespace`, if non-null,
/// must be a NUL-terminated UTF-8 C string live for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_governed(
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    aggregate_namespace: *const c_char,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_evidence: *mut PurrdfGovernorEvidence,
    out_partial: *mut PurrdfPartialCertificate,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_governed_entry(
                &purrdf_validate::geo::STANDARD_PROFILE,
                "purrdf_query_governed",
                dataset,
                query,
                base_iri,
                aggregate_namespace,
                std::ptr::null(),
                governors,
                now,
                entropy_seed,
                out_receipt,
                out_outcome,
                out_kind,
                out_rows,
                out_graph,
                out_boolean,
                out_evidence,
                out_partial,
            )
        })
    }
}

/// [`purrdf_query_governed`] under a caller-selected regular-expression law.
///
/// `regex_profile` is [`purrdf_query_xpath_regex`]'s: NULL is
/// [`purrdf_query_governed`] unchanged, `xpath-2.0-2010-12-14` or
/// `xpath-3.1-2017-03-21` selects that dated XPath law, and any other name is
/// `PURRDF_STATUS_INVALID_ARGUMENT`. The law's own limits are independent of
/// `governors`: a governor trip is still status `OK` with its certificate, while a
/// law's resource refusal is `PURRDF_STATUS_REGEX_RESOURCE_ERROR` and leaves the
/// result kind `-1`.
///
/// # Safety
/// As [`purrdf_query_governed`]; `regex_profile` must be null or a NUL-terminated C
/// string live for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_governed_xpath_regex(
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    aggregate_namespace: *const c_char,
    regex_profile: *const c_char,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_evidence: *mut PurrdfGovernorEvidence,
    out_partial: *mut PurrdfPartialCertificate,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_governed_entry(
                &purrdf_validate::geo::STANDARD_PROFILE,
                "purrdf_query_governed_xpath_regex",
                dataset,
                query,
                base_iri,
                aggregate_namespace,
                regex_profile,
                governors,
                now,
                entropy_seed,
                out_receipt,
                out_outcome,
                out_kind,
                out_rows,
                out_graph,
                out_boolean,
                out_evidence,
                out_partial,
            )
        })
    }
}

/// The one body of [`purrdf_query_governed`] and [`purrdf_query_governed_xpath_regex`].
#[allow(
    clippy::too_many_arguments,
    reason = "the C entry points' inputs and outputs, passed through unchanged"
)]
unsafe fn query_governed_entry(
    geo: &purrdf_validate::geo::GeoProfile,
    entry: &str,
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    aggregate_namespace: *const c_char,
    regex_profile: *const c_char,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_evidence: *mut PurrdfGovernorEvidence,
    out_partial: *mut PurrdfPartialCertificate,
) -> Result<PurrdfStatus, PurrdfError> {
    unsafe {
        if dataset.is_null()
            || out_receipt.is_null()
            || query.is_null()
            || governors.is_null()
            || out_outcome.is_null()
            || out_kind.is_null()
            || out_evidence.is_null()
            || out_partial.is_null()
        {
            return Err(PurrdfError::new(
                PurrdfStatus::NullPointer,
                format!("null required pointer argument to {entry}"),
            ));
        }
        clear_result_outputs(out_kind, out_rows, out_graph, out_boolean);
        *out_partial = PurrdfPartialCertificate::none();

        let coordinates = decode_coordinates(now, entropy_seed)?;
        let query = cstr_to_str(query)?;
        let base_iri = opt_cstr_to_str(base_iri)?;
        let governors = decode_governors(governors)?;
        let aggregates = decode_aggregate_namespace(aggregate_namespace)?;
        let regex = decode_regex_profile(regex_profile)?;
        let env = aggregate_env(aggregates.as_ref())?;
        let capture = purrdf_validate::query::ExecutionReceiptCapture::default();
        let outcome = sparql_engine(regex)
            .query_governed_view(
                PurrdfDataset::handle(dataset).as_ref(),
                SparqlRequest {
                    query,
                    base_iri,
                    substitutions: &[],
                },
                &coordinates.apply(query_options(
                    QueryOptions::new()
                        .with_coordinate_observer(&capture)
                        .with_geo(geo)
                        .with_env(&env)
                        .with_division(PurrdfDataset::division(dataset)),
                    regex,
                )),
                &governors,
            )
            .map_err(|diagnostic| captured_error(query_error(diagnostic), &capture))?;

        let receipt = outcome.coordinates().clone();
        let (kind, evidence) = store_governed_query_outcome(
            outcome,
            out_kind,
            out_rows,
            out_graph,
            out_boolean,
            out_partial,
        )?;
        *out_outcome = kind as i32;
        *out_evidence = evidence;
        store_execution_receipt(out_receipt, &receipt);
        Ok(PurrdfStatus::Ok)
    }
}

/// Execute SPARQL over an explicitly named entailment closure under governors.
///
/// `regime` uses the shared spellings (`simple`, `rdf`, `rdfs`, `owl-rl`,
/// `owl-direct`, `rif`, `d`). `program` must be empty except for `rif`, where it is the
/// required RIF-in-XML document. On `COMPLETE` or `QUERY_BUDGET_EXHAUSTED`,
/// `*out_report` owns a byte-stable reasoning report (free with `purrdf_buffer_free`) and
/// the ordinary result/partial carriers describe phase two. On `CLOSURE_STOPPED`, no
/// query ran: result kind is `-1`, report is null, and `closure_trip` names the stop.
/// The query over the closure runs under `dataset`'s division policy
/// (`purrdf_dataset_set_division_policy`).
///
/// `aggregate_namespace` (nullable) behaves exactly as on [`purrdf_query_governed`]:
/// it registers purrdf's first-party statistical aggregate set under that IRI namespace
/// for the closure query's PARSE and its evaluation, so `AGG(<{NAMESPACE}NAME>, args…)`
/// reaches the entailment-aware lane exactly as it reaches the ordinary one. Null leaves
/// every one of the ten names an ordinary unregistered custom-aggregate IRI.
///
/// `import_iris`, `import_documents`, `import_count`, `premise_iris` and
/// `premise_iri_count` are `purrdf_entail_certain_answers`'s, and apply to `dataset`: OWL 2
/// defines an ontology's imports closure to BE the ontology, so the closure the query runs
/// over is materialized over the dataset merged with every N-Quads document the table
/// supplies, and the report then states `ontology-import-resolved`. An `owl:imports` the
/// table does not resolve, and the dataset does not already hold, fails the call naming it
/// — never a closure of a smaller premise — and so does a table entry the closure never
/// reaches. `import_count == 0` and `premise_iri_count == 0`, with NULL arrays, is the
/// ordinary "imports nothing" case.
///
/// `max_stored_facts` and `max_join_steps` are the closure's evaluation limits, exactly as
/// `purrdf_entail_materialize_to_nquads` takes them, for the `rdf`, `rdfs`, `owl-rl` and `d`
/// regimes: each may be NULL for the target's default or point at an exact limit. A closure
/// past one fails the call naming the limit, the numbers and this function's parameter
/// (`purrdf_query_entailment_governed's max_stored_facts`, …); the query governors price the
/// evaluation over the closure and never become a limit on it.
///
/// `now` supplies an exact `xsd:dateTime` lexical form, including its fractional
/// seconds and timezone. `entropy_seed` supplies an unsigned seed for `RAND`,
/// `UUID` and `STRUUID`; pointed zero is valid. Each null pointer independently
/// requests the native default for this execution. Both inputs are copied before
/// execution; no caller memory is retained by results. Malformed time returns
/// `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 returns `PURRDF_STATUS_INVALID_UTF8`.
///
/// # Safety
/// `now` must be null or a NUL-terminated UTF-8 C string live for the call.
/// `entropy_seed` must be null or point to a readable, aligned `uint64_t`.
/// All input strings and handles must remain live for the synchronous call. Required
/// out-pointers must be writable; any enabled cancellation handle must remain live until
/// return. Shape-specific result pointers are required when that shape is returned.
/// `aggregate_namespace`, if non-null, must be a NUL-terminated UTF-8 C string live for
/// the call. When `import_count` is non-zero, `import_iris` and `import_documents` must
/// each address at least `import_count` non-null, NUL-terminated C strings; when
/// `premise_iri_count` is non-zero, `premise_iris` must address that many.
/// `max_stored_facts`, `max_join_steps` and `max_term_arena_bytes` must each be null or readable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_entailment_governed(
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    regime: *const c_char,
    program: *const c_char,
    import_iris: *const *const c_char,
    import_documents: *const *const c_char,
    import_count: usize,
    premise_iris: *const *const c_char,
    premise_iri_count: usize,
    max_stored_facts: *const u64,
    max_join_steps: *const u64,
    max_term_arena_bytes: *const u64,
    aggregate_namespace: *const c_char,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_evidence: *mut PurrdfGovernedEntailmentEvidence,
    out_partial: *mut PurrdfPartialCertificate,
    out_report: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_entailment_governed_entry(
                &purrdf_validate::geo::STANDARD_PROFILE,
                "purrdf_query_entailment_governed",
                dataset,
                query,
                base_iri,
                regime,
                program,
                import_iris,
                import_documents,
                import_count,
                premise_iris,
                premise_iri_count,
                max_stored_facts,
                max_join_steps,
                max_term_arena_bytes,
                aggregate_namespace,
                std::ptr::null(),
                governors,
                now,
                entropy_seed,
                out_receipt,
                out_outcome,
                out_kind,
                out_rows,
                out_graph,
                out_boolean,
                out_evidence,
                out_partial,
                out_report,
            )
        })
    }
}

/// [`purrdf_query_entailment_governed`] under a caller-selected regular-expression law.
///
/// `regex_profile` is [`purrdf_query_xpath_regex`]'s and governs the query phase over
/// the closure: NULL is [`purrdf_query_entailment_governed`] unchanged,
/// `xpath-2.0-2010-12-14` or `xpath-3.1-2017-03-21` selects that dated XPath law, and
/// any other name is `PURRDF_STATUS_INVALID_ARGUMENT`. A law's resource refusal is
/// `PURRDF_STATUS_REGEX_RESOURCE_ERROR`, with no result and no report.
///
/// # Safety
/// As [`purrdf_query_entailment_governed`]; `regex_profile` must be null or a
/// NUL-terminated C string live for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_entailment_governed_xpath_regex(
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    regime: *const c_char,
    program: *const c_char,
    import_iris: *const *const c_char,
    import_documents: *const *const c_char,
    import_count: usize,
    premise_iris: *const *const c_char,
    premise_iri_count: usize,
    max_stored_facts: *const u64,
    max_join_steps: *const u64,
    max_term_arena_bytes: *const u64,
    aggregate_namespace: *const c_char,
    regex_profile: *const c_char,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_evidence: *mut PurrdfGovernedEntailmentEvidence,
    out_partial: *mut PurrdfPartialCertificate,
    out_report: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_entailment_governed_entry(
                &purrdf_validate::geo::STANDARD_PROFILE,
                "purrdf_query_entailment_governed_xpath_regex",
                dataset,
                query,
                base_iri,
                regime,
                program,
                import_iris,
                import_documents,
                import_count,
                premise_iris,
                premise_iri_count,
                max_stored_facts,
                max_join_steps,
                max_term_arena_bytes,
                aggregate_namespace,
                regex_profile,
                governors,
                now,
                entropy_seed,
                out_receipt,
                out_outcome,
                out_kind,
                out_rows,
                out_graph,
                out_boolean,
                out_evidence,
                out_partial,
                out_report,
            )
        })
    }
}

/// The one body of [`purrdf_query_entailment_governed`] and
/// [`purrdf_query_entailment_governed_xpath_regex`].
#[allow(
    clippy::too_many_arguments,
    reason = "the C entry points' inputs and outputs, passed through unchanged"
)]
unsafe fn query_entailment_governed_entry(
    geo: &purrdf_validate::geo::GeoProfile,
    entry: &str,
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    regime: *const c_char,
    program: *const c_char,
    import_iris: *const *const c_char,
    import_documents: *const *const c_char,
    import_count: usize,
    premise_iris: *const *const c_char,
    premise_iri_count: usize,
    max_stored_facts: *const u64,
    max_join_steps: *const u64,
    max_term_arena_bytes: *const u64,
    aggregate_namespace: *const c_char,
    regex_profile: *const c_char,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_evidence: *mut PurrdfGovernedEntailmentEvidence,
    out_partial: *mut PurrdfPartialCertificate,
    out_report: *mut *mut PurrdfBuffer,
) -> Result<PurrdfStatus, PurrdfError> {
    unsafe {
        if dataset.is_null()
            || out_receipt.is_null()
            || query.is_null()
            || regime.is_null()
            || program.is_null()
            || governors.is_null()
            || out_outcome.is_null()
            || out_kind.is_null()
            || out_evidence.is_null()
            || out_partial.is_null()
            || out_report.is_null()
        {
            return Err(PurrdfError::new(
                PurrdfStatus::NullPointer,
                format!("null required pointer argument to {entry}"),
            ));
        }
        clear_result_outputs(out_kind, out_rows, out_graph, out_boolean);
        *out_partial = PurrdfPartialCertificate::none();
        *out_report = std::ptr::null_mut();

        let coordinates = decode_coordinates(now, entropy_seed)?;
        let query = cstr_to_str(query)?;
        let base_iri = opt_cstr_to_str(base_iri)?;
        let regime = cstr_to_str(regime)?;
        let program = cstr_to_str(program)?;
        let plan = QueryEntailmentPlan::parse(regime, program).map_err(PurrdfError::reasoning)?;
        let imports = crate::entail::import_pairs(
            import_iris,
            import_documents,
            import_count,
            "purrdf_query_entailment_governed",
        )?;
        let premise_iris = crate::cstr_array(
            premise_iris,
            premise_iri_count,
            "premise_iris",
            "purrdf_query_entailment_governed",
        )?;
        let imports = purrdf_validate::premise_import_map(&imports, &premise_iris)
            .map_err(PurrdfError::reasoning)?;
        let limits =
            crate::entail::c_limits(max_stored_facts, max_join_steps, max_term_arena_bytes);
        let governors = decode_governors(governors)?;
        let aggregates = decode_aggregate_namespace(aggregate_namespace)?;
        let regex = decode_regex_profile(regex_profile)?;
        let env = aggregate_env(aggregates.as_ref())?;
        let capture = purrdf_validate::query::ExecutionReceiptCapture::default();
        let outcome = query_with_entailment_closure_governed(
            &sparql_engine(regex),
            PurrdfDataset::handle(dataset).as_ref(),
            SparqlRequest {
                query,
                base_iri,
                substitutions: &[],
            },
            &EntailmentClosure::new(plan.entailment(), &imports).with_limits(limits.eval_options()),
            &coordinates.apply(query_options(
                QueryOptions::new()
                    .with_coordinate_observer(&capture)
                    .with_geo(geo)
                    .with_env(&env)
                    .with_division(PurrdfDataset::division(dataset)),
                regex,
            )),
            // This surface registers no relation at all, so there is none to re-derive
            // over the closure — `NONE` is the accurate claim here, not a default.
            &ClosureRelations::NONE,
            &governors,
        )
        .map_err(|error| match error {
            purrdf_rs::ReasoningError::Query(diagnostic) => query_error(diagnostic),
            // Rendered by the shared boundary, so a passed evaluation limit names THIS
            // function's parameter rather than a Rust type the caller cannot reach.
            purrdf_rs::ReasoningError::Entailment(error) => {
                let error = purrdf_validate::regime::ReasoningError::entail(
                    purrdf_validate::regime::EntailContext::Regime {
                        spelling: regime.to_owned(),
                        host: purrdf_validate::RegimeHost::CAbi,
                        service: purrdf_validate::RegimeService::Query,
                    },
                    error,
                );
                let diagnostic = error.into_diagnostic();
                PurrdfError::from_owned_diagnostic_plain(PurrdfStatus::QueryError, diagnostic)
            }
            other => {
                let diagnostic =
                    purrdf_validate::native_error::diagnostic("reasoning-refused", other, None);
                PurrdfError::from_owned_diagnostic_plain(PurrdfStatus::QueryError, diagnostic)
            }
        })
        .map_err(|error| captured_error(error, &capture))?;

        match outcome {
            GovernedEntailment::Answered { outcome, report } => {
                let receipt = outcome.coordinates().clone();
                let (kind, query_evidence) = store_governed_query_outcome(
                    outcome,
                    out_kind,
                    out_rows,
                    out_graph,
                    out_boolean,
                    out_partial,
                )?;
                *out_outcome = match kind {
                    PurrdfQueryOutcomeKind::Complete => {
                        PurrdfEntailmentQueryOutcomeKind::Complete as i32
                    }
                    PurrdfQueryOutcomeKind::BudgetExhausted => {
                        PurrdfEntailmentQueryOutcomeKind::QueryBudgetExhausted as i32
                    }
                };
                *out_evidence = PurrdfGovernedEntailmentEvidence {
                    query_ran: 1,
                    reserved: [0; 7],
                    query: query_evidence,
                    closure_trip: PurrdfGovernorTrip::NONE,
                };
                *out_report = into_handle(PurrdfBuffer::from(
                    purrdf_validate::render_reasoning_report(&report).into_bytes(),
                ));
                store_execution_receipt(out_receipt, &receipt);
            }
            GovernedEntailment::ClosureStopped { tripped } => {
                store_execution_receipt(
                    out_receipt,
                    &purrdf_sparql_eval::QueryCoordinates::NotStarted,
                );
                *out_outcome = PurrdfEntailmentQueryOutcomeKind::ClosureStopped as i32;
                *out_evidence = PurrdfGovernedEntailmentEvidence {
                    query_ran: 0,
                    reserved: [0; 7],
                    query: PurrdfGovernorEvidence::EMPTY,
                    closure_trip: encode_trip(Some(tripped)),
                };
            }
            _ => {
                return Err(PurrdfError::new(
                    PurrdfStatus::QueryError,
                    "unsupported governed entailment outcome",
                ));
            }
        }
        Ok(PurrdfStatus::Ok)
    }
}

/// Apply one SPARQL UPDATE request under caller-supplied governors and an explicit
/// named-graph lifetime. `graph_existence` is
/// [`PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY`](crate::graph::PURRDF_GRAPH_EXISTENCE_REMEMBER_EMPTY)
/// or [`PURRDF_GRAPH_EXISTENCE_IMPLICIT`](crate::graph::PURRDF_GRAPH_EXISTENCE_IMPLICIT).
/// The former preserves empty slots through CLEAR and last-row deletion until DROP;
/// the latter opts out and ties graph lifetime to physical rows. Any other value
/// is `PURRDF_STATUS_INVALID_ARGUMENT` before reading the request or publishing
/// a dataset, outcome or evidence.
///
/// `*out_outcome` is a [`PurrdfUpdateOutcomeKind`]. On `APPLIED`, the dataset handle now
/// owns the new frozen snapshot. On `BUDGET_EXHAUSTED`, the handle retains the exact same
/// `Arc` and no mutation applied. Both outcomes return status `OK` plus evidence. An
/// enabled `MAX_ANSWERS` flag is invalid because UPDATE has no answer sequence. The request
/// runs under the dataset's division policy (`purrdf_dataset_set_division_policy`).
///
/// `aggregate_namespace` (nullable) behaves exactly as on [`purrdf_query_governed`],
/// reachable from a `DELETE`/`INSERT … WHERE` clause through a nested
/// `SELECT … GROUP BY` — the only place SPARQL UPDATE's grammar admits an aggregate.
///
/// `now` and `entropy_seed` are independently nullable: NULL selects a fresh native
/// default for this request, while a pointed zero supplies seed zero. Time uses the
/// exact native `xsd:dateTime` lexical form, retaining fractional seconds and timezone.
/// Supplied coordinates give the request one fixed time and one progressing random
/// stream across its operations. Omitted coordinates preserve native defaults. Inputs
/// are owned before execution; inserted values retain no caller memory.
/// Invalid time is `PURRDF_STATUS_INVALID_ARGUMENT`; invalid UTF-8 is
/// `PURRDF_STATUS_INVALID_UTF8`. A refusal leaves the dataset, outcome and evidence
/// unchanged, including when the request would otherwise mutate it.
///
/// # Safety
/// `dataset` must be a live, exclusively borrowed handle; `request` a NUL-terminated C
/// string; `governors` live for the call; and both output pointers writable. Any enabled
/// cancellation handle must remain live until the call returns. `aggregate_namespace`, if
/// non-null, must be a NUL-terminated UTF-8 C string live for the call. `now` must be
/// null or a NUL-terminated C string live for the call; `entropy_seed` must be null
/// or point to a readable, aligned `uint64_t` live for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_update_governed(
    dataset: *mut PurrdfDataset,
    request: *const c_char,
    base_iri: *const c_char,
    aggregate_namespace: *const c_char,
    graph_existence: i32,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_evidence: *mut PurrdfGovernorEvidence,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            update_governed_entry(
                &purrdf_validate::geo::STANDARD_PROFILE,
                "purrdf_update_governed",
                dataset,
                request,
                base_iri,
                aggregate_namespace,
                std::ptr::null(),
                graph_existence,
                governors,
                now,
                entropy_seed,
                out_receipt,
                out_outcome,
                out_evidence,
            )
        })
    }
}

/// [`purrdf_update_governed`] under a caller-selected regular-expression law.
///
/// `regex_profile` is [`purrdf_query_xpath_regex`]'s and governs every pattern
/// built-in the request's `WHERE` clauses and templates evaluate: NULL is
/// [`purrdf_update_governed`] unchanged, `xpath-2.0-2010-12-14` or
/// `xpath-3.1-2017-03-21` selects that dated XPath law, and any other name is
/// `PURRDF_STATUS_INVALID_ARGUMENT`. A law's resource refusal is
/// `PURRDF_STATUS_REGEX_RESOURCE_ERROR`, and the dataset handle keeps its snapshot:
/// no mutation applies.
///
/// # Safety
/// As [`purrdf_update_governed`]; `regex_profile` must be null or a NUL-terminated C
/// string live for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_update_governed_xpath_regex(
    dataset: *mut PurrdfDataset,
    request: *const c_char,
    base_iri: *const c_char,
    aggregate_namespace: *const c_char,
    regex_profile: *const c_char,
    graph_existence: i32,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_evidence: *mut PurrdfGovernorEvidence,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            update_governed_entry(
                &purrdf_validate::geo::STANDARD_PROFILE,
                "purrdf_update_governed_xpath_regex",
                dataset,
                request,
                base_iri,
                aggregate_namespace,
                regex_profile,
                graph_existence,
                governors,
                now,
                entropy_seed,
                out_receipt,
                out_outcome,
                out_evidence,
            )
        })
    }
}

/// The shared body of the governed UPDATE entry points, including geographic selection.
#[allow(
    clippy::too_many_arguments,
    reason = "the C entry points' inputs and outputs, passed through unchanged"
)]
unsafe fn update_governed_entry(
    geo: &purrdf_validate::geo::GeoProfile,
    entry: &str,
    dataset: *mut PurrdfDataset,
    request: *const c_char,
    base_iri: *const c_char,
    aggregate_namespace: *const c_char,
    regex_profile: *const c_char,
    graph_existence: i32,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_evidence: *mut PurrdfGovernorEvidence,
) -> Result<PurrdfStatus, PurrdfError> {
    unsafe {
        if dataset.is_null()
            || out_receipt.is_null()
            || request.is_null()
            || governors.is_null()
            || out_outcome.is_null()
            || out_evidence.is_null()
        {
            return Err(PurrdfError::new(
                PurrdfStatus::NullPointer,
                format!("null required pointer argument to {entry}"),
            ));
        }
        let graph_existence = crate::graph::decode_graph_existence(graph_existence, entry)?;
        let governors = decode_update_governors(governors)?;
        let request = cstr_to_str(request)?;
        let base_iri = opt_cstr_to_str(base_iri)?;
        let aggregates = decode_aggregate_namespace(aggregate_namespace)?;
        let regex = decode_regex_profile(regex_profile)?;
        let coordinates = decode_coordinates(now, entropy_seed)?;
        let env = aggregate_env(aggregates.as_ref())?;
        let division = PurrdfDataset::division(dataset);
        let capture = purrdf_validate::query::ExecutionReceiptCapture::default();
        let outcome = sparql_engine(regex)
            .update_governed_handle(
                &mut (*dataset).0,
                SparqlRequest {
                    query: request,
                    base_iri,
                    substitutions: &[],
                },
                &coordinates.apply(query_options(
                    QueryOptions::new()
                        .with_coordinate_observer(&capture)
                        .with_geo(geo)
                        .with_env(&env)
                        .with_division(division)
                        .with_graph_existence(graph_existence),
                    regex,
                )),
                &governors,
            )
            .map_err(|diagnostic| captured_error(query_error(diagnostic), &capture))?;
        let receipt = outcome.coordinates().clone();
        match outcome {
            GovernedUpdateOutcome::Applied { evidence, .. } => {
                *out_outcome = PurrdfUpdateOutcomeKind::Applied as i32;
                *out_evidence = encode_evidence(&evidence);
            }
            GovernedUpdateOutcome::BudgetExhausted { evidence, .. } => {
                *out_outcome = PurrdfUpdateOutcomeKind::BudgetExhausted as i32;
                *out_evidence = encode_evidence(&evidence);
            }
        }
        store_execution_receipt(out_receipt, &receipt);
        Ok(PurrdfStatus::Ok)
    }
}

/// The extension environment a query carrying `aggregates` is interpreted in.
///
/// One value rather than a loose registry: whether a predicate IRI in a query text
/// is a data edge or a relation call is decided by the environment the text is read
/// against, and a door that takes the registries separately is a door that can
/// forget one.
///
/// # Errors
///
/// A [`PurrdfError`] if a registered aggregate's declaration methods panic — deriving
/// the environment reads every declaration.
fn aggregate_env(
    aggregates: Option<&AggregateRegistry>,
) -> Result<purrdf_sparql_eval::ExtensionEnv<'static>, PurrdfError> {
    purrdf_sparql_eval::ExtensionEnv::over_aggregates(
        aggregates.cloned().unwrap_or(AggregateRegistry::EMPTY),
    )
    .map_err(|e| {
        PurrdfError::new(
            PurrdfStatus::QueryError,
            format!("extension environment: {e}"),
        )
    })
}

/// [`purrdf_query_xpath_regex`] with an explicit immutable geographic session.
/// A null session selects standard `CRS84`; `regex_profile` retains the original
/// dated-law selector, so both selections reach the same native query path.
///
/// # Safety
/// As [`purrdf_query_xpath_regex`]. A nonnull `geo` must remain live and immutable
/// for the entire call, including result preparation and execution.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_with_geo(
    geo: *const crate::geo::PurrdfGeoSession,
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    regex_profile: *const c_char,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_entry(
                crate::geo::profile(geo),
                "purrdf_query_with_geo",
                dataset,
                query,
                base_iri,
                regex_profile,
                now,
                entropy_seed,
                out_receipt,
                out_kind,
                out_rows,
                out_graph,
                out_boolean,
            )
        })
    }
}

/// [`purrdf_query_json_xpath_regex`] with an explicit immutable geographic session.
/// A null session selects standard `CRS84`; `regex_profile` retains the original
/// dated-law selector, so both selections reach the same native query path.
///
/// # Safety
/// As [`purrdf_query_json_xpath_regex`]. A nonnull `geo` must remain live and immutable
/// for the entire call, including result preparation and execution.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_json_with_geo(
    geo: *const crate::geo::PurrdfGeoSession,
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    provenance_prefix: *const c_char,
    provenance_iri: *const c_char,
    regex_profile: *const c_char,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_buffer: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_json_entry(
                crate::geo::profile(geo),
                "purrdf_query_json_with_geo",
                dataset,
                query,
                base_iri,
                provenance_prefix,
                provenance_iri,
                regex_profile,
                now,
                entropy_seed,
                out_receipt,
                out_buffer,
            )
        })
    }
}

/// [`purrdf_query_governed_xpath_regex`] with an explicit immutable geographic session.
/// A null session selects standard `CRS84`; `regex_profile` retains the original
/// dated-law selector, so both selections reach the same native query path.
///
/// # Safety
/// As [`purrdf_query_governed_xpath_regex`]. A nonnull `geo` must remain live and immutable
/// for the entire call, including result preparation and execution.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_governed_with_geo(
    geo: *const crate::geo::PurrdfGeoSession,
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    aggregate_namespace: *const c_char,
    regex_profile: *const c_char,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_evidence: *mut PurrdfGovernorEvidence,
    out_partial: *mut PurrdfPartialCertificate,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_governed_entry(
                crate::geo::profile(geo),
                "purrdf_query_governed_with_geo",
                dataset,
                query,
                base_iri,
                aggregate_namespace,
                regex_profile,
                governors,
                now,
                entropy_seed,
                out_receipt,
                out_outcome,
                out_kind,
                out_rows,
                out_graph,
                out_boolean,
                out_evidence,
                out_partial,
            )
        })
    }
}

/// [`purrdf_query_entailment_governed_xpath_regex`] with an explicit immutable geographic session.
/// A null session selects standard `CRS84`; `regex_profile` retains the original
/// dated-law selector, so both selections reach the same native query path.
///
/// # Safety
/// As [`purrdf_query_entailment_governed_xpath_regex`]. A nonnull `geo` must remain live and immutable
/// for the entire call, including result preparation and execution.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_entailment_governed_with_geo(
    geo: *const crate::geo::PurrdfGeoSession,
    dataset: *const PurrdfDataset,
    query: *const c_char,
    base_iri: *const c_char,
    regime: *const c_char,
    program: *const c_char,
    import_iris: *const *const c_char,
    import_documents: *const *const c_char,
    import_count: usize,
    premise_iris: *const *const c_char,
    premise_iri_count: usize,
    max_stored_facts: *const u64,
    max_join_steps: *const u64,
    max_term_arena_bytes: *const u64,
    aggregate_namespace: *const c_char,
    regex_profile: *const c_char,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_kind: *mut i32,
    out_rows: *mut *mut PurrdfRowCursor,
    out_graph: *mut *mut PurrdfDataset,
    out_boolean: *mut u8,
    out_evidence: *mut PurrdfGovernedEntailmentEvidence,
    out_partial: *mut PurrdfPartialCertificate,
    out_report: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            query_entailment_governed_entry(
                crate::geo::profile(geo),
                "purrdf_query_entailment_governed_with_geo",
                dataset,
                query,
                base_iri,
                regime,
                program,
                import_iris,
                import_documents,
                import_count,
                premise_iris,
                premise_iri_count,
                max_stored_facts,
                max_join_steps,
                max_term_arena_bytes,
                aggregate_namespace,
                regex_profile,
                governors,
                now,
                entropy_seed,
                out_receipt,
                out_outcome,
                out_kind,
                out_rows,
                out_graph,
                out_boolean,
                out_evidence,
                out_partial,
                out_report,
            )
        })
    }
}

/// [`purrdf_update_governed_xpath_regex`] with an explicit immutable geographic session.
/// A null session selects standard `CRS84`; `regex_profile` retains the original
/// dated-law selector, so both selections reach the same native query path.
///
/// # Safety
/// As [`purrdf_update_governed_xpath_regex`]. A nonnull `geo` must remain live and immutable
/// for the entire call, including result preparation and execution.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_update_governed_with_geo(
    geo: *const crate::geo::PurrdfGeoSession,
    dataset: *mut PurrdfDataset,
    request: *const c_char,
    base_iri: *const c_char,
    aggregate_namespace: *const c_char,
    regex_profile: *const c_char,
    graph_existence: i32,
    governors: *const PurrdfQueryGovernors,
    now: *const c_char,
    entropy_seed: *const u64,
    out_receipt: *mut *mut PurrdfBuffer,
    out_outcome: *mut i32,
    out_evidence: *mut PurrdfGovernorEvidence,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            update_governed_entry(
                crate::geo::profile(geo),
                "purrdf_update_governed_with_geo",
                dataset,
                request,
                base_iri,
                aggregate_namespace,
                regex_profile,
                graph_existence,
                governors,
                now,
                entropy_seed,
                out_receipt,
                out_outcome,
                out_evidence,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::mem::MaybeUninit;

    use purrdf_core::{RdfDatasetBuilder, RdfLiteral, TermValue};
    use purrdf_rs::SparqlEngine as _;

    use crate::buffer::{purrdf_buffer_data, purrdf_buffer_free};
    use crate::governor::{
        PurrdfGovernorFlag, PurrdfGovernorTripKind, PurrdfResourceDimension, PurrdfStopCause,
        purrdf_cancellation_cancel, purrdf_cancellation_free, purrdf_cancellation_new,
        purrdf_query_governors_init,
    };
    use crate::handles::purrdf_dataset_free;
    use crate::rowcursor::{purrdf_rowcursor_free, purrdf_rowcursor_next, purrdf_rowcursor_term};
    use crate::term::PurrdfTermView;

    use super::*;

    /// `NOW()` must report the real wall clock through the C ABI's engine.
    /// `year(NOW())` on any date after this crate existed is `>= 2025`; a
    /// frozen-epoch regression would yield `1970`.
    #[test]
    fn now_reports_the_real_wall_clock_year() {
        let dataset = RdfDatasetBuilder::new()
            .freeze()
            .expect("empty dataset freezes");
        let result = sparql_engine(None)
            .query(
                &dataset,
                SparqlRequest {
                    query: "SELECT (year(NOW()) AS ?y) WHERE {}",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .expect("query evaluates");
        let SparqlResult::Solutions { rows, .. } = result else {
            panic!("expected a SELECT solutions result");
        };
        assert_eq!(rows.len(), 1, "empty WHERE yields exactly one solution");
        let cell = rows[0][0].as_ref().expect("?y is bound");
        let TermValue::Literal { lexical_form, .. } = cell else {
            panic!("?y must be a literal, got {cell:?}");
        };
        let year: i64 = lexical_form
            .parse()
            .unwrap_or_else(|e| panic!("?y `{lexical_form}` must parse as an integer: {e}"));
        assert!(year >= 2025, "year(NOW()) = {year}, expected >= 2025");
    }

    mod coordinates;
    mod update_coordinates;

    /// The bytes of a buffer handle, read through `purrdf_buffer_data`, then the buffer freed.
    pub(super) fn take_buffer_text(buffer: *mut PurrdfBuffer) -> String {
        let mut ptr = std::ptr::null();
        let mut len = 0;
        assert_eq!(
            unsafe { purrdf_buffer_data(buffer, &raw mut ptr, &raw mut len) },
            PurrdfStatus::Ok as i32
        );
        let text = String::from_utf8(unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec())
            .expect("UTF-8 buffer");
        unsafe { purrdf_buffer_free(buffer) };
        text
    }

    fn initialized_governors() -> PurrdfQueryGovernors {
        let mut out = MaybeUninit::uninit();
        assert_eq!(unsafe { purrdf_query_governors_init(out.as_mut_ptr()) }, 0);
        unsafe { out.assume_init() }
    }

    /// A zero logical depth is a real limit, including in conflicting options.
    #[test]
    fn governor_conflict_keeps_the_zero_depth_in_native_fields() {
        let mut config = initialized_governors();
        config.enabled = PurrdfGovernorFlag::MaxUdfDepth as u32;
        // SAFETY: The initialized carrier lives through both reads and has no handles.
        assert!(unsafe { decode_governors(&raw const config) }.is_ok());
        config.enabled |= PurrdfGovernorFlag::UnlimitedUdfDepth as u32;
        let Err(error) = (unsafe { decode_governors(&raw const config) }) else {
            panic!("finite and unlimited depth are incompatible");
        };
        // SAFETY: The error owns its inspection bytes until the end of this scope.
        let ptr = unsafe { crate::error::purrdf_error_native_cause_json(&raw const error) };
        assert!(!ptr.is_null());
        let fields = purrdf_lex::json::record::read_document(
            unsafe { std::ffi::CStr::from_ptr(ptr) }.to_bytes(),
        )
        .expect("native fields");
        assert_eq!(
            fields["code"].as_str(),
            Some("governor-parts-udf-depth-conflict")
        );
        assert_eq!(fields["fields"]["limit"]["kind"].as_str(), Some("unsigned"));
        assert_eq!(fields["fields"]["limit"]["value"].as_str(), Some("0"));
    }

    fn query_dataset() -> *mut PurrdfDataset {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = builder.intern_iri("http://example.org/p").unwrap();
        for index in 0..3 {
            let subject = builder
                .intern_iri(&format!("http://example.org/s{index}"))
                .unwrap();
            let object = builder
                .intern_iri(&format!("http://example.org/o{index}"))
                .unwrap();
            builder.push_quad(subject, predicate, object, None).unwrap();
        }
        into_handle(PurrdfDataset::new(builder.freeze().expect("freeze")))
    }

    fn entailment_dataset() -> *mut PurrdfDataset {
        let mut builder = RdfDatasetBuilder::new();
        let rdf_type = builder
            .intern_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type")
            .unwrap();
        let subclass = builder
            .intern_iri("http://www.w3.org/2000/01/rdf-schema#subClassOf")
            .unwrap();
        let cat = builder.intern_iri("http://example.org/Cat").unwrap();
        let animal = builder.intern_iri("http://example.org/Animal").unwrap();
        let tom = builder.intern_iri("http://example.org/tom").unwrap();
        builder.push_quad(cat, subclass, animal, None).unwrap();
        builder.push_quad(tom, rdf_type, cat, None).unwrap();
        into_handle(PurrdfDataset::new(builder.freeze().expect("freeze")))
    }

    #[test]
    fn governed_query_carries_partial_certificate_and_evidence() {
        let dataset = query_dataset();
        let query =
            CString::new("SELECT ?s ?o (NOW() AS ?clock) WHERE { ?s <http://example.org/p> ?o }")
                .expect("query C string");
        let mut governors = initialized_governors();
        governors.enabled = PurrdfGovernorFlag::MaxAnswers as u32;
        governors.max_answers = 1;

        let mut outcome = -1;
        let mut kind = KIND_NONE;
        let mut rows = std::ptr::null_mut();
        let mut graph = std::ptr::null_mut();
        let mut boolean = 0;
        let mut evidence = MaybeUninit::uninit();
        let mut partial = MaybeUninit::uninit();
        let mut error = std::ptr::null_mut();
        let status = unsafe {
            purrdf_query_governed(
                dataset,
                query.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                &raw const governors,
                c"2020-01-02T03:04:05Z".as_ptr(),
                &0,
                &mut crate::receipt::Output::default().0,
                &raw mut outcome,
                &raw mut kind,
                &raw mut rows,
                &raw mut graph,
                &raw mut boolean,
                evidence.as_mut_ptr(),
                partial.as_mut_ptr(),
                &raw mut error,
            )
        };
        assert_eq!(status, PurrdfStatus::Ok as i32);
        assert!(error.is_null());
        assert_eq!(outcome, PurrdfQueryOutcomeKind::BudgetExhausted as i32);
        assert_eq!(kind, KIND_SOLUTIONS);
        assert!(graph.is_null());

        let evidence = unsafe { evidence.assume_init() };
        assert_eq!(evidence.trip.kind, PurrdfGovernorTripKind::Budget as i32);
        assert_eq!(
            evidence.trip.dimension,
            PurrdfResourceDimension::AnswerRows as i32
        );
        assert_eq!(evidence.trip.limit, 1);
        assert_eq!(evidence.trip.consumed, 2);

        let partial = unsafe { partial.assume_init() };
        assert_eq!(partial.kind, PurrdfPartialKind::Certain as i32);
        assert_eq!(partial.positional_prefix, 1);
        let mut count = 0;
        loop {
            match unsafe { purrdf_rowcursor_next(rows) } {
                status if status == PurrdfStatus::Ok as i32 => {
                    count += 1;
                    let mut term = PurrdfTermView::empty();
                    let mut bound = 0;
                    assert_eq!(
                        unsafe { purrdf_rowcursor_term(rows, 2, &raw mut term, &raw mut bound) },
                        0
                    );
                    assert_eq!(bound, 1);
                    assert_eq!(
                        unsafe { term.lexical.as_str() }.expect("clock UTF-8"),
                        "2020-01-02T03:04:05Z"
                    );
                }
                status if status == PurrdfStatus::CursorExhausted as i32 => break,
                status => panic!("unexpected row-cursor status {status}"),
            }
        }
        assert_eq!(count, 1);

        unsafe {
            purrdf_rowcursor_free(rows);
            purrdf_dataset_free(dataset);
        }
    }

    #[test]
    fn governed_entailment_query_carries_answer_and_report() {
        let dataset = entailment_dataset();
        let query = CString::new(
            "SELECT ?x WHERE { ?x <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
             <http://example.org/Animal> }",
        )
        .expect("query");
        let regime = CString::new("rdfs").expect("regime");
        let program = CString::new("").expect("program");
        let governors = initialized_governors();
        let mut outcome = -1;
        let mut kind = KIND_NONE;
        let mut rows = std::ptr::null_mut();
        let mut evidence = MaybeUninit::uninit();
        let mut partial = MaybeUninit::uninit();
        let mut report = std::ptr::null_mut();
        let mut error = std::ptr::null_mut();

        let status = unsafe {
            purrdf_query_entailment_governed(
                dataset,
                query.as_ptr(),
                std::ptr::null(),
                regime.as_ptr(),
                program.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                &raw const governors,
                std::ptr::null(),
                std::ptr::null(),
                &mut crate::receipt::Output::default().0,
                &raw mut outcome,
                &raw mut kind,
                &raw mut rows,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                evidence.as_mut_ptr(),
                partial.as_mut_ptr(),
                &raw mut report,
                &raw mut error,
            )
        };
        assert_eq!(status, PurrdfStatus::Ok as i32);
        assert!(error.is_null());
        assert_eq!(outcome, PurrdfEntailmentQueryOutcomeKind::Complete as i32);
        assert_eq!(kind, KIND_SOLUTIONS);
        let evidence = unsafe { evidence.assume_init() };
        assert_eq!(evidence.query_ran, 1);
        assert_eq!(
            evidence.closure_trip.kind,
            PurrdfGovernorTripKind::None as i32
        );
        assert!(!report.is_null());
        let mut ptr = std::ptr::null();
        let mut len = 0;
        assert_eq!(
            unsafe { purrdf_buffer_data(report, &raw mut ptr, &raw mut len) },
            PurrdfStatus::Ok as i32
        );
        let report_text = std::str::from_utf8(unsafe { std::slice::from_raw_parts(ptr, len) })
            .expect("UTF-8 report");
        assert!(report_text.starts_with("purrdf-reasoning-report 4\n"));
        assert!(report_text.contains("\nregime rdfs\n"));

        unsafe {
            purrdf_buffer_free(report);
            purrdf_rowcursor_free(rows);
            purrdf_dataset_free(dataset);
        }
    }

    /// An importing dataset: `ex:o a owl:Ontology ; owl:imports ex:schema . ex:tom a ex:Cat .`
    fn importing_dataset() -> *mut PurrdfDataset {
        let mut builder = RdfDatasetBuilder::new();
        let rdf_type = builder
            .intern_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type")
            .unwrap();
        let ontology = builder.intern_iri("http://example.org/o").unwrap();
        let owl_ontology = builder
            .intern_iri("http://www.w3.org/2002/07/owl#Ontology")
            .unwrap();
        let imports = builder
            .intern_iri("http://www.w3.org/2002/07/owl#imports")
            .unwrap();
        let schema = builder.intern_iri("http://example.org/schema").unwrap();
        let cat = builder.intern_iri("http://example.org/Cat").unwrap();
        let tom = builder.intern_iri("http://example.org/tom").unwrap();
        builder
            .push_quad(ontology, rdf_type, owl_ontology, None)
            .unwrap();
        builder.push_quad(ontology, imports, schema, None).unwrap();
        builder.push_quad(tom, rdf_type, cat, None).unwrap();
        into_handle(PurrdfDataset::new(builder.freeze().expect("freeze")))
    }

    /// Run `ASK { ex:tom a ex:Animal }` under `rdfs` over `dataset` with a one-entry import
    /// table (`count` of it passed), returning the boolean or the error's message.
    fn ask_animal_over_imports(dataset: *mut PurrdfDataset, count: usize) -> Result<bool, String> {
        let query = CString::new(
            "ASK { <http://example.org/tom> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
             <http://example.org/Animal> }",
        )
        .expect("query");
        let regime = CString::new("rdfs").expect("regime");
        let program = CString::new("").expect("program");
        let iri = CString::new("http://example.org/schema").expect("iri");
        let schema = CString::new(
            "<http://example.org/Cat> <http://www.w3.org/2000/01/rdf-schema#subClassOf> \
             <http://example.org/Animal> .\n",
        )
        .expect("schema");
        let iris: [*const c_char; 1] = [iri.as_ptr()];
        let documents: [*const c_char; 1] = [schema.as_ptr()];
        let governors = initialized_governors();
        let mut outcome = -1;
        let mut kind = KIND_NONE;
        let mut boolean = 0_u8;
        let mut evidence = MaybeUninit::uninit();
        let mut partial = MaybeUninit::uninit();
        let mut report = std::ptr::null_mut();
        let mut error = std::ptr::null_mut();
        let status = unsafe {
            purrdf_query_entailment_governed(
                dataset,
                query.as_ptr(),
                std::ptr::null(),
                regime.as_ptr(),
                program.as_ptr(),
                iris.as_ptr(),
                documents.as_ptr(),
                count,
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                &raw const governors,
                std::ptr::null(),
                std::ptr::null(),
                &mut crate::receipt::Output::default().0,
                &raw mut outcome,
                &raw mut kind,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut boolean,
                evidence.as_mut_ptr(),
                partial.as_mut_ptr(),
                &raw mut report,
                &raw mut error,
            )
        };
        if status != PurrdfStatus::Ok as i32 {
            assert!(!error.is_null());
            let message = unsafe {
                std::ffi::CStr::from_ptr(crate::error::purrdf_error_message(error))
                    .to_string_lossy()
                    .into_owned()
            };
            unsafe { crate::error::purrdf_error_free(error) };
            return Err(message);
        }
        assert_eq!(kind, KIND_BOOLEAN);
        unsafe { purrdf_buffer_free(report) };
        Ok(boolean == 1)
    }

    /// The governed entailment query takes the closure's evaluation limits: one join step is
    /// refused naming this function's parameter, and the neighbour with the limit raised
    /// answers.
    #[test]
    fn governed_entailment_query_takes_the_evaluation_limits() {
        let dataset = entailment_dataset();
        let query = CString::new("ASK { ?s ?p ?o }").expect("query");
        let regime = CString::new("owl-rl").expect("regime");
        let program = CString::new("").expect("program");
        let governors = initialized_governors();
        let run = |steps: u64| {
            let mut outcome = -1;
            let mut kind = KIND_NONE;
            let mut boolean = 0_u8;
            let mut evidence = MaybeUninit::uninit();
            let mut partial = MaybeUninit::uninit();
            let mut report = std::ptr::null_mut();
            let mut error = std::ptr::null_mut();
            let status = unsafe {
                purrdf_query_entailment_governed(
                    dataset,
                    query.as_ptr(),
                    std::ptr::null(),
                    regime.as_ptr(),
                    program.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    std::ptr::from_ref(&steps),
                    std::ptr::null(),
                    std::ptr::null(),
                    &raw const governors,
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut crate::receipt::Output::default().0,
                    &raw mut outcome,
                    &raw mut kind,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut boolean,
                    evidence.as_mut_ptr(),
                    partial.as_mut_ptr(),
                    &raw mut report,
                    &raw mut error,
                )
            };
            if status == PurrdfStatus::Ok as i32 {
                unsafe { purrdf_buffer_free(report) };
                return Ok(boolean == 1);
            }
            let message = unsafe {
                std::ffi::CStr::from_ptr(crate::error::purrdf_error_message(error))
                    .to_string_lossy()
                    .into_owned()
            };
            unsafe { crate::error::purrdf_error_free(error) };
            Err(message)
        };
        let refused = run(1).expect_err("one join step");
        assert!(
            refused.contains("evaluation exceeded the join-step limit: ")
                && refused
                    .ends_with("raise it with purrdf_query_entailment_governed's max_join_steps"),
            "{refused}"
        );
        assert!(run(1_048_576).expect("the default, stated"));
        unsafe { purrdf_dataset_free(dataset) };
    }

    /// The governed entailment query closes over the dataset's `owl:imports` closure: the
    /// importing dataset is refused with no table and answers `true` — a conclusion only
    /// the imported schema licenses — with it; a dataset that imports nothing refuses the
    /// same table as unreached, and answers with the empty one.
    #[test]
    fn governed_entailment_query_resolves_the_import_table() {
        let importing = importing_dataset();
        let refused = ask_animal_over_imports(importing, 0).expect_err("an unresolved import");
        assert!(refused.contains("http://example.org/schema"), "{refused}");
        assert!(ask_animal_over_imports(importing, 1).expect("resolves"));
        unsafe { purrdf_dataset_free(importing) };

        let plain = entailment_dataset();
        let unreached = ask_animal_over_imports(plain, 1).expect_err("an unreached entry");
        assert!(
            unreached.contains("http://example.org/schema"),
            "{unreached}"
        );
        assert!(ask_animal_over_imports(plain, 0).expect("imports nothing"));
        unsafe { purrdf_dataset_free(plain) };
    }

    #[test]
    fn governed_entailment_query_exposes_a_closure_stop_without_report() {
        let dataset = entailment_dataset();
        let query = CString::new("ASK { ?s ?p ?o }").expect("query");
        let regime = CString::new("rdfs").expect("regime");
        let program = CString::new("").expect("program");
        let mut governors = initialized_governors();
        governors.enabled = PurrdfGovernorFlag::DeadlineMillis as u32;
        governors.deadline_millis = 0;
        let mut outcome = -1;
        let mut kind = KIND_NONE;
        let mut evidence = MaybeUninit::uninit();
        let mut partial = MaybeUninit::uninit();
        let mut report = std::ptr::null_mut();
        let mut error = std::ptr::null_mut();

        let status = unsafe {
            purrdf_query_entailment_governed(
                dataset,
                query.as_ptr(),
                std::ptr::null(),
                regime.as_ptr(),
                program.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                &raw const governors,
                std::ptr::null(),
                std::ptr::null(),
                &mut crate::receipt::Output::default().0,
                &raw mut outcome,
                &raw mut kind,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                evidence.as_mut_ptr(),
                partial.as_mut_ptr(),
                &raw mut report,
                &raw mut error,
            )
        };
        assert_eq!(status, PurrdfStatus::Ok as i32);
        assert!(error.is_null());
        assert_eq!(
            outcome,
            PurrdfEntailmentQueryOutcomeKind::ClosureStopped as i32
        );
        assert_eq!(kind, KIND_NONE);
        assert!(report.is_null());
        let evidence = unsafe { evidence.assume_init() };
        assert_eq!(evidence.query_ran, 0);
        assert_eq!(
            evidence.closure_trip.kind,
            PurrdfGovernorTripKind::Stopped as i32
        );
        assert_eq!(
            evidence.closure_trip.stop_cause,
            PurrdfStopCause::Deadline as i32
        );

        unsafe { purrdf_dataset_free(dataset) };
    }

    /// Three cats, each `rdfs:subClassOf`-entailed to be an `Animal`, carrying distinct
    /// `ex:weight` literals (1, 2, 3) — `MEDIAN` over the entailed `?s a Animal` binding
    /// folds to `2`.
    fn entailed_median_dataset() -> *mut PurrdfDataset {
        let mut builder = RdfDatasetBuilder::new();
        let rdf_type = builder
            .intern_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type")
            .unwrap();
        let subclass = builder
            .intern_iri("http://www.w3.org/2000/01/rdf-schema#subClassOf")
            .unwrap();
        let weight = builder.intern_iri("http://example.org/weight").unwrap();
        let cat = builder.intern_iri("http://example.org/Cat").unwrap();
        let animal = builder.intern_iri("http://example.org/Animal").unwrap();
        builder.push_quad(cat, subclass, animal, None).unwrap();
        for (name, value) in [("tom", 1_i64), ("felix", 2), ("garfield", 3)] {
            let subject = builder
                .intern_iri(&format!("http://example.org/{name}"))
                .unwrap();
            builder.push_quad(subject, rdf_type, cat, None).unwrap();
            let literal = builder
                .intern_literal(RdfLiteral::typed(
                    value.to_string(),
                    "http://www.w3.org/2001/XMLSchema#integer",
                ))
                .unwrap();
            builder.push_quad(subject, weight, literal, None).unwrap();
        }
        into_handle(PurrdfDataset::new(builder.freeze().expect("freeze")))
    }

    /// End-to-end: `purrdf_query_entailment_governed`'s `aggregate_namespace` parameter
    /// reaches `MEDIAN` over bindings the RDFS closure itself produced. Before this
    /// parameter existed, the entailment-aware C ABI lane passed empty query options
    /// unconditionally, so no statistical aggregate could ever be registered on it,
    /// unlike `purrdf_query_governed`.
    #[test]
    fn aggregate_namespace_computes_median_through_entailment_governed_query() {
        const NS: &str = "https://example.org/agg#";
        let dataset = entailed_median_dataset();
        let query = CString::new(
            "PREFIX ex: <http://example.org/> \
             SELECT (AGG(<https://example.org/agg#MEDIAN>, ?w) AS ?m) \
             WHERE { ?s a ex:Animal . ?s ex:weight ?w }",
        )
        .expect("query");
        let regime = CString::new("rdfs").expect("regime");
        let program = CString::new("").expect("program");
        let namespace = CString::new(NS).expect("namespace C string");
        let governors = initialized_governors();
        let mut outcome = -1;
        let mut kind = KIND_NONE;
        let mut rows = std::ptr::null_mut();
        let mut evidence = MaybeUninit::uninit();
        let mut partial = MaybeUninit::uninit();
        let mut report = std::ptr::null_mut();
        let mut error = std::ptr::null_mut();

        let status = unsafe {
            purrdf_query_entailment_governed(
                dataset,
                query.as_ptr(),
                std::ptr::null(),
                regime.as_ptr(),
                program.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                namespace.as_ptr(),
                &raw const governors,
                std::ptr::null(),
                std::ptr::null(),
                &mut crate::receipt::Output::default().0,
                &raw mut outcome,
                &raw mut kind,
                &raw mut rows,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                evidence.as_mut_ptr(),
                partial.as_mut_ptr(),
                &raw mut report,
                &raw mut error,
            )
        };
        assert_eq!(status, PurrdfStatus::Ok as i32, "status");
        assert!(error.is_null(), "no error");
        assert_eq!(outcome, PurrdfEntailmentQueryOutcomeKind::Complete as i32);
        assert_eq!(kind, KIND_SOLUTIONS);
        assert!(!report.is_null());

        assert_eq!(
            unsafe { purrdf_rowcursor_next(rows) },
            PurrdfStatus::Ok as i32
        );
        let mut view = MaybeUninit::<PurrdfTermView>::uninit();
        let mut bound = 0u8;
        assert_eq!(
            unsafe { purrdf_rowcursor_term(rows, 0, view.as_mut_ptr(), &raw mut bound) },
            PurrdfStatus::Ok as i32
        );
        assert_eq!(bound, 1, "?m is bound");
        let view = unsafe { view.assume_init() };
        let lexical = unsafe { view.lexical.as_str() }.expect("UTF-8 lexical form");
        assert_eq!(
            lexical, "2.0",
            "MEDIAN of the entailed {{1, 2, 3}} is the computed decimal 2.0"
        );

        unsafe {
            purrdf_buffer_free(report);
            purrdf_rowcursor_free(rows);
            purrdf_dataset_free(dataset);
        }
    }

    #[test]
    fn governed_update_trip_preserves_the_exact_dataset_arc() {
        let dataset = query_dataset();
        let before = unsafe { (*dataset).0.clone() };
        let request = CString::new(
            "INSERT DATA { <http://example.org/new> <http://example.org/p> \
             <http://example.org/value> }",
        )
        .expect("update C string");
        let mut governors = initialized_governors();
        governors.enabled = PurrdfGovernorFlag::Fuel as u32;
        governors.fuel = 0;
        let mut outcome = -1;
        let mut evidence = MaybeUninit::uninit();
        let mut error = std::ptr::null_mut();

        let status = unsafe {
            purrdf_update_governed(
                dataset,
                request.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                crate::graph::PURRDF_GRAPH_EXISTENCE_IMPLICIT,
                &raw const governors,
                c"2020-01-02T03:04:05.1234567890123456789Z".as_ptr(),
                &0u64,
                &mut crate::receipt::Output::default().0,
                &raw mut outcome,
                evidence.as_mut_ptr(),
                &raw mut error,
            )
        };
        assert_eq!(status, PurrdfStatus::Ok as i32);
        assert!(error.is_null());
        assert_eq!(outcome, PurrdfUpdateOutcomeKind::BudgetExhausted as i32);
        assert!(unsafe { std::ptr::eq(before.as_ref(), (*dataset).0.as_ref()) });
        assert_eq!(unsafe { (*dataset).0.quad_count() }, 3);
        let evidence = unsafe { evidence.assume_init() };
        assert_eq!(
            evidence.trip.dimension,
            PurrdfResourceDimension::Fuel as i32
        );

        unsafe { purrdf_dataset_free(dataset) };
    }

    #[test]
    fn governed_query_observes_a_prefired_c_cancellation() {
        let dataset = query_dataset();
        let query = CString::new("SELECT * WHERE { ?s ?p ?o }").expect("query C string");
        let mut cancellation = std::ptr::null_mut();
        assert_eq!(unsafe { purrdf_cancellation_new(&raw mut cancellation) }, 0);
        assert_eq!(unsafe { purrdf_cancellation_cancel(cancellation) }, 0);
        let mut governors = initialized_governors();
        governors.enabled = PurrdfGovernorFlag::Cancellation as u32;
        governors.cancellation = cancellation;

        let mut outcome = -1;
        let mut kind = KIND_NONE;
        let mut rows = std::ptr::null_mut();
        let mut evidence = MaybeUninit::uninit();
        let mut partial = MaybeUninit::uninit();
        let mut error = std::ptr::null_mut();
        let status = unsafe {
            purrdf_query_governed(
                dataset,
                query.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                &raw const governors,
                std::ptr::null(),
                std::ptr::null(),
                &mut crate::receipt::Output::default().0,
                &raw mut outcome,
                &raw mut kind,
                &raw mut rows,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                evidence.as_mut_ptr(),
                partial.as_mut_ptr(),
                &raw mut error,
            )
        };
        assert_eq!(status, PurrdfStatus::Ok as i32);
        assert!(error.is_null());
        assert_eq!(outcome, PurrdfQueryOutcomeKind::BudgetExhausted as i32);
        let evidence = unsafe { evidence.assume_init() };
        assert_eq!(evidence.trip.kind, PurrdfGovernorTripKind::Stopped as i32);
        assert_eq!(evidence.trip.stop_cause, PurrdfStopCause::Cancelled as i32);

        unsafe {
            purrdf_rowcursor_free(rows);
            purrdf_cancellation_free(cancellation);
            purrdf_dataset_free(dataset);
        }
    }

    /// Three `xsd:integer` values (1, 2, 3) on distinct subjects under one predicate —
    /// the fixture `MEDIAN` folds to the value `2`.
    fn median_dataset() -> *mut PurrdfDataset {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = builder.intern_iri("http://example.org/value").unwrap();
        for value in [1_i64, 2, 3] {
            let subject = builder
                .intern_iri(&format!("http://example.org/s{value}"))
                .unwrap();
            let object = builder
                .intern_literal(RdfLiteral::typed(
                    value.to_string(),
                    "http://www.w3.org/2001/XMLSchema#integer",
                ))
                .unwrap();
            builder.push_quad(subject, predicate, object, None).unwrap();
        }
        into_handle(PurrdfDataset::new(builder.freeze().expect("freeze")))
    }

    /// End-to-end: `purrdf_query_governed`'s `aggregate_namespace` parameter actually
    /// registers and COMPUTES `MEDIAN` through the C ABI — not merely that the
    /// parameter parses. This is the reachability gap this parameter closes: before it
    /// existed, `AggregateRegistry::register_statistical_aggregates` was reachable only
    /// by embedding the Rust engine directly.
    #[test]
    fn aggregate_namespace_computes_median_through_the_c_abi() {
        const NS: &str = "https://example.org/agg#";
        let dataset = median_dataset();
        let query = CString::new(
            "PREFIX ex: <http://example.org/> \
             SELECT (AGG(<https://example.org/agg#MEDIAN>, ?v) AS ?m) \
             WHERE { ?s ex:value ?v }",
        )
        .expect("query C string");
        let namespace = CString::new(NS).expect("namespace C string");
        let governors = initialized_governors();

        let mut outcome = -1;
        let mut kind = KIND_NONE;
        let mut rows = std::ptr::null_mut();
        let mut evidence = MaybeUninit::uninit();
        let mut partial = MaybeUninit::uninit();
        let mut error = std::ptr::null_mut();
        let status = unsafe {
            purrdf_query_governed(
                dataset,
                query.as_ptr(),
                std::ptr::null(),
                namespace.as_ptr(),
                &raw const governors,
                std::ptr::null(),
                std::ptr::null(),
                &mut crate::receipt::Output::default().0,
                &raw mut outcome,
                &raw mut kind,
                &raw mut rows,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                evidence.as_mut_ptr(),
                partial.as_mut_ptr(),
                &raw mut error,
            )
        };
        assert_eq!(status, PurrdfStatus::Ok as i32, "status");
        assert!(error.is_null(), "no error");
        assert_eq!(outcome, PurrdfQueryOutcomeKind::Complete as i32);
        assert_eq!(kind, KIND_SOLUTIONS);

        assert_eq!(
            unsafe { purrdf_rowcursor_next(rows) },
            PurrdfStatus::Ok as i32
        );
        let mut view = MaybeUninit::<PurrdfTermView>::uninit();
        let mut bound = 0u8;
        assert_eq!(
            unsafe { purrdf_rowcursor_term(rows, 0, view.as_mut_ptr(), &raw mut bound) },
            PurrdfStatus::Ok as i32
        );
        assert_eq!(bound, 1, "?m is bound");
        let view = unsafe { view.assume_init() };
        let lexical = unsafe { view.lexical.as_str() }.expect("UTF-8 lexical form");
        assert_eq!(
            lexical, "2.0",
            "MEDIAN of {{1, 2, 3}} is the computed decimal 2.0"
        );

        unsafe {
            purrdf_rowcursor_free(rows);
            purrdf_dataset_free(dataset);
        }
    }

    /// Regression: the namespace stays caller-supplied with no fabricated default —
    /// omitting `aggregate_namespace` (a null pointer) leaves the ten statistical names
    /// unregistered, and the SAME typed error an ordinary unregistered custom-aggregate
    /// IRI already produces surfaces here, unchanged.
    #[test]
    fn omitted_aggregate_namespace_leaves_the_statistical_set_unregistered() {
        let dataset = median_dataset();
        let query = CString::new(
            "PREFIX ex: <http://example.org/> \
             SELECT (AGG(<https://example.org/agg#MEDIAN>, ?v) AS ?m) \
             WHERE { ?s ex:value ?v }",
        )
        .expect("query C string");
        let governors = initialized_governors();

        let mut outcome = -1;
        let mut kind = KIND_NONE;
        let mut rows = std::ptr::null_mut();
        let mut evidence = MaybeUninit::uninit();
        let mut partial = MaybeUninit::uninit();
        let mut error = std::ptr::null_mut();
        let status = unsafe {
            purrdf_query_governed(
                dataset,
                query.as_ptr(),
                std::ptr::null(),
                std::ptr::null(), // no aggregate_namespace
                &raw const governors,
                std::ptr::null(),
                std::ptr::null(),
                &mut crate::receipt::Output::default().0,
                &raw mut outcome,
                &raw mut kind,
                &raw mut rows,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                evidence.as_mut_ptr(),
                partial.as_mut_ptr(),
                &raw mut error,
            )
        };
        assert_ne!(
            status,
            PurrdfStatus::Ok as i32,
            "unregistered aggregate refuses"
        );
        assert!(!error.is_null());
        unsafe {
            let message = crate::error::purrdf_error_message(error);
            let text = std::ffi::CStr::from_ptr(message).to_string_lossy();
            assert!(
                text.contains("aggregate") || text.contains("registered"),
                "error should name the unregistered aggregate, got: {text}"
            );
            crate::error::purrdf_error_free(error);
            purrdf_dataset_free(dataset);
        }
    }

    /// End-to-end: `purrdf_update_governed`'s `aggregate_namespace` reaches `MEDIAN`
    /// from a `DELETE`/`INSERT … WHERE` clause through a nested `SELECT … GROUP BY` —
    /// the only place SPARQL UPDATE's grammar admits an aggregate.
    #[test]
    fn aggregate_namespace_computes_median_through_a_governed_update() {
        const NS: &str = "https://example.org/agg#";
        let dataset = median_dataset();
        let update = CString::new(
            "PREFIX ex: <http://example.org/> \
             INSERT { ex:summary ex:median ?m } \
             WHERE { SELECT (AGG(<https://example.org/agg#MEDIAN>, ?v) AS ?m) \
                     WHERE { ?s ex:value ?v } }",
        )
        .expect("update C string");
        let namespace = CString::new(NS).expect("namespace C string");
        let governors = initialized_governors();

        let mut outcome = -1;
        let mut evidence = MaybeUninit::uninit();
        let mut error = std::ptr::null_mut();
        let status = unsafe {
            purrdf_update_governed(
                dataset,
                update.as_ptr(),
                std::ptr::null(),
                namespace.as_ptr(),
                crate::graph::PURRDF_GRAPH_EXISTENCE_IMPLICIT,
                &raw const governors,
                std::ptr::null(),
                std::ptr::null(),
                &mut crate::receipt::Output::default().0,
                &raw mut outcome,
                evidence.as_mut_ptr(),
                &raw mut error,
            )
        };
        assert_eq!(status, PurrdfStatus::Ok as i32, "status");
        assert!(error.is_null(), "no error");
        assert_eq!(outcome, PurrdfUpdateOutcomeKind::Applied as i32);

        let check = sparql_engine(None)
            .query_with_options_view(
                unsafe { (*dataset).0.as_ref() },
                SparqlRequest {
                    query: "PREFIX ex: <http://example.org/> \
                            SELECT ?m WHERE { ex:summary ex:median ?m }",
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
            )
            .expect("check query evaluates");
        let SparqlResult::Solutions { rows, .. } = check else {
            panic!("expected SELECT solutions");
        };
        assert_eq!(rows.len(), 1);
        let cell = rows[0][0].as_ref().expect("?m is bound");
        let TermValue::Literal { lexical_form, .. } = cell else {
            panic!("?m must be a literal, got {cell:?}");
        };
        assert_eq!(
            lexical_form, "2.0",
            "the stored MEDIAN of {{1, 2, 3}} is the computed decimal 2.0"
        );

        unsafe { purrdf_dataset_free(dataset) };
    }
}

#[cfg(test)]
mod division_tests;
