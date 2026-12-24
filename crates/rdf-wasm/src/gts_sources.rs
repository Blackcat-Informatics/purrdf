// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-image source selection through the JavaScript host boundary.

use core::cell::RefCell;

use purrdf::gts::authenticated_gts_read_limits_v1;
use purrdf::gts::reader::{GtsReadLimitError, GtsReadLimits as NativeReadLimits};
use purrdf::gts::v2::{
    AdjacencySourceProbe as Edge, Binding, BindingSourceProbe, DictionarySourceProbe as Dictionary,
    Referent, SourceIndexFamily, SourceIndexRequest, SourceQueryTerms, SourceSelection,
    SourceSelectionProbe, SourceTermProbe as Test, StatementSourceProbe, Suppression, TermId,
    TripleComponent, TypedValue, select_source_index,
};
use purrdf_lex::allocation::{Memory, Resident, Shared, StorageError, string_with_reserve};
use wasm_bindgen::prelude::*;

use crate::dataset::GtsReadLimits;
use crate::gts_summary::{copy_identifier, gts_error_to_js, signature_inputs};
use crate::host::{ByteCaptureError, CapturedBytes};
use crate::operation::{coded_type_error, native_diagnostic_to_js};

mod statement;
mod terms;
pub use statement::{GtsStatementPattern, GtsStatementSelection, select_gts_statements};
pub use terms::GtsSourceTerms;

#[derive(Debug)]
enum Probe {
    Iri(String),
    Blank { segment: u64, label: Vec<u8> },
    Referent(Referent),
    Declaration([u8; 32]),
    ScalarRange([TypedValue<'static>; 2]),
    OctetRange([Vec<u8>; 2]),
    Terms(Shared<RefCell<SourceQueryTerms>>, Test<TermId>),
    Unbound(SourceIndexFamily),
}

/// An immutable source test.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsSourceProbe {
    inner: Probe,
}

#[wasm_bindgen]
impl GtsSourceProbe {
    /// Test for a binding of the exact GTS IRI text.
    #[wasm_bindgen(js_name = bindingIri)]
    #[must_use]
    pub fn binding_iri(iri: String) -> Self {
        Self {
            inner: Probe::Iri(iri),
        }
    }

    /// Test for a binding of any term in the arena, including a literal or triple.
    ///
    /// # Errors
    /// Throws for an invalid handle representation or unavailable arena.
    #[wasm_bindgen(js_name = bindingTerm)]
    pub fn binding_term(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] term: &JsValue,
    ) -> Result<Self, JsValue> {
        Self::terms(terms, Test::Binding(bigint(term)?))
    }

    /// Test for a binding of an opaque blank label in one segment.
    ///
    /// # Errors
    /// Throws unless `segment` is an unsigned 64-bit BigInt.
    #[wasm_bindgen(js_name = bindingBlank)]
    pub fn binding_blank(
        #[wasm_bindgen(unchecked_param_type = "bigint")] segment: &JsValue,
        label: Vec<u8>,
    ) -> Result<Self, JsValue> {
        Ok(Self {
            inner: Probe::Blank {
                segment: bigint(segment)?,
                label,
            },
        })
    }

    /// Test for a binding to a blob, frame or state, or for a blob declaration.
    ///
    /// # Errors
    /// Throws for an unknown kind or a digest of a length other than 32.
    #[wasm_bindgen(js_name = bindingTarget)]
    pub fn binding_target(kind: &str, identifier: &[u8]) -> Result<Self, JsValue> {
        let id = identifier32(identifier)?;
        let inner = if kind == "declaration" {
            Probe::Declaration(id)
        } else {
            Probe::Referent(referent(kind, id)?)
        };
        Ok(Self { inner })
    }

    /// Test an inclusive boolean, unsigned integer or signed integer range.
    /// Use BigInt for integer endpoints.
    ///
    /// # Errors
    /// Throws for an unsupported kind or an endpoint outside the native type.
    #[wasm_bindgen(js_name = scalarRange)]
    pub fn scalar_range(
        kind: &str,
        #[wasm_bindgen(unchecked_param_type = "boolean | bigint")] lower: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "boolean | bigint")] upper: &JsValue,
    ) -> Result<Self, JsValue> {
        let scalar = |value: &JsValue| match kind {
            "boolean" => value
                .as_bool()
                .map(TypedValue::Boolean)
                .ok_or_else(|| JsError::new("a boolean endpoint must be a boolean").into()),
            "unsigned" => bigint(value).map(TypedValue::Unsigned),
            "integer" => bigint(value).map(TypedValue::Integer),
            _ => Err(JsError::new("unknown typed value range kind").into()),
        };
        Ok(Self {
            inner: Probe::ScalarRange([scalar(lower)?, scalar(upper)?]),
        })
    }

    /// Test an inclusive timestamp range. Each endpoint has seconds and
    /// fractional nanoseconds.
    ///
    /// # Errors
    /// Throws unless seconds are signed 64-bit BigInts and nanoseconds are
    /// unsigned 32-bit BigInts.
    #[wasm_bindgen(js_name = timeRange)]
    pub fn time_range(
        #[wasm_bindgen(unchecked_param_type = "bigint")] lower_seconds: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] lower_nanoseconds: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] upper_seconds: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] upper_nanoseconds: &JsValue,
    ) -> Result<Self, JsValue> {
        let timestamp = |seconds: &JsValue, nanoseconds: &JsValue| {
            let nanoseconds = u32::try_from(bigint::<u64>(nanoseconds)?)
                .map_err(|_| JsError::new("nanoseconds exceed the unsigned 32-bit range"))?;
            Ok::<_, JsValue>(TypedValue::Time {
                seconds: bigint(seconds)?,
                nanoseconds,
            })
        };
        Ok(Self {
            inner: Probe::ScalarRange([
                timestamp(lower_seconds, lower_nanoseconds)?,
                timestamp(upper_seconds, upper_nanoseconds)?,
            ]),
        })
    }

    /// Test identical octet endpoints. The caller verifies the exact bytes
    /// of digest candidates. Distinct endpoints yield a full scan.
    #[wasm_bindgen(js_name = octetRange)]
    #[must_use]
    pub fn octet_range(lower: Vec<u8>, upper: Vec<u8>) -> Self {
        Self {
            inner: Probe::OctetRange([lower, upper]),
        }
    }

    /// Test a reifier in the selected named or default graph.
    ///
    /// # Errors
    /// Throws for an invalid handle representation or failed arena ownership.
    #[wasm_bindgen(js_name = statementReifier)]
    pub fn statement_reifier(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] reifier: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] graph: Option<JsValue>,
    ) -> Result<Self, JsValue> {
        Self::statement(
            terms,
            StatementSourceProbe::Reifier {
                reifier: bigint(reifier)?,
                graph: graph.map(|value| bigint(&value)).transpose()?,
            },
        )
    }

    /// Test the entire quoted triple bound to a reifier.
    ///
    /// # Errors
    /// Throws for an invalid handle representation or failed arena ownership.
    #[wasm_bindgen(js_name = statementTarget)]
    pub fn statement_target(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] triple: &JsValue,
    ) -> Result<Self, JsValue> {
        Self::statement(terms, StatementSourceProbe::Target(bigint(triple)?))
    }

    /// Test the subject (slot 0), predicate (slot 1) or object (slot 2) of
    /// a quoted triple.
    ///
    /// # Errors
    /// Throws for an invalid slot, handle representation or failed arena ownership.
    #[wasm_bindgen(js_name = statementComponent)]
    pub fn statement_component(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] slot: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] term: &JsValue,
    ) -> Result<Self, JsValue> {
        let slot = component(slot)?;
        Self::statement(
            terms,
            StatementSourceProbe::Component {
                slot,
                term: bigint(term)?,
            },
        )
    }

    /// Test an annotation predicate.
    ///
    /// # Errors
    /// Throws for an invalid handle representation or failed arena ownership.
    #[wasm_bindgen(js_name = annotationPredicate)]
    pub fn annotation_predicate(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] term: &JsValue,
    ) -> Result<Self, JsValue> {
        Self::statement(
            terms,
            StatementSourceProbe::AnnotationPredicate(bigint(term)?),
        )
    }

    /// Test an annotation object.
    ///
    /// # Errors
    /// Throws for an invalid handle representation or failed arena ownership.
    #[wasm_bindgen(js_name = annotationObject)]
    pub fn annotation_object(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] term: &JsValue,
    ) -> Result<Self, JsValue> {
        Self::statement(terms, StatementSourceProbe::AnnotationObject(bigint(term)?))
    }

    /// Select a term, graph or reifier suppression.
    ///
    /// # Errors
    /// Throws for an unknown kind, invalid handle representation or unavailable arena.
    #[wasm_bindgen(js_name = hideTerm)]
    pub fn hide_term(
        terms: &GtsSourceTerms,
        kind: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint")] term: &JsValue,
    ) -> Result<Self, JsValue> {
        let term = bigint(term)?;
        let target = match kind {
            "term" => Suppression::Term(term),
            "graph" => Suppression::Graph(term),
            "reifier" => Suppression::Reifier(term),
            _ => return Err(JsError::new("expected term, graph or reifier").into()),
        };
        Self::terms(terms, Test::Suppression(target))
    }

    /// Select a quad or annotation suppression. Omit the graph for the default graph.
    ///
    /// # Errors
    /// Throws for an unknown kind, invalid handle representation or unavailable arena.
    #[wasm_bindgen(js_name = hideLine)]
    pub fn hide_line(
        terms: &GtsSourceTerms,
        kind: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint")] subject: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] predicate: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] object: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] graph: Option<JsValue>,
    ) -> Result<Self, JsValue> {
        let triple = [bigint(subject)?, bigint(predicate)?, bigint(object)?];
        let graph = graph.map(|value| bigint(&value)).transpose()?;
        let target = match kind {
            "quad" => Suppression::Quad(triple, graph),
            "annotation" => Suppression::Annotation(triple, graph),
            _ => return Err(JsError::new("expected quad or annotation").into()),
        };
        Self::terms(terms, Test::Suppression(target))
    }

    /// Select an exact reifier binding suppression in the named or default graph.
    ///
    /// # Errors
    /// Throws for an invalid handle representation or unavailable arena.
    #[wasm_bindgen(js_name = hideReifierBinding)]
    pub fn hide_reifier_binding(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] reifier: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] triple: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] graph: Option<JsValue>,
    ) -> Result<Self, JsValue> {
        Self::terms(
            terms,
            Test::Suppression(Suppression::ReifierBinding(
                [bigint(reifier)?, bigint(triple)?],
                graph.map(|value| bigint(&value)).transpose()?,
            )),
        )
    }

    /// Select suppression of a blob declaration.
    ///
    /// # Errors
    /// Throws for an invalid digest length or unavailable arena.
    #[wasm_bindgen(js_name = hideBlob)]
    pub fn hide_blob(terms: &GtsSourceTerms, identifier: &[u8]) -> Result<Self, JsValue> {
        Self::terms(
            terms,
            Test::Suppression(Suppression::Blob(identifier32(identifier)?)),
        )
    }

    /// Select suppression of a term binding to a blob, frame or state.
    ///
    /// # Errors
    /// Throws for an invalid handle, kind, digest length or unavailable arena.
    #[wasm_bindgen(js_name = hideBinding)]
    pub fn hide_binding(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] term: &JsValue,
        kind: &str,
        identifier: &[u8],
    ) -> Result<Self, JsValue> {
        let binding = Binding {
            term: bigint(term)?,
            referent: referent(kind, identifier32(identifier)?)?,
        };
        Self::terms(terms, Test::Suppression(Suppression::Binding(binding)))
    }

    /// Select outgoing edges by subject or incoming edges by object.
    ///
    /// # Errors
    /// Throws for an unknown direction, invalid handle representation or unavailable arena.
    #[wasm_bindgen]
    pub fn adjacency(
        terms: &GtsSourceTerms,
        direction: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint")] predicate: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] endpoint: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] graph: Option<JsValue>,
    ) -> Result<Self, JsValue> {
        let graph = graph.map(|value| bigint(&value)).transpose()?;
        let predicate = bigint(predicate)?;
        let endpoint = bigint(endpoint)?;
        let probe = match direction {
            "outgoing" => Edge::Outgoing {
                graph,
                predicate,
                subject: endpoint,
            },
            "incoming" => Edge::Incoming {
                graph,
                predicate,
                object: endpoint,
            },
            _ => return Err(JsError::new("expected outgoing or incoming").into()),
        };
        Self::terms(terms, Test::Adjacency(probe))
    }

    /// Select edges by predicate in a named or default graph.
    ///
    /// # Errors
    /// Throws for an invalid handle representation or unavailable arena.
    #[wasm_bindgen]
    pub fn predicate(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] predicate: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] graph: Option<JsValue>,
    ) -> Result<Self, JsValue> {
        Self::terms(
            terms,
            Test::Adjacency(Edge::Predicate {
                graph: graph.map(|value| bigint(&value)).transpose()?,
                predicate: bigint(predicate)?,
            }),
        )
    }

    /// Select explicit empty graph declarations.
    ///
    /// # Errors
    /// Throws for an invalid handle representation or unavailable arena.
    #[wasm_bindgen(js_name = emptyGraph)]
    pub fn empty_graph(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] graph: &JsValue,
    ) -> Result<Self, JsValue> {
        Self::terms(terms, Test::Adjacency(Edge::EmptyGraph(bigint(graph)?)))
    }

    /// Select all physical definitions of an exact term.
    ///
    /// # Errors
    /// Throws for an invalid handle representation or unavailable arena.
    #[wasm_bindgen]
    pub fn definition(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] term: &JsValue,
    ) -> Result<Self, JsValue> {
        Self::terms(
            terms,
            Test::Dictionary(Dictionary::Definition(bigint(term)?)),
        )
    }

    /// Select immediate parent triples or trace nested ancestors from a component.
    ///
    /// # Errors
    /// Throws for an unknown traversal, invalid slot, invalid handle representation or unavailable arena.
    #[wasm_bindgen(js_name = dictionaryComponent)]
    pub fn dictionary_component(
        terms: &GtsSourceTerms,
        traversal: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint")] slot: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] term: &JsValue,
    ) -> Result<Self, JsValue> {
        let slot = component(slot)?;
        let term = bigint(term)?;
        let probe = match traversal {
            "parent" => Test::Dictionary(Dictionary::ParentComponent { slot, term }),
            "ancestors" => Test::DictionaryAncestors(slot, term),
            _ => return Err(JsError::new("expected parent or ancestors").into()),
        };
        Self::terms(terms, probe)
    }
}

pub(crate) fn identifier32(identifier: &[u8]) -> Result<[u8; 32], JsValue> {
    identifier
        .try_into()
        .map_err(|_| JsError::new("a source identifier must contain 32 bytes").into())
}

fn referent(kind: &str, id: [u8; 32]) -> Result<Referent, JsValue> {
    match kind {
        "blob" => Ok(Referent::Blob(id)),
        "frame" => Ok(Referent::Frame(id)),
        "state" => Ok(Referent::State(id)),
        _ => Err(JsError::new("unknown source target kind").into()),
    }
}

fn component(slot: &JsValue) -> Result<TripleComponent, JsValue> {
    TripleComponent::from_slot(bigint(slot)?)
        .ok_or_else(|| JsError::new("component slot must be 0, 1 or 2").into())
}

pub(crate) fn bigint<T: TryFrom<JsValue>>(value: &JsValue) -> Result<T, JsValue> {
    if !value.is_bigint() {
        return Err(
            JsError::new("a source position, limit or numeric endpoint must be a BigInt").into(),
        );
    }
    T::try_from(value.clone()).map_err(|_| {
        JsError::new("a source position, limit or numeric endpoint exceeds its native range").into()
    })
}

impl GtsSourceProbe {
    fn statement(
        terms: &GtsSourceTerms,
        probe: StatementSourceProbe<u64>,
    ) -> Result<Self, JsValue> {
        Self::terms(terms, Test::Statement(probe))
    }

    fn terms(terms: &GtsSourceTerms, probe: Test<u64>) -> Result<Self, JsValue> {
        let resolved = {
            let arena = terms.inner.try_borrow().map_err(|_| terms::busy())?;
            probe.resolve(&arena)
        };
        let inner = match resolved {
            Ok(probe) => Probe::Terms(terms.inner.try_clone().map_err(gts_error_to_js)?, probe),
            Err(error) => Probe::Unbound(error.family),
        };
        Ok(Self { inner })
    }

    pub(crate) fn dictionary_term(
        &self,
    ) -> Result<(core::cell::Ref<'_, SourceQueryTerms>, TermId), JsValue> {
        let Probe::Terms(terms, Test::Dictionary(Dictionary::Definition(term))) = &self.inner
        else {
            return Err(JsError::new("expected a bound dictionary definition").into());
        };
        Ok((terms.try_borrow().map_err(|_| terms::busy())?, *term))
    }

    pub(crate) fn value_range(&self) -> Result<[TypedValue<'_>; 2], JsValue> {
        match &self.inner {
            Probe::ScalarRange(range) => Ok(*range),
            Probe::OctetRange([lower, upper]) => {
                Ok([TypedValue::Octets(lower), TypedValue::Octets(upper)])
            }
            _ => Err(JsError::new("expected a typed value range").into()),
        }
    }

    fn with_native<T>(
        &self,
        select: impl FnOnce(SourceSelectionProbe<'_>) -> Result<T, JsValue>,
    ) -> Result<T, JsValue> {
        let binding = match &self.inner {
            Probe::Iri(text) => BindingSourceProbe::TermIri(text),
            Probe::Blank { segment, label } => BindingSourceProbe::TermBlank {
                segment: *segment,
                label,
            },
            Probe::Referent(value) => BindingSourceProbe::Referent(value),
            Probe::Declaration(id) => BindingSourceProbe::Declaration(id),
            Probe::ScalarRange(_) | Probe::OctetRange(_) => {
                return select(SourceSelectionProbe::TypedValue(self.value_range()?));
            }
            Probe::Terms(terms, probe) => {
                let terms = terms.try_borrow().map_err(|_| terms::busy())?;
                return select(probe.bind(&terms));
            }
            Probe::Unbound(family) => return select(SourceSelectionProbe::Unbound(*family)),
        };
        select(SourceSelectionProbe::Binding(binding))
    }
}

/// Selection at one exact source index coordinate.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsSourceIndexPlan {
    selection: SourceSelection,
}

#[wasm_bindgen]
impl GtsSourceIndexPlan {
    /// Requested file-relative segment ordinal.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn segment(&self) -> u64 {
        self.selection.segment
    }

    /// Requested ordinary source index position.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn position(&self) -> u64 {
        self.selection.position
    }

    /// Requested source index family code.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn family(&self) -> u32 {
        self.selection.family as u32
    }

    /// P7 finding code when comparison contradicts the selected index.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn finding(&self) -> Option<u64> {
        self.selection.finding().map(|(code, _)| code)
    }

    /// P7 finding reason when comparison contradicts the selected index.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn reason(&self) -> Option<u64> {
        self.selection.finding().map(|(_, reason)| reason)
    }

    /// Native scan, order or restrict decision.
    ///
    /// # Errors
    /// Throws if the decision cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn decision(&self) -> Result<String, JsValue> {
        string_with_reserve(
            self.selection.plan.decision.label(),
            String::try_reserve_exact,
        )
        .map_err(gts_error_to_js)
    }

    /// First ordinary frame covered by the verified plan.
    #[wasm_bindgen(getter, js_name = firstFrame)]
    #[must_use]
    pub fn first_frame(&self) -> u64 {
        self.selection.plan.first_frame
    }

    /// Number of ordinary frames covered by the verified plan.
    #[wasm_bindgen(getter, js_name = frameCount)]
    #[must_use]
    pub fn frame_count(&self) -> u64 {
        self.selection.plan.frame_count
    }

    /// Independently owned pairs of ordinary frame and physical record
    /// ordinal in ascending order, flattened into a single array.
    ///
    /// # Errors
    /// Throws if the locations cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn locations(&self) -> Result<Vec<u64>, JsValue> {
        Memory::new(&mut Resident)
            .try_map(
                self.selection.plan.locations.as_flattened().iter().copied(),
                |coordinate, _| Ok::<_, StorageError>(coordinate),
            )
            .map_err(|error| native_diagnostic_to_js(error.into()))
    }

    /// Effective identifier of the verified index, when present.
    ///
    /// # Errors
    /// Throws if the identifier cannot be copied.
    #[wasm_bindgen(getter, js_name = indexId)]
    pub fn index_id(&self) -> Result<Option<Vec<u8>>, JsValue> {
        self.selection
            .plan
            .index_id
            .as_ref()
            .map(copy_identifier)
            .transpose()
    }

    /// First authorized signer covering the ordinary prefix, when present.
    ///
    /// # Errors
    /// Throws if the identifier cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn signer(&self) -> Result<Option<Vec<u8>>, JsValue> {
        self.selection
            .plan
            .signer
            .as_ref()
            .map(copy_identifier)
            .transpose()
    }
}

pub(crate) fn capture_error(error: ByteCaptureError, limits: NativeReadLimits) -> JsValue {
    match error {
        ByteCaptureError::Host(error) => error,
        ByteCaptureError::Length => coded_type_error(
            "GTS input byte length exceeds the portable unsigned range",
            "gts-source-input-length",
        ),
        ByteCaptureError::Limit { actual, .. } => {
            gts_error_to_js(GtsReadLimitError::input(actual, limits))
        }
        ByteCaptureError::Storage(error) => native_diagnostic_to_js(error.into()),
    }
}

/// Read an immutable image and select an admitted source index.
/// The caller authenticates the audience. Missing evidence yields a full
/// scan. Check matching records and residuals at any selected locations.
/// The key columns have the layout accepted by `selectGtsSummaries`.
///
/// # Errors
/// Throws for invalid host arguments, native read or allocation refusals.
#[wasm_bindgen(js_name = selectGtsSourceIndex)]
#[expect(
    clippy::too_many_arguments,
    reason = "the typed ABI carries an index coordinate, two probe limits and the key table"
)]
pub fn select_gts_source_index(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] data: &JsValue,
    audience: &[u8],
    #[wasm_bindgen(unchecked_param_type = "bigint")] segment: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] position: &JsValue,
    probe: &GtsSourceProbe,
    read_limits: &GtsReadLimits,
    #[wasm_bindgen(unchecked_param_type = "bigint")] payload_limit: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] location_limit: &JsValue,
    held_key_ids: &[u8],
    held_algorithms: &[u8],
    held_public_keys: &[u8],
    held_public_key_lengths: &[u32],
    trusted_key_ids: &[u8],
) -> Result<GtsSourceIndexPlan, JsValue> {
    let segment = bigint(segment)?;
    let position = bigint(position)?;
    let payload_limit = bigint(payload_limit)?;
    let location_limit = bigint(location_limit)?;
    let limits = read_limits.inner;
    let data = CapturedBytes::capture(data, limits.encoded_input_bytes)
        .map_err(|error| capture_error(error, limits))?;
    let signatures = signature_inputs(
        held_key_ids,
        held_algorithms,
        held_public_keys,
        held_public_key_lengths,
        trusted_key_ids,
    )?;
    probe.with_native(|probe| {
        let request = SourceIndexRequest {
            segment,
            position,
            probe,
            payload_limit,
            location_limit,
        };
        select_source_index(
            &data.bytes,
            authenticated_gts_read_limits_v1(limits),
            &signatures,
            None,
            audience,
            request,
        )
        .map(|selection| GtsSourceIndexPlan { selection })
        .map_err(gts_error_to_js)
    })
}
