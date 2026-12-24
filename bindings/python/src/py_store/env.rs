// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The extension environment a query from the Python surface is interpreted in.
//!
//! A Python caller supplies its relation and aggregate registries per call, as
//! optional arguments. The evaluator wants them as one value — the environment that
//! decides whether a predicate IRI in the query text is a data edge or a call to a
//! registered relation — so this is where the two optionals become that value, once,
//! in one place both the read and the mutable store seams use.
//!
//! An absent registry and the canonical empty one are the same value here, for the
//! reason every other seam in this workspace treats them the same: an empty registry
//! resolves no IRI, so no query's behaviour can depend on which empty registry it was
//! interpreted against. There is one spelling of "nothing registered", not two.

use purrdf_sparql_eval::{
    AggregateRegistry, DivisionPolicy, ExtensionEnv, ParserOptions, PropertyFunctionRegistry,
};
use pyo3::PyResult;
use pyo3::exceptions::PyValueError;

/// The environment for a call carrying `base` declarations, `relations` and
/// `aggregates`.
///
/// `base` is the caller's `extension_namespaces` / `property_fn_namespaces` — the
/// PREFIX declarations, as distinct from the EXACT IRIs the relation registry
/// contributes. They belong here rather than on the engine because the environment
/// is what decides how a SPARQL text is read; an engine that carried its own copy
/// would be a second answer to that question, and the two would disagree the moment
/// a caller set one and not the other.
///
/// # Errors
///
/// A `ValueError` if a registered relation's or aggregate's declaration methods
/// panic — deriving the environment reads every declaration, because that is how the
/// parser learns which predicate IRIs are calls.
pub(crate) fn extension_env(
    base: ParserOptions,
    relations: Option<&PropertyFunctionRegistry<'static>>,
    aggregates: Option<&AggregateRegistry>,
) -> PyResult<ExtensionEnv<'static>> {
    ExtensionEnv::new(
        base,
        relations
            .cloned()
            .unwrap_or(PropertyFunctionRegistry::EMPTY),
        aggregates.cloned().unwrap_or(AggregateRegistry::EMPTY),
    )
    .map_err(|e| PyValueError::new_err(format!("extension environment: {e}")))
}

/// The precision policy a call's `division` keyword names: the one text form every
/// surface reads (`exact`, `N`, `N:ROUNDING` or `exact-or-N[:ROUNDING]`), parsed by
/// [`DivisionPolicy`]'s own `FromStr`. An absent keyword is
/// [`DivisionPolicy::xsd_default`]: exact when terminating, otherwise rounded to
/// eighteen fractional digits, half to even.
///
/// # Errors
///
/// A `ValueError` carrying the parser's message for a text that is none of those
/// forms. The calling method raises it before it freezes or evaluates anything.
pub(crate) fn division_policy(text: Option<&str>) -> PyResult<DivisionPolicy> {
    text.map_or(Ok(DivisionPolicy::xsd_default()), |text| {
        text.parse::<DivisionPolicy>()
            .map_err(|e| PyValueError::new_err(format!("division: {e}")))
    })
}

/// Decode supplied execution coordinates before parsing, snapshots or detached execution.
/// Python already extracts the seed as `u64`; the shared boundary owns the
/// exact time parser and the resulting request storage.
///
/// # Errors
/// Invalid time raises `ValueError` naming `now`, with the ordinary argument
/// refusal presentation. Integer type/range errors come from PyO3 extraction.
pub(crate) fn query_coordinates(
    now: Option<&str>,
    entropy_seed: Option<u64>,
) -> PyResult<purrdf_validate::query::CoordinateInputs> {
    super::presentation::settled(|| {
        purrdf_validate::query::CoordinateInputs::from_time_and_seed(now, entropy_seed)
            .map_err(|error| super::presentation::prefixed_refusal("now", &error))
    })
}
