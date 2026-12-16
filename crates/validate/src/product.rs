// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The prepared-shapes-product boundary every language binding routes through —
//! the string/bytes-in, bytes-out seam over [`purrdf_shapes::product`].
//!
//! The codec itself lives in `purrdf-shapes` and decides everything that matters:
//! what a product is, what admitting one requires, and which
//! [`ProductDimension`] a refusal names. This module adds nothing to that. It
//! composes the two-or-three-step sequences the CLI, Python, WebAssembly and C-ABI
//! surfaces would otherwise each open-code — parse a Turtle shapes graph, prepare
//! it, write the product; open a product, admit it, validate a data graph with it —
//! so those sequences exist ONCE and the bindings are left with their own
//! platform-specific wrapping.
//!
//! # A refusal keeps its dimension all the way to the host
//!
//! The whole point of [`ShapesProductError`] is that a caller branches on the
//! dimension rather than on the message text. A binding boundary that flattened
//! the refusal to a string would delete exactly that, and every host would be back
//! to substring-matching prose. So the error type here is
//! [`ShapesProductRefusal`], which keeps the dimension where there is one and is
//! honest about the one place there is not: a shapes DOCUMENT that does not parse
//! never reached the admission boundary at all, so no dimension names it, and
//! inventing one (`malformed`, say) would claim a product was inspected when none
//! was ever written.
//!
//! # Portability
//!
//! Pure in-memory work over the wasm-clean SHACL engine and the wasm-clean codec:
//! no filesystem, no clock, no randomness. The one surface that reads files is the
//! CLI, which owns its own `std::fs`.

use std::sync::Arc;

use purrdf_core::RdfDataset;
use purrdf_core::artifact::identity::render_value;
use purrdf_hash::hex::Lower;
use purrdf_lex::allocation::{Shared, StorageError};
use purrdf_shapes::engine::{self, PreparedShapes};
use purrdf_shapes::model::BoxRoleVocab;
use purrdf_shapes::product::{
    AggregateRegistry, HostBindings, ProductDimension, PropertyFunctionRegistry, STAGE_ID,
    ShapesProduct, ShapesProductError, ShapesProfile, UserFunctionRegistry,
};
use purrdf_shapes::report::CompleteValidationError;
use purrdf_shapes::{ShapesError, ShapesImportError, ShapesImports};

use crate::xpath_regex::{Limits, Profile, XPathValidationError};
use crate::{SarifOptions, ShapesImportList, report_to_sarif_string};

// ---------------------------------------------------------------------------
// Refusal
// ---------------------------------------------------------------------------

/// Why a prepared-product operation did not produce what was asked of it.
///
/// A refusal identifies the stage and retains the original cause.
///
/// * [`Shapes`](Self::Shapes) — the shapes DOCUMENT did not become a shapes graph
///   (it did not parse, or its `owl:imports` closure is not in hand — the typed
///   [`ShapesError::Imports`] every shapes-graph entry point raises), so no product
///   was ever written or opened. There is no admission dimension because nothing
///   was admitted; [`dimension`](Self::dimension) is `None` and says so.
/// * [`Admission`](Self::Admission) — the codec refused, on a named
///   [`ProductDimension`] the host can branch on.
/// * [`Request`](Self::Request) retains the original validation request failure.
///   Two such failures compare equal when they share the same occurrence.
#[derive(Debug, Clone)]
pub enum ShapesProductRefusal {
    /// The shapes document did not become a shapes graph. Carries the SHACL
    /// engine's own error, including typed import and recursive-catalog refusals.
    Shapes(ShapesError),
    /// The prepared-product admission boundary refused, on a named dimension.
    Admission(ShapesProductError),
    /// The request failed independently of document parsing or product admission.
    Request(Shared<CompleteValidationError>),
}

impl PartialEq for ShapesProductRefusal {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Shapes(a), Self::Shapes(b)) => a == b,
            (Self::Admission(a), Self::Admission(b)) => a == b,
            (Self::Request(a), Self::Request(b)) => Shared::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Eq for ShapesProductRefusal {}

impl purrdf_hash::error::StructuredError for ShapesProductRefusal {
    purrdf_hash::error_visit! {
        Shapes(cause) => "shacl-product-shapes" { "cause" => Cause(cause) },
        Admission(cause) => "shacl-product-admission" { "cause" => Cause(cause) },
        Request(cause) => "shacl-product-request" { "cause" => Cause(&**cause) },
    }
}

impl ShapesProductRefusal {
    /// The admission dimension that refused, or `None` when the failure happened
    /// before any product existed.
    ///
    /// This is the stable, matchable half of the refusal — see the
    /// [module documentation](self).
    #[must_use]
    pub const fn dimension(&self) -> Option<ProductDimension> {
        match self {
            Self::Shapes(_) | Self::Request(_) => None,
            Self::Admission(error) => Some(error.dimension()),
        }
    }

    /// The kebab-case label of [`dimension`](Self::dimension), or `None`.
    ///
    /// The label rather than the variant is what crosses a language boundary: it
    /// is the pinned contract `ProductDimension::label` documents, and it is a
    /// string every one of Python, JavaScript and C can carry unchanged.
    #[must_use]
    pub fn dimension_label(&self) -> Option<&'static str> {
        self.dimension().map(ProductDimension::label)
    }

    /// The shapes graph's `owl:imports` refusal, when that is why no product exists.
    ///
    /// Every host maps this to the SAME typed import error its validation entry points
    /// raise, so a refusal about an incomplete shapes graph reads identically whether
    /// the caller asked to validate with it or to pack it.
    #[must_use]
    pub const fn import_error(&self) -> Option<&ShapesImportError> {
        match self {
            Self::Shapes(error) => error.as_imports(),
            Self::Admission(_) | Self::Request(_) => None,
        }
    }

    /// The explanation, WITHOUT the dimension label prefix.
    ///
    /// A host that carries the label in its own typed slot — a Python exception
    /// attribute, a JS class field, a C accessor — wants the prose alone, so that
    /// the label is not also duplicated into the message it renders beside.
    #[must_use]
    pub fn message(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Shapes(ShapesError::Invalid(message)) => message.as_str().into(),
            Self::Shapes(error) => error.to_string().into(),
            Self::Admission(error) => error.message().into(),
            Self::Request(error) => error.to_string().into(),
        }
    }
}

impl From<ShapesProductError> for ShapesProductRefusal {
    fn from(error: ShapesProductError) -> Self {
        Self::Admission(error)
    }
}

impl std::fmt::Display for ShapesProductRefusal {
    /// `<dimension>: <message>` for an admission refusal, and the engine's own
    /// diagnostic verbatim for a parse failure — the same rendering
    /// [`ShapesProductError`] itself uses, so a host with only a message channel
    /// still sees the label.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Shapes(error) => write!(f, "{error}"),
            Self::Admission(error) => write!(f, "{error}"),
            Self::Request(error) => std::fmt::Display::fmt(&**error, f),
        }
    }
}

impl std::error::Error for ShapesProductRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(match self {
            Self::Shapes(cause) => cause,
            Self::Admission(cause) => cause,
            Self::Request(cause) => &**cause,
        })
    }
}

/// Why a prepared-product validation under a selected XPath law produced no log.
///
/// [`Product`](Self::Product) is every refusal the compatibility path gives the same
/// request — an admission dimension, or a data graph or validation that failed — so a
/// host maps it exactly as it maps that path's refusal. [`Law`](Self::Law) is what only a
/// selection can raise: a native pattern resource the law withheld, or a SHACL-SPARQL
/// query's operational diagnostic. It is never [`XPathValidationError::Shapes`], which is
/// carried as [`ShapesProductRefusal::Shapes`] instead.
#[derive(Debug)]
pub enum SelectedProductError {
    /// The refusal the compatibility path gives.
    Product(ShapesProductRefusal),
    /// The selected law's operational refusal.
    Law(XPathValidationError),
}

impl From<ShapesProductRefusal> for SelectedProductError {
    fn from(refusal: ShapesProductRefusal) -> Self {
        Self::Product(refusal)
    }
}

impl From<XPathValidationError> for SelectedProductError {
    fn from(error: XPathValidationError) -> Self {
        match error {
            XPathValidationError::Shapes(error) => {
                Self::Product(ShapesProductRefusal::Shapes(error))
            }
            other => Self::Law(other),
        }
    }
}

impl std::fmt::Display for SelectedProductError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Product(refusal) => refusal.fmt(f),
            Self::Law(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SelectedProductError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Product(refusal) => Some(refusal),
            Self::Law(error) => Some(error),
        }
    }
}

impl purrdf_hash::error::StructuredError for SelectedProductError {
    purrdf_hash::error_visit! {
        Product(cause) => "shacl-selected-product" { "cause" => Cause(cause) },
        Law(cause) => "shacl-selected-law" { "cause" => Cause(cause) },
    }
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// Parse a Turtle shapes graph and write it out as a prepared product under
/// [`ShapesProfile::CORE`].
///
/// `shapes_base` is the base IRI the shapes document's relative IRI references
/// resolve against; it is recorded in the product's parse provenance, so a restore
/// resolves them identically without the document.
///
/// The parse is the same two steps [`engine::parse_shapes`] performs — native
/// Turtle ingestion into a dataset, plus the `@prefix`/`PREFIX` map recovered from
/// the source text — so a product packed from a document and a validation run
/// directly against that document see the same `Shapes`. They are performed here
/// rather than by calling `parse_shapes` so that this entry point and
/// [`pack_shapes_product_from_dataset`] compile the shapes graph through one seam.
///
/// # The shapes graph's `owl:imports` closure
///
/// `imports` is the host's import table: `(ontology IRI, Turtle document)` pairs, each
/// document parsed under its own IRI. The closure is resolved by the one helper every
/// shapes-graph entry point shares ([`purrdf_shapes::imports::resolve_shapes_imports`]),
/// and the product carries the MERGED shapes graph, so a restore validates against the
/// imported shapes without the documents. `shapes_base`, and the IRI an in-document
/// `@base` declares, are IRIs the document was read under, so an import of either names
/// this document. An import nothing resolves — or a table entry nothing imports — is
/// refused with [`ShapesError::Imports`]: packing the root graph alone would be exactly
/// the silent omission this codec exists to rule out.
///
/// # Errors
///
/// [`ShapesProductRefusal::Shapes`] when the document does not parse or its
/// `owl:imports` closure is not in hand; [`ShapesProductRefusal::Admission`] on any
/// dimension the shapes graph declares something the product format cannot carry.
pub fn pack_shapes_product(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    imports: &ShapesImportList<'_>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<Vec<u8>, ShapesProductRefusal> {
    pack_shapes_product_with_shapes_graph(shapes_ttl, shapes_base, None, imports, control)
}

/// [`pack_shapes_product`] with the shapes-graph IRI the product records — the IRI a
/// restore exposes the shapes graph under to SHACL-SPARQL (`$shapesGraph`), exactly as
/// `purrdf shacl pack --shapes-graph` records it. A relative one resolves against
/// `shapes_base` ([`purrdf_shapes::engine::resolve_shapes_graph_iri`]); `None` is
/// [`pack_shapes_product`]. The product's identity binds it.
///
/// # Errors
///
/// Everything [`pack_shapes_product`] refuses, and [`ShapesProductRefusal::Shapes`] for a
/// `shapes_graph` that names no graph.
pub fn pack_shapes_product_with_shapes_graph(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    shapes_graph: Option<&str>,
    imports: &ShapesImportList<'_>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<Vec<u8>, ShapesProductRefusal> {
    pack_shapes_product_with_options(
        shapes_ttl,
        shapes_base,
        shapes_graph,
        imports,
        &engine::ValidationOptions::default(),
        control,
    )
}

/// Pack a shapes document under the complete request selected before admission.
///
/// # Errors
/// Preserves original parse, import, model and preparation refusals.
pub fn pack_shapes_product_with_options(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    shapes_graph: Option<&str>,
    imports: &ShapesImportList<'_>,
    options: &engine::ValidationOptions,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<Vec<u8>, ShapesProductRefusal> {
    options
        .shacl_profile
        .resolve_xpath(options.xpath_regex)
        .map_err(|error| request_refusal(CompleteValidationError::XPathProfile(error)))?;
    let shapes_graph = shapes_graph
        .map(|raw| engine::resolve_shapes_graph_iri(raw, shapes_base))
        .transpose()
        .map_err(ShapesProductRefusal::Shapes)?;
    let mut table = ShapesImports::from_turtle(imports)
        .map_err(|error| ShapesProductRefusal::Shapes(error.into()))?;
    let purrdf_shapes::text_ingest::TurtleDocument {
        dataset,
        base: document_base,
        prefixes,
    } = purrdf_shapes::text_ingest::parse_turtle_document(shapes_ttl, shapes_base)
        .map_err(|errors| ShapesProductRefusal::Shapes(ShapesError::Text(errors)))?;
    // The base an in-document `@base` established is a second IRI the document was read
    // under; `shapes_base` is declared by the constructor itself.
    if let Some(document_base) = document_base {
        table.declare_loaded(document_base);
    }
    pack_shapes_product_from_dataset_with_options(
        &dataset,
        &prefixes,
        shapes_base,
        shapes_graph,
        None,
        &table,
        options,
        control,
    )
}

/// Write an already-READ shapes dataset out as a prepared product under
/// [`ShapesProfile::CORE`].
///
/// This is the dataset-level twin of [`pack_shapes_product`], and the two share
/// one seam by construction: `pack_shapes_product` parses `shapes_ttl` into a
/// dataset and its document prefix map, then calls straight through to this
/// function, so the two can never compile the shapes graph two different ways.
///
/// The intended caller is a host that has ALREADY read a shapes document into a
/// dataset — the CLI's `shacl pack`, which reads the shapes document and every
/// `--import IRI=FILE` document itself and hands them over as `imports`. The
/// closure is resolved here, by the same constructor every other shapes-graph entry
/// point parses through ([`purrdf_shapes::shapes::from_dataset_with_base`]), and the
/// product carries the merged graph.
///
/// `base` and `shapes_graph` are recorded into the product's parse provenance —
/// see [`purrdf_shapes::shapes::from_dataset_with_base`], the parser this calls —
/// so a restore resolves relative references and exposes `sh:shapesGraph`
/// identically to the document(s) the dataset was read from.
///
/// `box_role_vocab` is the caller-supplied [`BoxRoleVocab`], recorded into the
/// product's identity (the `box-role-vocab` component) exactly as
/// [`purrdf_shapes::shapes::from_dataset_with_base`] records it into a parsed
/// [`Shapes`](purrdf_shapes::shapes::Shapes)'s own provenance. PurRDF mints no
/// vocabulary IRIs, so `None` is a real, first-class answer — the box-role
/// feature stays inactive and the component records ABSENT — rather than a
/// fabricated default standing in for it.
///
/// # Errors
///
/// [`ShapesProductRefusal::Shapes`] when the dataset does not parse as a shapes
/// graph or its `owl:imports` closure is not in hand;
/// [`ShapesProductRefusal::Admission`] when it declares something the product format
/// cannot carry.
pub fn pack_shapes_product_from_dataset(
    dataset: &Arc<RdfDataset>,
    doc_prefixes: &[(String, String)],
    base: Option<&str>,
    shapes_graph: Option<String>,
    box_role_vocab: Option<BoxRoleVocab>,
    imports: &ShapesImports,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<Vec<u8>, ShapesProductRefusal> {
    pack_shapes_product_from_dataset_with_options(
        dataset,
        doc_prefixes,
        base,
        shapes_graph,
        box_role_vocab,
        imports,
        &engine::ValidationOptions::default(),
        control,
    )
}

/// Pack a read dataset through the same requested admission as text packing.
///
/// # Errors
/// Preserves original model, import, profile and preparation refusals.
#[expect(
    clippy::too_many_arguments,
    reason = "the original dataset coordinates, admission options and caller search control are independent inputs"
)]
pub fn pack_shapes_product_from_dataset_with_options(
    dataset: &Arc<RdfDataset>,
    doc_prefixes: &[(String, String)],
    base: Option<&str>,
    shapes_graph: Option<String>,
    box_role_vocab: Option<BoxRoleVocab>,
    imports: &ShapesImports,
    options: &engine::ValidationOptions,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<Vec<u8>, ShapesProductRefusal> {
    let shapes = purrdf_shapes::shapes::from_dataset_with_options(
        dataset,
        base,
        doc_prefixes,
        box_role_vocab,
        shapes_graph,
        imports,
        options,
    )
    .map_err(request_refusal)?;
    prepared_to_product(&PreparedShapes::new(Arc::new(shapes)), control)
        .map_err(ShapesProductRefusal::Admission)
}

/// Write an already-prepared shapes graph out as a product under
/// [`ShapesProfile::CORE`].
///
/// The profile is not a parameter, here or anywhere else in this module: a caller
/// cannot mint a profile (see [`ShapesProfile`]), `CORE` is the only one this build
/// implements, and a binding that took it as an argument would be offering a choice
/// with one arm.
///
/// # Errors
///
/// Any [`ProductDimension`] the writer refuses on — including
/// [`UnsupportedCapability`](ProductDimension::UnsupportedCapability) when
/// `prepared` carries host-injected native functions or custom aggregates, which
/// this entry point cannot identify; use
/// [`prepared_to_product_with_implementations`] for those.
pub fn prepared_to_product(
    prepared: &PreparedShapes,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<Vec<u8>, ShapesProductError> {
    prepared.to_product(&ShapesProfile::CORE, control)
}

/// Write an already-prepared shapes graph that a host injected NATIVE
/// implementations into out as a product under [`ShapesProfile::CORE`], binding it
/// to the build of those implementations.
///
/// # Why a second entry point exists at all
///
/// A product's identity fingerprints the host registries' DECLARATIONS — each
/// injected entry's IRI, arity and volatility — because that is the only part of a
/// registry that reproduces in the process doing the restoring. It is not enough on
/// its own: two builds of a host can register one IRI to two different closures that
/// declare identically and compute different answers, so a product bound to
/// declarations alone would restore against the wrong build of its own natives and
/// validate green. `implementation_identity` is the caller's answer to the question
/// the declarations cannot answer — an opaque byte string naming the build, such as
/// a release version or a commit digest — and it is folded into the product's
/// binding so a restore that names a different one is refused.
///
/// Pair it with [`admit_shapes_product_with_implementations`], which takes the same
/// value on the restore side. Both sides must spell it identically; PurRDF never
/// interprets the bytes.
///
/// # Errors
///
/// [`UnsupportedCapability`](ProductDimension::UnsupportedCapability) when
/// `implementation_identity` is empty — that is the spelling for a host that injects
/// nothing, and [`prepared_to_product`] already means it — plus any dimension the
/// writer refuses on.
pub fn prepared_to_product_with_implementations(
    prepared: &PreparedShapes,
    implementation_identity: &[u8],
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<Vec<u8>, ShapesProductError> {
    prepared.to_product_with_implementation_identity(
        &ShapesProfile::CORE,
        implementation_identity,
        control,
    )
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// **The common path.** Open `product` and admit it, restoring the preparation
/// from the product's memo.
///
/// The host bindings are [`HostBindings::empty`], which is what
/// [`ShapesProfile::CORE`] is defined to need: every capability a product of that
/// profile can exercise is declared by the shapes graph itself. That is also all the
/// four language bindings can use, because none of them can carry a host closure
/// across its own language boundary. A Rust host that DOES inject native SPARQL
/// functions or custom aggregates restores through
/// [`admit_shapes_product_with_implementations`] instead.
///
/// # Errors
///
/// Any structural or identity [`ProductDimension`]. A
/// [`StageId`](ProductDimension::StageId) refusal specifically means these bytes
/// were written by another build of this format — [`rebuild_shapes_product`] is the
/// path for it. A [`FunctionRegistry`](ProductDimension::FunctionRegistry) refusal
/// on a product this process wrote means the product binds host implementations this
/// call wires none of.
pub fn admit_shapes_product(product: &[u8]) -> Result<PreparedShapes, ShapesProductError> {
    ShapesProduct::open(product)?.admit(&ShapesProfile::CORE, &HostBindings::empty())
}

/// **The common path, for a host that injects native implementations.** Open
/// `product` and admit it against the registries this process wires and the build
/// they come from.
///
/// This is the restore twin of [`prepared_to_product_with_implementations`], and the
/// entry point a Rust host reaches for when its shapes graphs call native SPARQL
/// functions or custom aggregates that no shapes graph can describe.
///
/// The four arguments after `product` are exactly what the codec binds for a host:
/// the three registries' DECLARATIONS, plus `implementation_identity` — the opaque
/// byte string naming the build those declarations resolve to. The identity is the
/// half a fingerprint cannot supply: two builds can declare one IRI at one arity and
/// compute different answers, so without it a product prepared against one host's
/// natives would restore against another's and validate under semantics it was never
/// compiled for. Pass the same value the product was prepared under; PurRDF never
/// interprets the bytes.
///
/// A host that injects nothing passes [`admit_shapes_product`] instead, which is
/// this call with three empty registries and an empty identity.
///
/// # Errors
///
/// [`FunctionRegistry`](ProductDimension::FunctionRegistry),
/// [`AggregateRegistry`](ProductDimension::AggregateRegistry) or
/// [`PropertyFunctionRegistry`](ProductDimension::PropertyFunctionRegistry) when the
/// registries wired here, or the build they are identified as, are not the ones the
/// product was prepared against; otherwise every dimension
/// [`admit_shapes_product`] refuses on.
pub fn admit_shapes_product_with_implementations(
    product: &[u8],
    functions: &UserFunctionRegistry,
    aggregates: &AggregateRegistry,
    property_functions: &PropertyFunctionRegistry<'_>,
    implementation_identity: &[u8],
) -> Result<PreparedShapes, ShapesProductError> {
    ShapesProduct::open(product)?.admit(
        &ShapesProfile::CORE,
        // This surface takes no parse configuration, so it declares none. A host
        // that declares a namespace binds it through `purrdf-shapes`' own
        // `HostBindings` rather than through this convenience entry.
        &HostBindings::without_declarations(
            functions,
            aggregates,
            property_functions,
            implementation_identity,
        ),
    )
}

/// **The common path, bound to the product the caller MEANT.** Open `product`,
/// confirm its input binding is `expected_identity`, and only then admit it.
///
/// Everything [`admit_shapes_product`] checks is a question about the executing
/// process — its build, its registries, its class analysis. This adds the one
/// question about the ARTIFACT: *is this the product I asked for?* Without it a
/// consumer that names the wrong file is handed a successful restore and a
/// well-formed report about a shapes graph nobody asked about, which is the silent
/// wrong answer the whole codec exists to rule out.
///
/// `expected_identity` is the 32-byte digest of the product's input binding, the
/// same value [`explain_shapes_product`] renders on its `identity-digest` line.
/// [`parse_identity_digest`] turns that rendering back into one, so every surface
/// that carries the selector as text reads and writes one spelling.
///
/// # Errors
///
/// [`ShapesGraph`](ProductDimension::ShapesGraph) when the product's binding is not
/// the required one, and otherwise every dimension [`admit_shapes_product`] refuses
/// on.
pub fn admit_shapes_product_expecting(
    product: &[u8],
    expected_identity: &[u8; 32],
) -> Result<PreparedShapes, ShapesProductError> {
    ShapesProduct::open(product)?.admit_expecting(
        &ShapesProfile::CORE,
        &HostBindings::empty(),
        expected_identity,
    )
}

/// Read a 32-byte identity selector back out of the text a host carries it as.
///
/// The accepted spelling is 64 hexadecimal digits — exactly what
/// [`explain_shapes_product`]'s `identity-digest` line prints, so the digest a
/// consumer reads off an artifact can be handed straight back without editing. Case
/// is not significant on the way in: the renderer emits lowercase, but a selector
/// that travelled through a shell, a spreadsheet or a CI variable may not have
/// stayed that way, and refusing `9F2C…` for a shape the mechanism does not care
/// about would be refusing input that is actually valid.
///
/// Nothing about a malformed selector is a statement about a product — no product
/// has been opened, and none may be, so this refuses with prose and no
/// [`ProductDimension`]. Each host raises it through its own argument-error channel
/// rather than through the admission one, for the same reason
/// [`ShapesProductRefusal::Shapes`] carries no dimension.
///
/// # Errors
///
/// A prescriptive message naming the fix when `text` is not 64 hexadecimal digits.
pub fn parse_identity_digest(text: &str) -> Result<[u8; 32], String> {
    let trimmed = text.trim();
    purrdf_hash::hex::decode_32(trimmed).ok_or_else(|| {
        format!(
            "an expected product identity is the 64 hexadecimal digits of the product's input \
             binding, and `{trimmed}` is not that; read the value off the product you mean — \
             `purrdf shacl explain` prints it on its `identity-digest` line — and pass it \
             unchanged"
        )
    })
}

/// **The forward-compatibility path.** Open `product` and re-derive the preparation
/// from the shapes dataset the product carries, ignoring its memo.
///
/// No RDF text is parsed and no file is read: the dataset travels inside the
/// product, under the envelope's own digests.
///
/// # Errors
///
/// Any structural [`ProductDimension`], and
/// [`Malformed`](ProductDimension::Malformed) when the carried dataset does not
/// re-derive as a shapes graph under the product's recorded parse inputs.
pub fn rebuild_shapes_product(product: &[u8]) -> Result<PreparedShapes, ShapesProductError> {
    ShapesProduct::open(product)?.rebuild(&ShapesProfile::CORE, &HostBindings::empty())
}

/// **The forward-compatibility path, bound to the product the caller MEANT.** Open
/// `product`, confirm its input binding is `expected_identity`, and only then
/// re-derive the preparation from its carried dataset.
///
/// A stage id this build does not know is not a reason to stop asking *is this the
/// product I asked for?* — see [`admit_shapes_product_expecting`] for why that
/// question is checked ahead of everything the codec itself decides, and
/// [`purrdf_shapes::product::ShapesProductView::rebuild_expecting`] for why the
/// same 32-byte comparison is exactly as free on this path as it is there: the
/// envelope's identity region is decoded and authenticated by
/// [`ShapesProduct::open`] independently of whether the stage id is one this build
/// recognizes.
///
/// # Errors
///
/// [`ShapesGraph`](ProductDimension::ShapesGraph) when the product's binding is not
/// the required one, and otherwise every dimension [`rebuild_shapes_product`]
/// refuses on.
pub fn rebuild_shapes_product_expecting(
    product: &[u8],
    expected_identity: &[u8; 32],
) -> Result<PreparedShapes, ShapesProductError> {
    ShapesProduct::open(product)?.rebuild_expecting(
        &ShapesProfile::CORE,
        &HostBindings::empty(),
        expected_identity,
    )
}

/// **The cold path.** Open `product` and independently corroborate its shapes
/// dataset's canonical identity against the one its binding claims.
///
/// Never called from a restore — canonicalizing a shapes graph's blank nodes can
/// cost more than the shapes parse a product exists to eliminate. This is the
/// surface a `verify` subcommand or a conformance harness reaches for.
///
/// # Errors
///
/// [`DatasetIdentity`](ProductDimension::DatasetIdentity) when the dataset does not
/// canonicalize to the digest the identity records, plus the structural dimensions
/// opening the product reports.
pub fn certify_shapes_product(
    product: &[u8],
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<(), ShapesProductError> {
    ShapesProduct::open(product)?.certify(control)
}

/// Open `product` and render everything it says about itself, WITHOUT admitting it.
///
/// This is what makes a named refusal actionable rather than a log line: a caller
/// whose restore was refused on [`Prefixes`](ProductDimension::Prefixes) can read
/// which prefix map the product was actually compiled under and fix its own
/// configuration, instead of guessing or rebuilding blindly.
///
/// # The rendering
///
/// Deterministic `key value` lines, in a fixed order, terminated by a newline —
/// the same shape [`crate::regime::render_reasoning_report`] uses, and for the same
/// reason: it is the one form every host can carry across its own boundary
/// unchanged, and a consumer can split it on whitespace without a parser.
///
/// ```text
/// format-version 1
/// stage-id <64 lowercase hex>
/// stage-known true|false
/// identity-digest <64 lowercase hex>
/// identity-components <count>
/// identity <label> <value>        (one per component, in the identity's own order)
/// parse-base <iri>|none
/// parse-shapes-graph <iri>|none
/// parse-prefixes <count>
/// parse-prefix <prefix> <namespace>   (one per declaration, in parse order)
/// ```
///
/// `stage-known` is the fact a caller acts on: `false` says this build's
/// [`admit_shapes_product`] will refuse these bytes and
/// [`rebuild_shapes_product`] is the path that still restores them.
///
/// An identity component's value is rendered as `"text"` when it is printable
/// UTF-8 (the empty value as `""`) and `0x<hex>` otherwise, through the
/// envelope's own renderer ([`purrdf_core::artifact::identity::render_value`]) —
/// most of them are digests, and a digest shown as mojibake helps nobody.
///
/// # Errors
///
/// Any structural [`ProductDimension`]: these bytes must be a well-formed product
/// of this format before there is anything to describe.
pub fn explain_shapes_product(product: &[u8]) -> Result<String, ShapesProductError> {
    use std::fmt::Write as _;

    let view = ShapesProduct::open(product)?;
    let identity = view.declared_identity();
    let provenance = view.declared_provenance();

    let mut out = String::new();
    let _ = writeln!(out, "format-version {}", view.format_version());
    let _ = writeln!(out, "stage-id {}", Lower(view.stage_id()));
    let _ = writeln!(out, "stage-known {}", view.stage_id() == &STAGE_ID);
    let _ = writeln!(out, "identity-digest {}", Lower(identity.digest()));
    let _ = writeln!(out, "identity-components {}", identity.components().len());
    for component in identity.components() {
        let _ = writeln!(
            out,
            "identity {} {}",
            component.label(),
            render_value(component.value())
        );
    }
    let _ = writeln!(out, "parse-base {}", provenance.base().unwrap_or("none"));
    let _ = writeln!(
        out,
        "parse-shapes-graph {}",
        provenance.shapes_graph().unwrap_or("none")
    );
    let _ = writeln!(out, "parse-prefixes {}", provenance.doc_prefixes().len());
    for (prefix, namespace) in provenance.doc_prefixes() {
        let _ = writeln!(out, "parse-prefix {prefix} {namespace}");
    }
    Ok(out)
}

/// One identity component on which two diffed products disagreed — see
/// [`ShapesProductDiff`].
///
/// `None` on either side means that side carries no component under this
/// label at all: a different SET of tracked components is as real a
/// difference as two products disagreeing about a shared one, and this is
/// how that case stays distinguishable from "both sides carry it, and the
/// bytes differ".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityComponentDiff {
    /// The component's stable label (e.g. `box-role-vocab`).
    pub label: String,
    /// The value the LEFT product (`a`) declared under this label, if any.
    pub a: Option<Vec<u8>>,
    /// The value the RIGHT product (`b`) declared under this label, if any.
    pub b: Option<Vec<u8>>,
}

/// The result of comparing two prepared products' declared identities WITHOUT
/// admitting either — see [`diff_shapes_products`].
///
/// Every component this repository's own writer produces is a fingerprint (a
/// digest, or a small fixed-shape encoding), so [`Self::differences`] is what a
/// caller actually wants: not "these differ" but "on which of the eleven
/// tracked inputs, and what did each side declare".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapesProductDiff {
    differences: Vec<IdentityComponentDiff>,
}

impl ShapesProductDiff {
    /// Whether the two products declared identical identities.
    #[must_use]
    pub fn identical(&self) -> bool {
        self.differences.is_empty()
    }

    /// The differing components, by label, in the order compared: the LEFT
    /// product's own component order, then any label only the RIGHT product
    /// carries.
    #[must_use]
    pub fn differences(&self) -> &[IdentityComponentDiff] {
        &self.differences
    }
}

impl std::fmt::Display for ShapesProductDiff {
    /// Deterministic `key value` lines, the same rendering rule
    /// [`explain_shapes_product`] uses for a single component's value —
    /// quoted text when the value is printable UTF-8, lowercase hex
    /// otherwise, and `missing` when a side carries no component under this
    /// label:
    ///
    /// ```text
    /// diff-count <N>
    /// diff <label> <value-in-a> <value-in-b>   (one per differing component)
    /// ```
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "diff-count {}", self.differences.len())?;
        for component in &self.differences {
            writeln!(
                f,
                "diff {} {} {}",
                component.label,
                render_optional_component(component.a.as_deref()),
                render_optional_component(component.b.as_deref())
            )?;
        }
        Ok(())
    }
}

/// Open two prepared products WITHOUT admitting either, and compare their
/// declared identities component by component.
///
/// This is what makes a refusal on a NAMED dimension actionable between two
/// artifacts rather than just one: `explain` answers "what does THIS product
/// say it was compiled from", and an operator whose restore was refused on
/// `prefixes` still has to run it twice and compare the rendering by eye to
/// find which declaration moved. `diff_shapes_products` is that comparison,
/// done once, over the SAME decoded components `explain_shapes_product`
/// renders — so the two can never disagree about what a component's value is.
///
/// # This never admits, so an unrecognized stage id is not a reason to refuse
///
/// [`ShapesProduct::open`] verifies the envelope and decodes the identity as a
/// self-describing labelled byte sequence; it does not consult this build's
/// own [`STAGE_ID`] or model at all (that only happens inside `admit`/
/// `rebuild`). So two products can be diffed even when one, or both, carry a
/// preparation stage id this build does not recognize — which is exactly the
/// situation an operator reaches for a diff to make sense of: "these two
/// don't even admit here; what, concretely, is different about them?"
///
/// # Errors
///
/// Any structural [`ProductDimension`]: each side must be a well-formed
/// product of this format before there is anything to compare.
pub fn diff_shapes_products(a: &[u8], b: &[u8]) -> Result<ShapesProductDiff, ShapesProductError> {
    let view_a = ShapesProduct::open(a)?;
    let view_b = ShapesProduct::open(b)?;
    let identity_a = view_a.declared_identity();
    let identity_b = view_b.declared_identity();

    // The LEFT product's own order, then any RIGHT-only labels appended in the
    // right product's order — deterministic and total over the union of the
    // two label sets, with no dependency on either side's component COUNT.
    let mut labels: Vec<&str> = Vec::new();
    for component in identity_a.components() {
        if !labels.contains(&component.label()) {
            labels.push(component.label());
        }
    }
    for component in identity_b.components() {
        if !labels.contains(&component.label()) {
            labels.push(component.label());
        }
    }

    let mut differences = Vec::new();
    for label in labels {
        let value_a = identity_a.component(label);
        let value_b = identity_b.component(label);
        if value_a != value_b {
            differences.push(IdentityComponentDiff {
                label: label.to_owned(),
                a: value_a.map(<[u8]>::to_vec),
                b: value_b.map(<[u8]>::to_vec),
            });
        }
    }
    Ok(ShapesProductDiff { differences })
}

/// Admit `product` and validate `data_nt` (N-Triples) with it, rendering the SHACL
/// report to a SARIF 2.1.0 JSON string.
///
/// This is the capability's POINT on every binding: a product is compiled once and
/// then used, and a surface that could only write and inspect one would ship an
/// artifact with no consumer. The validation is
/// [`engine::validate_dataset_with_shapes_graph`] over the admitted shapes — the
/// same function `validate` and every other host reaches — so restoring a product
/// and parsing its shapes graph reach the identical verdict rather than two
/// independently-derived ones.
///
/// # Errors
///
/// [`ShapesProductRefusal::Admission`] when the product is refused, and
/// [`ShapesProductRefusal::Shapes`] when the DATA graph does not parse or the
/// validation hard-fails — the arm that carries "no product dimension names this",
/// which is exactly true of a malformed data graph.
pub fn validate_with_shapes_product(
    product: &[u8],
    data_nt: &str,
    options: &SarifOptions,
) -> Result<String, ShapesProductRefusal> {
    validate_with_product(product, data_nt, None, options)
}

/// Admit `product` — only if its input binding is `expected_identity` — and validate
/// `data_nt` (N-Triples) with it, rendering the SHACL report to a SARIF 2.1.0 JSON
/// string.
///
/// The bound twin of [`validate_with_shapes_product`], and the shape every non-Rust
/// host reaches for: the hosts validate through one call rather than holding a
/// restored preparation across their own language boundary, so the expectation has
/// to travel with the validation. See [`admit_shapes_product_expecting`] for why an
/// unbound restore is the one door the codec did not guard.
///
/// # Errors
///
/// [`ShapesProductRefusal::Admission`] on
/// [`ShapesGraph`](ProductDimension::ShapesGraph) when the product's binding is not
/// the required one, on any other dimension the product is refused for, and
/// [`ShapesProductRefusal::Shapes`] when the DATA graph does not parse or the
/// validation hard-fails.
pub fn validate_with_shapes_product_expecting(
    product: &[u8],
    data_nt: &str,
    expected_identity: &[u8; 32],
    options: &SarifOptions,
) -> Result<String, ShapesProductRefusal> {
    validate_with_product(product, data_nt, Some(expected_identity), options)
}

/// **The forward-compatibility path.** Rebuild `product` — re-deriving the
/// preparation from its carried dataset rather than admitting its memo — and
/// validate `data_nt` (N-Triples) with it, rendering the SHACL report to a SARIF
/// 2.1.0 JSON string.
///
/// The rebuild twin of [`validate_with_shapes_product`], for the one binding this
/// module serves that has no way to inspect a `stage-known false` line and retry:
/// a host driving this in one call needs the rescue to happen automatically when
/// the memo is one this build cannot read, and [`rebuild_shapes_product`] is that
/// rescue. It is also the answer a CURRENT product gets when a caller reaches for
/// this path anyway — [`rebuild`](purrdf_shapes::product::ShapesProductView::rebuild)
/// re-derives from the SAME carried dataset [`admit_shapes_product`] restores a
/// memo of, so the two reach the identical report.
///
/// # Errors
///
/// [`ShapesProductRefusal::Admission`] when the product is refused — most notably
/// [`Malformed`](ProductDimension::Malformed) when the carried dataset does not
/// re-derive as a shapes graph — and [`ShapesProductRefusal::Shapes`] when the DATA
/// graph does not parse or the validation hard-fails.
pub fn validate_with_rebuilt_shapes_product(
    product: &[u8],
    data_nt: &str,
    options: &SarifOptions,
) -> Result<String, ShapesProductRefusal> {
    validate_with_rebuilt_product(product, data_nt, None, options)
}

/// **The forward-compatibility path, bound to the product the caller MEANT.**
/// Rebuild `product` — only if its input binding is `expected_identity` — and
/// validate `data_nt` (N-Triples) with it, rendering the SHACL report to a SARIF
/// 2.1.0 JSON string.
///
/// The bound twin of [`validate_with_rebuilt_shapes_product`], for the same
/// reason [`validate_with_shapes_product_expecting`] exists beside
/// [`validate_with_shapes_product`]: a host driving this in one call has no
/// separate step to check an identity before it commits to the rescue, so the
/// expectation has to travel with the rebuild. An unknown stage id is not a
/// reason to stop asking *is this the product I asked for?* — see
/// [`rebuild_shapes_product_expecting`] for why the comparison runs first, ahead
/// of the re-derivation, exactly as it does on the admission path.
///
/// # Errors
///
/// [`ShapesProductRefusal::Admission`] on
/// [`ShapesGraph`](ProductDimension::ShapesGraph) when the product's binding is
/// not the required one, on any other dimension [`rebuild_shapes_product`]
/// refuses on, and [`ShapesProductRefusal::Shapes`] when the DATA graph does not
/// parse or the validation hard-fails.
pub fn validate_with_rebuilt_shapes_product_expecting(
    product: &[u8],
    data_nt: &str,
    expected_identity: &[u8; 32],
    options: &SarifOptions,
) -> Result<String, ShapesProductRefusal> {
    validate_with_rebuilt_product(product, data_nt, Some(expected_identity), options)
}

/// [`validate_with_shapes_product`], or [`validate_with_shapes_product_expecting`] when
/// `expected_identity` names the product required, under the dated XPath law
/// `xpath_regex` selects with the production bounds ([`Limits::new`]). `None` is the
/// compatibility entry's exact log.
///
/// The product is admitted exactly as on the compatibility path, and is unchanged by the
/// selection: the law is a property of the evaluation, so the restored preparation's
/// carried analysis and provenance are the ones validated with.
///
/// # Errors
///
/// [`SelectedProductError::Product`] for every refusal the compatibility entry gives;
/// [`SelectedProductError::Law`] for a native pattern resource the law withheld or a
/// SHACL-SPARQL query's operational diagnostic.
pub fn validate_with_shapes_product_with_xpath_regex(
    product: &[u8],
    data_nt: &str,
    expected_identity: Option<&[u8; 32]>,
    options: &SarifOptions,
    xpath_regex: Option<Profile>,
) -> Result<String, SelectedProductError> {
    let Some(profile) = xpath_regex else {
        return Ok(validate_with_product(
            product,
            data_nt,
            expected_identity,
            options,
        )?);
    };
    let prepared = if options.validation.recursion.is_some() {
        restore_shapes_product_with_options(product, &options.validation, expected_identity, false)
            .map_err(request_refusal)?
    } else {
        match expected_identity {
            None => admit_shapes_product(product),
            Some(expected) => admit_shapes_product_expecting(product, expected),
        }
        .map_err(ShapesProductRefusal::from)?
    };
    validate_prepared_with_xpath_regex(prepared, data_nt, options, profile)
}

/// [`validate_with_rebuilt_shapes_product`], or
/// [`validate_with_rebuilt_shapes_product_expecting`] when `expected_identity` names the
/// product required, under the dated XPath law `xpath_regex` selects, exactly as
/// [`validate_with_shapes_product_with_xpath_regex`] selects one on the admission path.
///
/// # Errors
///
/// As [`validate_with_shapes_product_with_xpath_regex`].
pub fn validate_with_rebuilt_shapes_product_with_xpath_regex(
    product: &[u8],
    data_nt: &str,
    expected_identity: Option<&[u8; 32]>,
    options: &SarifOptions,
    xpath_regex: Option<Profile>,
) -> Result<String, SelectedProductError> {
    let Some(profile) = xpath_regex else {
        return Ok(validate_with_rebuilt_product(
            product,
            data_nt,
            expected_identity,
            options,
        )?);
    };
    let prepared = if options.validation.recursion.is_some() {
        restore_shapes_product_with_options(product, &options.validation, expected_identity, true)
            .map_err(request_refusal)?
    } else {
        match expected_identity {
            None => rebuild_shapes_product(product),
            Some(expected) => rebuild_shapes_product_expecting(product, expected),
        }
        .map_err(ShapesProductRefusal::from)?
    };
    validate_prepared_with_xpath_regex(prepared, data_nt, options, profile)
}

/// [`validate_prepared`] under the dated law `profile`: the same data-graph parse and the
/// same request options, with the restored preparation bound under the selection.
fn validate_prepared_with_xpath_regex(
    prepared: PreparedShapes,
    data_nt: &str,
    options: &SarifOptions,
    profile: Profile,
) -> Result<String, SelectedProductError> {
    let data = parse_data_nt(data_nt)?;
    // The request's options travel with the call, not with the product, exactly as on
    // the compatibility path.
    let prepared = if prepared.shapes().validation_options() == &options.validation {
        prepared
    } else {
        prepared.with_validation_options(options.validation.clone())
    };
    let report = prepared
        .with_xpath_regex(profile, Limits::new())
        .bind_shared_dataset(data)?
        .validate()?;
    Ok(report_to_sarif_string(&report, options))
}

/// The data graph a product validation reads, its parse failure the refusal no product
/// dimension names.
fn parse_data_nt(data_nt: &str) -> Result<Arc<RdfDataset>, ShapesProductRefusal> {
    purrdf_shapes::text_ingest::parse_ntriples_to_dataset(data_nt)
        .map_err(|errors| ShapesProductRefusal::Shapes(ShapesError::Text(errors)))
}

/// The ONE rebuild-validation body, with the caller's expectation as its only
/// variable — the same arrangement [`validate_with_product`] makes for the
/// admission path.
fn validate_with_rebuilt_product(
    product: &[u8],
    data_nt: &str,
    expected_identity: Option<&[u8; 32]>,
    options: &SarifOptions,
) -> Result<String, ShapesProductRefusal> {
    let prepared =
        restore_shapes_product_with_options(product, &options.validation, expected_identity, true)
            .map_err(request_refusal)?;
    validate_prepared(&prepared, data_nt, options)
}

/// The ONE product-validation body, with the caller's expectation as its only
/// variable — the same arrangement `purrdf-shapes` makes one layer down, where
/// `admit` and `admit_expecting` are two entry points over one admission sequence.
///
/// Two entry points rather than two bodies: a bound validation that restored the
/// product through a second sequence of steps would be a second answer about one
/// artifact, and the expectation exists precisely to stop a second answer.
fn validate_with_product(
    product: &[u8],
    data_nt: &str,
    expected_identity: Option<&[u8; 32]>,
    options: &SarifOptions,
) -> Result<String, ShapesProductRefusal> {
    let prepared =
        restore_shapes_product_with_options(product, &options.validation, expected_identity, false)
            .map_err(request_refusal)?;
    validate_prepared(&prepared, data_nt, options)
}

/// Validate `data_nt` (N-Triples) against an already-restored preparation,
/// rendering the SHACL report to a SARIF 2.1.0 JSON string.
///
/// The one tail every restore route shares — admitted, bound-admitted, or
/// rebuilt — so a data-graph parse failure or a validation hard-fail is reported
/// identically regardless of which door the preparation came through.
fn validate_prepared(
    prepared: &PreparedShapes,
    data_nt: &str,
    options: &SarifOptions,
) -> Result<String, ShapesProductRefusal> {
    let data = parse_data_nt(data_nt)?;
    // A product was prepared before this data graph existed and cannot take a graph the
    // data graph links (SHACL 1.2 Core section 6.4) in: the engine refuses a link the
    // product does not hold with the typed `ShapesError::Imports`, which every host reads
    // the refusal's kind and IRIs from.
    // The request's options travel with the call, not with the product: a
    // restored preparation answers under the default set until a request names
    // another, and only then is the shapes value copied to carry it.
    let configured;
    let selected = if prepared.shapes().validation_options() == &options.validation {
        prepared
    } else {
        configured = prepared
            .clone()
            .with_validation_options(options.validation.clone());
        &configured
    };
    let report = selected
        .validate_shared_dataset(data, None)
        .map_err(ShapesProductRefusal::Shapes)?;
    Ok(report_to_sarif_string(&report, options))
}

/// Restore through the existing product seam under the current validation bundle.
/// Options are admitted before declaration reconstruction and registry installation.
/// # Errors
/// Returns actual product dimensions, dated admission or profile conflicts.
pub fn restore_shapes_product_with_options(
    product: &[u8],
    options: &engine::ValidationOptions,
    expected_identity: Option<&[u8; 32]>,
    rebuild: bool,
) -> Result<PreparedShapes, CompleteValidationError> {
    let view = ShapesProduct::open(product)?;
    let host = HostBindings::empty();
    match (rebuild, expected_identity) {
        (false, None) => view.admit_with_options(&ShapesProfile::CORE, &host, options),
        (false, Some(expected)) => {
            view.admit_expecting_with_options(&ShapesProfile::CORE, &host, expected, options)
        }
        (true, None) => view.rebuild_with_options(&ShapesProfile::CORE, &host, options),
        (true, Some(expected)) => {
            view.rebuild_expecting_with_options(&ShapesProfile::CORE, &host, expected, options)
        }
    }
}

fn request_refusal(error: CompleteValidationError) -> ShapesProductRefusal {
    match error {
        CompleteValidationError::Preparation(error) => ShapesProductRefusal::Admission(error),
        CompleteValidationError::Shapes(error) => ShapesProductRefusal::Shapes(error),
        error => match Shared::try_new(error) {
            Ok(cause) => ShapesProductRefusal::Request(cause),
            Err(_) => {
                ShapesProductRefusal::Shapes(ShapesError::Storage(StorageError::AllocationFailed))
            }
        },
    }
}

// ---------------------------------------------------------------------------
// Rendering helpers
// ---------------------------------------------------------------------------

/// [`render_value`] over a component that may not exist on one side of a
/// [`ShapesProductDiff`] at all — rendered as the bare word `missing`, which is
/// not a value [`render_value`] can ever itself produce (every byte
/// string it renders is either quoted text or an `0x`-prefixed hex run).
fn render_optional_component(value: Option<&[u8]>) -> String {
    value.map_or_else(|| "missing".to_owned(), render_value)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    #[test]
    fn an_identity_component_renders_empty_as_quoted_text_and_bytes_as_hex() {
        use super::render_optional_component;
        assert_eq!(render_optional_component(Some(b"")), "\"\"");
        assert_eq!(render_optional_component(Some(&[0xff, 0x00])), "0xff00");
        assert_eq!(render_optional_component(Some(b"v1.2")), "\"v1.2\"");
        assert_eq!(render_optional_component(None), "missing");
    }

    use super::{
        PreparedShapes, SelectedProductError, ShapesProductError, ShapesProductRefusal,
        admit_shapes_product, admit_shapes_product_expecting,
        admit_shapes_product_with_implementations, certify_shapes_product, explain_shapes_product,
        pack_shapes_product, pack_shapes_product_from_dataset, parse_identity_digest,
        prepared_to_product, prepared_to_product_with_implementations, rebuild_shapes_product,
        rebuild_shapes_product_expecting, validate_with_rebuilt_shapes_product,
        validate_with_rebuilt_shapes_product_expecting, validate_with_shapes_product,
        validate_with_shapes_product_expecting,
    };
    use crate::SarifOptions;
    use purrdf_shapes::ShapesImportError;
    use purrdf_shapes::product::ProductDimension;
    use purrdf_shapes::text_ingest::{parse_turtle_document, parse_turtle_to_dataset};

    #[test]
    fn recursive_catalog_pack_retains_the_original_structured_failure() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let refusal = pack_shapes_product(
            "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             @prefix ex: <http://example.org/> .\n\
             ex:S sh:node ex:S .",
            None,
            &[],
            &mut control,
        )
        .expect_err("packing must not accept a recursive catalog without semantics");
        assert_eq!(refusal.dimension(), None);
        assert!(refusal.message().contains("cyclic SHACL shape reference"));
        let ShapesProductRefusal::Shapes(purrdf_shapes::ShapesError::Recursion(cycle)) = refusal
        else {
            panic!("the product boundary must preserve the native recursion refusal");
        };
        assert_eq!(cycle.members(), ["<http://example.org/S>"]);
        assert_eq!(cycle.edges().len(), 1);
    }

    #[test]
    fn recursion_options_reach_both_catalog_pack_paths_before_admission() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        use purrdf_shapes::engine::ValidationOptions;
        use purrdf_shapes::recursion::{RecursionOptions, RecursionSemantics};
        let source = "@prefix sh: <http://www.w3.org/ns/shacl#> . <http://example.org/S> sh:node <http://example.org/S> .";
        let document = parse_turtle_document(source, None).expect("document");
        let dataset = parse_turtle_to_dataset(source, None).expect("dataset");
        for semantics in [RecursionSemantics::Lfp, RecursionSemantics::Gfp] {
            let options = ValidationOptions::default().with_recursion(RecursionOptions {
                semantics,
                max_pairs: u64::MAX,
                max_iterations: u64::MAX,
            });
            let text = super::pack_shapes_product_with_options(
                source,
                None,
                None,
                &[],
                &options,
                &mut control,
            )
            .expect("selected text pack");
            let parsed = super::pack_shapes_product_from_dataset_with_options(
                &dataset,
                &document.prefixes,
                None,
                None,
                None,
                &purrdf_shapes::ShapesImports::new(),
                &options,
                &mut control,
            )
            .expect("selected dataset pack");
            assert_eq!(text, parsed);
            super::restore_shapes_product_with_options(&text, &options, None, false)
                .expect("selected product admission");
            assert!(
                admit_shapes_product(&text).is_err(),
                "default restore must not invent a selection"
            );
        }
    }

    const SHAPES: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
        @prefix ex: <http://example.org/> .\n\
        @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
        ex:PersonShape a sh:NodeShape ;\n\
          sh:targetClass ex:Person ;\n\
          sh:property [ sh:path ex:age ; sh:datatype xsd:integer ] .\n";

    /// The same shapes graph as [`SHAPES`], plus an `owl:imports` of `ex:lib` — refused
    /// without an import table, packed with one.
    const SHAPES_WITH_UNRESOLVED_IMPORT: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
        @prefix ex: <http://example.org/> .\n\
        @prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
        @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
        <http://example.org/> a owl:Ontology ;\n\
          owl:imports <http://example.org/lib> .\n\
        ex:PersonShape a sh:NodeShape ;\n\
          sh:targetClass ex:Person ;\n\
          sh:property [ sh:path ex:age ; sh:datatype xsd:integer ] .\n";

    const DATA: &str = "<http://example.org/alice> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .\n\
        <http://example.org/alice> <http://example.org/age> \"nope\" .\n";

    #[test]
    fn a_product_round_trips_through_every_reader() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let product = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        admit_shapes_product(&product).expect("admit");
        rebuild_shapes_product(&product).expect("rebuild");
        certify_shapes_product(&product, &mut control).expect("certify");

        let explained = explain_shapes_product(&product).expect("explain");
        assert!(explained.starts_with("format-version 1\n"));
        assert!(explained.contains("stage-known true\n"));
        assert!(explained.contains("identity profile \"purrdf-shacl-core-v1\"\n"));

        // The product validates the same data the shapes document does, through
        // the same engine entry point.
        let sarif = validate_with_shapes_product(&product, DATA, &SarifOptions::default())
            .expect("validate with the product");
        assert!(sarif.contains("\"version\": \"2.1.0\""));
        assert!(sarif.contains("\"level\": \"error\""));

        // The rebuild route reaches the identical report for a CURRENT product: a
        // caller who reaches for the forward-compatibility path anyway must not get
        // a second, divergent answer.
        let rebuilt_sarif =
            validate_with_rebuilt_shapes_product(&product, DATA, &SarifOptions::default())
                .expect("validate with the rebuilt product");
        assert_eq!(sarif, rebuilt_sarif);
    }

    /// A request's conformance-disallow set reaches a validation through a
    /// restored product — admitted and rebuilt alike — and the default set is the
    /// control that answers differently.
    #[test]
    fn a_product_validation_honours_the_request_disallow_set() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let warning = SHAPES.replace(
            "sh:path ex:age ;",
            "sh:path ex:age ; sh:severity sh:Warning ;",
        );
        let product = pack_shapes_product(&warning, None, &[], &mut control).expect("shapes pack");
        let conforms = |sarif: String| -> purrdf_lex::json::Value {
            let log = purrdf_lex::json::read(&sarif).expect("json");
            log["runs"][0]["properties"]["shaclConforms"].clone()
        };
        let relaxed = SarifOptions {
            validation: purrdf_shapes::engine::ValidationOptions::default()
                .with_conformance_disallows(
                    purrdf_shapes::report::ConformanceDisallows::new([
                        purrdf_shapes::report::Severity::Violation,
                    ])
                    .expect("non-empty"),
                ),
            ..SarifOptions::default()
        };
        assert_eq!(
            conforms(
                validate_with_shapes_product(&product, DATA, &SarifOptions::default())
                    .expect("validates")
            ),
            false
        );
        assert_eq!(
            conforms(validate_with_shapes_product(&product, DATA, &relaxed).expect("validates")),
            true
        );
        assert_eq!(
            conforms(
                validate_with_rebuilt_shapes_product(&product, DATA, &relaxed).expect("validates")
            ),
            true
        );
    }

    #[test]
    fn a_corrupt_product_is_refused_on_a_named_dimension() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let product = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");

        // A whole, well-sized product whose MAGIC was overwritten: these bytes
        // were never a prepared shapes product, and the outermost check says so.
        let mut wrong_magic = product.clone();
        wrong_magic[0] = b'X';
        let refusal = certify_shapes_product(&wrong_magic, &mut control)
            .expect_err("a foreign magic is refused");
        assert_eq!(refusal.dimension(), ProductDimension::Magic);

        // The neighbouring VALID case still succeeds — a refusal is a claim too,
        // and a byte restored is a product admitted.
        certify_shapes_product(&product, &mut control)
            .expect("the unmodified product still certifies");
    }

    #[test]
    fn a_shapes_parse_failure_names_no_dimension() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let refusal =
            pack_shapes_product("@@@ not turtle", None, &[], &mut control).expect_err("refused");
        assert!(matches!(refusal, ShapesProductRefusal::Shapes(_)));
        assert_eq!(refusal.dimension(), None);
        assert_eq!(refusal.dimension_label(), None);

        // …while an admission refusal carries its label all the way out.
        let mut wrong_magic =
            pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        wrong_magic[0] = b'X';
        let admission: ShapesProductRefusal = certify_shapes_product(&wrong_magic, &mut control)
            .expect_err("refused")
            .into();
        assert_eq!(admission.dimension_label(), Some("magic"));
        assert!(admission.to_string().starts_with("magic: "));
        let selected = SelectedProductError::from(admission.clone());
        let record = purrdf_testkit::error_capture::Capture::read(&selected);
        let cause = record.child("cause");
        assert_eq!(cause.code, "shacl-product-admission");
        assert!(matches!(
            cause.child("cause").field("dimension"),
            purrdf_hash::error::ErrorValue::Code("magic")
        ));
        // The message channel carries the prose WITHOUT the label doubled into it.
        assert!(!admission.message().starts_with("magic: "));
    }

    /// The core equivalence [`pack_shapes_product_from_dataset`] exists to guarantee: a
    /// caller who parses the same Turtle into a dataset itself and calls the dataset-level
    /// entry point gets byte-IDENTICAL bytes to the text-level one, for a graph with no
    /// imports. `pack_shapes_product` is implemented in terms of this function precisely so
    /// the two can never drift — this test pins that down from the outside as well.
    #[test]
    fn the_dataset_entry_point_matches_the_text_entry_point_byte_for_byte() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let via_text =
            pack_shapes_product(SHAPES, None, &[], &mut control).expect("text entry point");

        let dataset = parse_turtle_to_dataset(SHAPES, None).expect("dataset parse");
        let prefixes = parse_turtle_document(SHAPES, None)
            .expect("fixture parses")
            .prefixes;
        let via_dataset = pack_shapes_product_from_dataset(
            &dataset,
            &prefixes,
            None,
            None,
            None,
            &purrdf_shapes::ShapesImports::new(),
            &mut control,
        )
        .expect("dataset entry point");

        assert_eq!(
            via_text, via_dataset,
            "the two pack entry points must agree byte for byte on a graph with no imports"
        );
    }

    /// The neighbouring VALID case for the test above: a base and no imports still packs
    /// identically through both entry points, so the equivalence is not an artifact of
    /// `base = None`.
    #[test]
    fn the_dataset_entry_point_matches_the_text_entry_point_with_a_base() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let base = Some("https://example.org/shapes");
        let via_text =
            pack_shapes_product(SHAPES, base, &[], &mut control).expect("text entry point");

        let dataset = parse_turtle_to_dataset(SHAPES, base).expect("dataset parse");
        let prefixes = parse_turtle_document(SHAPES, None)
            .expect("fixture parses")
            .prefixes;
        let via_dataset = pack_shapes_product_from_dataset(
            &dataset,
            &prefixes,
            base,
            None,
            None,
            &purrdf_shapes::ShapesImports::new(),
            &mut control,
        )
        .expect("dataset entry point");

        assert_eq!(via_text, via_dataset);
    }

    /// An `owl:imports` nothing in the host's table resolves is a HARD refusal rather
    /// than a silently smaller shapes graph — the typed import error every shapes-graph
    /// entry point raises, before any product exists, so no dimension names it.
    #[test]
    fn refuses_an_unresolved_import_with_the_typed_import_error() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let refusal = pack_shapes_product(SHAPES_WITH_UNRESOLVED_IMPORT, None, &[], &mut control)
            .expect_err("an unresolved owl:imports is refused");
        assert_eq!(refusal.dimension(), None);
        assert_eq!(
            refusal.import_error(),
            Some(&ShapesImportError::Unresolved {
                iris: vec!["http://example.org/lib".to_owned()]
            })
        );
    }

    /// The neighbour: the same shapes graph WITH the imported document in the table packs,
    /// and the product carries the imported shape — observed by a result the importing
    /// document alone cannot produce.
    #[test]
    fn a_supplied_import_is_packed_into_the_product() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        const LIB: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
            @prefix ex: <http://example.org/> .\n\
            ex:NameShape a sh:NodeShape ;\n\
              sh:targetClass ex:Person ;\n\
              sh:property [ sh:path ex:name ; sh:minCount 1 ] .\n";
        let product = pack_shapes_product(
            SHAPES_WITH_UNRESOLVED_IMPORT,
            None,
            &[("http://example.org/lib", LIB)],
            &mut control,
        )
        .expect("every import resolves");
        let sarif = validate_with_shapes_product(&product, DATA, &SarifOptions::default())
            .expect("validate with the product");
        assert!(
            sarif.contains("MinCountConstraintComponent"),
            "the imported shape is enforced through the product: {sarif}"
        );
        assert!(
            sarif.contains("DatatypeConstraintComponent"),
            "and so is the importing document's own: {sarif}"
        );
    }

    /// The W3C SHACL 1.2 core vocabulary, vendored beside the shapes engine.
    const SHACL_TTL: &str = include_str!("../../shapes/spec/shacl.ttl");
    /// The W3C SHACL 1.2 node-expression vocabulary; it `owl:imports <sh:>`.
    const SHNEX_TTL: &str = include_str!("../../shapes/spec/shnex.ttl");
    /// The W3C SHACL 1.2 SPARQL node-expression vocabulary; it `owl:imports <shnex:>`.
    const SHNEX_SPARQL_TTL: &str = include_str!("../../shapes/spec/shnex-sparql.ttl");

    /// The three SHACL 1.2 vocabularies merged into one shapes document beside a user shape:
    /// every `owl:imports` names an ontology the same document declares, so the closure is
    /// complete and the text-only entry point packs it — and the product enforces the user
    /// shape, so the pack is observed to be the WHOLE shapes graph and not an empty one.
    #[test]
    fn merged_vocabulary_packs() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let merged = format!("{SHACL_TTL}\n{SHNEX_TTL}\n{SHNEX_SPARQL_TTL}\n{SHAPES}");
        let product = pack_shapes_product(&merged, None, &[], &mut control)
            .expect("a complete in-graph closure packs");
        let sarif = validate_with_shapes_product(&product, DATA, &SarifOptions::default())
            .expect("validate with the product");
        assert!(
            sarif.contains("\"level\": \"error\""),
            "the user shape is enforced through the product: {sarif}"
        );
    }

    /// The neighbour of [`merged_vocabulary_packs`]: the same document WITHOUT `shacl.ttl`.
    /// `shnex.ttl`'s import of `sh:` now names an ontology nothing declares, so the pack is
    /// refused on the same dimension as any unresolved import, naming exactly that IRI —
    /// `shnex:`, still declared in place, is not named.
    #[test]
    fn unresolved_import_refused() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let partial = format!("{SHNEX_TTL}\n{SHNEX_SPARQL_TTL}\n{SHAPES}");
        let refusal = pack_shapes_product(&partial, None, &[], &mut control)
            .expect_err("an import of an absent ontology is refused");
        // Exactly `sh:` is named; `shnex:`, still declared in place, is not.
        assert_eq!(
            refusal.import_error(),
            Some(&ShapesImportError::Unresolved {
                iris: vec!["http://www.w3.org/ns/shacl#".to_owned()]
            })
        );
    }

    /// A shapes document whose ontology header imports the document's OWN IRI packs once the host names that IRI — as the
    /// base it passes, or through the document's own `@base` — and is refused, naming the
    /// IRI, when the host passes no base or a different one.
    #[test]
    fn a_self_import_packs_under_its_own_base() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        const DOC: &str = "http://example.org/shapes/doc";
        let own = format!(
            "<http://example.org/shapes/doc#ontology> \
             <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/2002/07/owl#Ontology> ;\n\
             <http://www.w3.org/2002/07/owl#imports> <{DOC}> .\n{SHAPES}"
        );
        pack_shapes_product(&own, Some(DOC), &[], &mut control)
            .expect("the base names the imported document");
        for base in [None, Some("http://example.org/shapes/other")] {
            let refusal = pack_shapes_product(&own, base, &[], &mut control)
                .expect_err("a different document");
            assert_eq!(
                refusal.import_error(),
                Some(&ShapesImportError::Unresolved {
                    iris: vec![DOC.to_owned()]
                })
            );
        }
        let declared = format!("@base <{DOC}> .\n{own}");
        pack_shapes_product(&declared, None, &[], &mut control)
            .expect("the document's own @base names it");
    }

    /// The neighbouring VALID case: a graph with NO `owl:imports` at all still packs
    /// through the very same function — the refusal above is triggered by an unresolved
    /// import, never by the mere presence of an `owl:Ontology` header or of imports in
    /// general.
    #[test]
    fn accepts_a_graph_with_no_imports_neighbour() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        pack_shapes_product(SHAPES, None, &[], &mut control)
            .expect("a graph with no owl:imports still packs");
    }

    // ── Host-injected implementations ───────────────────────────────────────────

    /// The IRI the fixture host injects a native SPARQL function under.
    const NATIVE_FN: &str = "http://example.org/native";

    /// One build of the fixture host's native implementations. Opaque to PurRDF: a
    /// real host uses whatever already tells its own builds apart.
    const BUILD_A: &[u8] = b"example.org/host@1";

    /// A SECOND build, wiring the identical declaration — same IRI, same arity, same
    /// volatility — to a closure that answers differently. No declaration
    /// fingerprint can separate the two, which is the whole reason the build is part
    /// of the binding.
    const BUILD_B: &[u8] = b"example.org/host@2";

    /// A host registry carrying one native under [`NATIVE_FN`].
    fn native_registry() -> purrdf_shapes::product::UserFunctionRegistry {
        use purrdf_sparql_eval::{Arity, Volatility};

        let mut registry = purrdf_shapes::product::UserFunctionRegistry::default();
        registry.register_native(
            NATIVE_FN,
            Arity::Exact(1),
            Volatility::Stable,
            Arc::new(|args: &[&purrdf_core::TermValue]| {
                Ok(args.first().map(|value| (*value).clone()))
            }),
        );
        registry
    }

    /// The three registries a host wires at restore, declared exactly as the
    /// fixture preparation's are.
    fn host_wiring() -> (
        purrdf_shapes::product::UserFunctionRegistry,
        purrdf_shapes::product::AggregateRegistry,
        purrdf_shapes::product::PropertyFunctionRegistry<'static>,
    ) {
        (
            native_registry(),
            purrdf_shapes::product::AggregateRegistry::default(),
            purrdf_shapes::product::PropertyFunctionRegistry::new(),
        )
    }

    /// The fixture shapes graph, prepared with the host's native wired into it.
    fn prepared_with_native() -> PreparedShapes {
        let dataset = parse_turtle_to_dataset(SHAPES, None).expect("the fixture Turtle parses");
        let mut shapes = purrdf_shapes::shapes::from_dataset_with_base(
            &dataset,
            None,
            &parse_turtle_document(SHAPES, None)
                .expect("fixture parses")
                .prefixes,
            None,
            None,
            &purrdf_shapes::ShapesImports::new(),
        )
        .expect("the fixture shapes parse");
        shapes.functions = Arc::new(native_registry());
        PreparedShapes::new(Arc::new(shapes))
    }

    /// Write the native-injecting preparation out, bound to `build`.
    fn pack_with_native(
        build: &[u8],
        control: &mut purrdf_core::CanonicalizationControl<'_>,
    ) -> Result<Vec<u8>, ShapesProductError> {
        prepared_to_product_with_implementations(&prepared_with_native(), build, control)
    }

    /// A second shapes graph, over different classes, so the two products genuinely
    /// carry two input bindings.
    const OTHER_SHAPES: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
        @prefix ex: <http://example.org/> .\n\
        ex:WidgetShape a sh:NodeShape ;\n\
          sh:targetClass ex:Widget ;\n\
          sh:property [ sh:path ex:maker ; sh:minCount 1 ] .\n";

    /// The `identity-digest` a product renders — the one spelling of the selector,
    /// read here exactly the way a consumer reads it off an artifact.
    fn rendered_selector(product: &[u8]) -> String {
        explain_shapes_product(product)
            .expect("explain")
            .lines()
            .find_map(|line| line.strip_prefix("identity-digest ").map(ToOwned::to_owned))
            .expect("the rendering carries an identity digest")
    }

    /// The whole point: a product that is perfectly valid and is NOT the one the
    /// caller required is refused, on a named dimension, before anything is decoded.
    #[test]
    fn refuses_a_product_that_is_not_the_expected_one() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let held = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        let wanted =
            pack_shapes_product(OTHER_SHAPES, None, &[], &mut control).expect("other shapes pack");
        let selector =
            parse_identity_digest(&rendered_selector(&wanted)).expect("a rendered selector parses");

        let refusal = admit_shapes_product_expecting(&held, &selector)
            .expect_err("the product held is not the product required");
        assert_eq!(refusal.dimension(), ProductDimension::ShapesGraph);

        // The gap this closes: the unbound path admits the very same bytes, because
        // nothing in them states which product was meant.
        admit_shapes_product(&held).expect("an unbound admit cannot ask which product was wanted");
    }

    /// The neighbouring VALID case: a product required to be ITSELF restores, and
    /// validating through the bound path reaches the byte-identical report the unbound
    /// path reaches. An expectation nobody can satisfy would send every consumer back
    /// to the unbound call it exists to replace.
    #[test]
    fn accepts_the_expected_product_neighbour() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let product = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        let selector = parse_identity_digest(&rendered_selector(&product))
            .expect("a rendered selector parses");

        admit_shapes_product_expecting(&product, &selector)
            .expect("a product required to be itself restores");

        let bound = validate_with_shapes_product_expecting(
            &product,
            DATA,
            &selector,
            &SarifOptions::default(),
        )
        .expect("the bound validation runs");
        let unbound = validate_with_shapes_product(&product, DATA, &SarifOptions::default())
            .expect("the unbound validation runs");
        assert_eq!(
            bound, unbound,
            "stating which product you meant must not change the answer, only the door",
        );
    }

    /// The composed rebuild-and-validate call answers the same "is this the
    /// product I asked for?" question as `validate_with_shapes_product_expecting`:
    /// a product that is not the one required is refused before its carried
    /// dataset is ever re-derived.
    #[test]
    fn refuses_a_rebuild_validation_that_is_not_the_expected_one() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let held = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        let wanted =
            pack_shapes_product(OTHER_SHAPES, None, &[], &mut control).expect("other shapes pack");
        let selector =
            parse_identity_digest(&rendered_selector(&wanted)).expect("a rendered selector parses");

        let refusal = validate_with_rebuilt_shapes_product_expecting(
            &held,
            DATA,
            &selector,
            &SarifOptions::default(),
        )
        .expect_err("the product held is not the product required");
        assert_eq!(refusal.dimension(), Some(ProductDimension::ShapesGraph));

        // The gap this closes: the unbound rebuild-and-validate call runs over the
        // very same bytes, because nothing in them states which product was meant.
        validate_with_rebuilt_shapes_product(&held, DATA, &SarifOptions::default())
            .expect("an unbound rebuild-and-validate cannot ask which product was wanted");
    }

    /// The neighbouring VALID case: a product required to be ITSELF still runs the
    /// composed rebuild-and-validate call, and reaches the byte-identical report
    /// the unbound rebuild-and-validate call and the bound admission both reach.
    #[test]
    fn accepts_the_expected_product_neighbour_on_rebuild_validation() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let product = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        let selector = parse_identity_digest(&rendered_selector(&product))
            .expect("a rendered selector parses");

        let bound = validate_with_rebuilt_shapes_product_expecting(
            &product,
            DATA,
            &selector,
            &SarifOptions::default(),
        )
        .expect("a product required to be itself rebuilds and validates");
        let unbound =
            validate_with_rebuilt_shapes_product(&product, DATA, &SarifOptions::default())
                .expect("the unbound rebuild-and-validate call runs");
        assert_eq!(
            bound, unbound,
            "stating which product you meant must not change the answer, only the door",
        );
    }

    /// The selector spelling is a ROUND TRIP, not two conventions that happen to
    /// agree today: what a product renders is what the boundary accepts back.
    #[test]
    fn the_rendered_selector_is_the_accepted_selector() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let product = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        let rendered = rendered_selector(&product);
        assert_eq!(rendered.len(), 64, "the rendering is 64 hexadecimal digits");

        let selector = parse_identity_digest(&rendered).expect("the rendering is accepted back");
        admit_shapes_product_expecting(&product, &selector)
            .expect("a product is required by the selector it renders");

        // Case is not significant on the way in. The renderer emits lowercase, but a
        // selector that travelled through a shell, a manifest or a CI variable may not
        // have stayed that way, and refusing it for a shape the mechanism does not care
        // about would be refusing input that is actually valid.
        let shouted = parse_identity_digest(&rendered.to_uppercase())
            .expect("an upper-case selector names the same product");
        assert_eq!(selector, shouted);
    }

    /// The rebuild path answers the same "is this the product I asked for?"
    /// question `admit_expecting` does: a product whose binding is not the one
    /// required is refused on `shapes-graph` even though its stage id is one this
    /// build knows and `rebuild` would otherwise happily re-derive it.
    #[test]
    fn refuses_a_rebuilt_product_that_is_not_the_expected_one() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let held = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        let wanted =
            pack_shapes_product(OTHER_SHAPES, None, &[], &mut control).expect("other shapes pack");
        let selector =
            parse_identity_digest(&rendered_selector(&wanted)).expect("a rendered selector parses");

        let refusal = rebuild_shapes_product_expecting(&held, &selector)
            .expect_err("the product held is not the product required");
        assert_eq!(refusal.dimension(), ProductDimension::ShapesGraph);

        // The gap this closes: the unbound rebuild restores the very same bytes,
        // because nothing in them states which product was meant.
        rebuild_shapes_product(&held).expect("an unbound rebuild cannot ask which product");
    }

    /// The neighbouring VALID case: a product required to be ITSELF still rebuilds,
    /// and reaches the byte-identical report the unbound rebuild and the bound
    /// `admit_expecting` both reach — stating which product you meant, and choosing
    /// to re-derive rather than restore the memo, must not change the answer.
    #[test]
    fn accepts_the_expected_product_neighbour_on_rebuild() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        use purrdf_shapes::engine;

        let product = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        let selector = parse_identity_digest(&rendered_selector(&product))
            .expect("a rendered selector parses");

        let bound_rebuild = rebuild_shapes_product_expecting(&product, &selector)
            .expect("a product required to be itself rebuilds");
        let bound_admit = admit_shapes_product_expecting(&product, &selector)
            .expect("a product required to be itself admits");

        // The bound rebuild and the bound admit must reach the byte-identical
        // report over the same data: choosing to re-derive rather than restore
        // the memo — and stating which product you meant — must not change the
        // answer, only the door.
        let data = purrdf_shapes::text_ingest::parse_ntriples_to_dataset(DATA)
            .expect("the data graph parses");
        let rebuilt_report =
            engine::validate_dataset_with_shapes_graph(data.as_ref(), bound_rebuild.shapes(), None)
                .expect("validated against the rebuilt shapes");
        let admitted_report =
            engine::validate_dataset_with_shapes_graph(data.as_ref(), bound_admit.shapes(), None)
                .expect("validated against the admitted shapes");
        assert_eq!(
            crate::report_to_sarif_string(&rebuilt_report, &SarifOptions::default()),
            crate::report_to_sarif_string(&admitted_report, &SarifOptions::default()),
        );
    }

    /// The build of a host's native implementations is part of a product's binding,
    /// and a restore that names a DIFFERENT build is refused rather than executed
    /// against semantics the product was never compiled for.
    ///
    /// The two hosts here are indistinguishable by every fact a registry can state
    /// about itself: one IRI, one arity, one volatility, two closures that answer
    /// differently. A binding over declarations alone would admit the second host's
    /// registry for a product prepared against the first's and validate green — the
    /// silent wrong answer the whole codec exists to rule out — so this is the
    /// mismatch the implementation identity closes, executed rather than asserted.
    #[test]
    fn refuses_a_restore_under_another_implementation_build() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let product =
            pack_with_native(BUILD_A, &mut control).expect("a named injected population packs");

        let (functions, aggregates, relations) = host_wiring();
        let refusal = admit_shapes_product_with_implementations(
            &product,
            &functions,
            &aggregates,
            &relations,
            BUILD_B,
        )
        .expect_err("another build of the same declarations is another host");
        assert_eq!(refusal.dimension(), ProductDimension::FunctionRegistry);
        assert!(refusal.message().contains("implementation identity"));

        // The gap this closes: a host that wires nothing at all is refused too, so
        // the binding is not satisfiable by simply declining to name a build.
        assert_eq!(
            admit_shapes_product(&product)
                .expect_err("the injected population is part of the binding")
                .dimension(),
            ProductDimension::FunctionRegistry,
        );
    }

    /// The neighbouring VALID case: the build a product was PREPARED against
    /// restores it, and answers exactly what the unbound common path answers for a
    /// product with nothing injected. A binding nobody can satisfy would send every
    /// host back to the unchecked restore it exists to replace.
    #[test]
    fn accepts_the_same_implementation_build_neighbour() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let product =
            pack_with_native(BUILD_A, &mut control).expect("a named injected population packs");

        let (functions, aggregates, relations) = host_wiring();
        let restored = admit_shapes_product_with_implementations(
            &product,
            &functions,
            &aggregates,
            &relations,
            BUILD_A,
        )
        .expect("the build this product was prepared against restores it");

        // The restored preparation answers the same report a product with no
        // injected population reaches over the same data: naming a build changes
        // which restores are refused, never what a restore answers.
        let data = purrdf_shapes::text_ingest::parse_ntriples_to_dataset(DATA)
            .expect("the data graph parses");
        let with_native = purrdf_shapes::engine::validate_dataset_with_shapes_graph(
            data.as_ref(),
            restored.shapes(),
            None,
        )
        .expect("validated against the restored shapes");
        let plain = admit_shapes_product(
            &pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack"),
        )
        .expect("the common path admits");
        let without_native = purrdf_shapes::engine::validate_dataset_with_shapes_graph(
            data.as_ref(),
            plain.shapes(),
            None,
        )
        .expect("validated against the plain shapes");
        assert_eq!(
            crate::report_to_sarif_string(&with_native, &SarifOptions::default()),
            crate::report_to_sarif_string(&without_native, &SarifOptions::default()),
        );
    }

    /// A preparation that injects native implementations and names no build of them
    /// is refused at WRITE time, because nothing at restore could tell the host it
    /// was prepared against from any other host declaring the same IRIs.
    #[test]
    fn refuses_packing_an_injected_population_with_no_build() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        let prepared = prepared_with_native();
        let refusal = prepared_to_product(&prepared, &mut control)
            .expect_err("an injected population with no build is not writable");
        assert_eq!(refusal.dimension(), ProductDimension::UnsupportedCapability);

        // ...and so is an EMPTY identity, which is the spelling for "this host
        // injects nothing" and therefore identifies nothing.
        assert_eq!(
            prepared_to_product_with_implementations(&prepared, b"", &mut control)
                .expect_err("an empty identity identifies nothing")
                .dimension(),
            ProductDimension::UnsupportedCapability,
        );
    }

    /// The neighbouring VALID cases for the refusal above: the same injected
    /// population WITH a build packs, and a preparation that injects nothing still
    /// packs through the plain entry point every ordinary caller uses.
    #[test]
    fn accepts_packing_a_named_injected_population_neighbour() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        prepared_to_product_with_implementations(&prepared_with_native(), BUILD_A, &mut control)
            .expect("an injected population with a named build is writable");

        let plain = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        admit_shapes_product(&plain).expect("the common path is unchanged");
    }

    /// A selector that is not 64 hexadecimal digits carries NO dimension, because no
    /// product was opened to name a dimension of. The two neighbouring valid spellings
    /// — the rendering itself, and the rendering with surrounding whitespace a shell or
    /// a file read leaves behind — must still parse.
    #[test]
    fn refuses_a_selector_that_is_not_a_digest() {
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);

        for bad in ["", "not-a-digest", "abc", &"f".repeat(63), &"f".repeat(65)] {
            let why = parse_identity_digest(bad).expect_err("a non-digest selector is refused");
            assert!(
                why.contains("64 hexadecimal digits"),
                "the refusal names the accepted spelling, got {why:?}",
            );
        }

        let product = pack_shapes_product(SHAPES, None, &[], &mut control).expect("shapes pack");
        let rendered = rendered_selector(&product);
        let direct = parse_identity_digest(&rendered).expect("the rendering parses");
        let padded =
            parse_identity_digest(&format!("  {rendered}\n")).expect("a padded selector parses");
        assert_eq!(direct, padded);
    }
}
