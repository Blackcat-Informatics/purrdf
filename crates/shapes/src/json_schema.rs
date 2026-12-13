// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SHACL → JSON Schema (draft 2020-12) + OpenAPI 3.1 emitter.
//!
//! Compiles a parsed [`Shapes`] graph into a closed-world JSON Schema describing
//! the JSON-LD projection of PurRDF instance data (see [`crate::instance`]). The
//! emitter and the projector share ONE value-shaping convention, so a projected
//! node validates against the schema this module produces exactly when it
//! conforms to the shapes, but for the recorded losses below.
//!
//! # Conventions (must stay in lock-step with `instance.rs`)
//!
//! * **Keys and `@type`** — [`Namespaces::compact_iri`] maps a declared
//!   namespace prefix to `prefix:LocalName`; otherwise the full IRI is kept
//!   verbatim.
//! * **Node value** — `{"@id": "<full IRI>"}`, or `{"@id": "_:<label>"}` for a
//!   blank node.
//! * **List value** — `{"@list": [<members>]}` for a list JSON-LD 1.1
//!   converts, `rdf:nil` included (`{"@list": []}`); a list kept as linked
//!   `@graph` nodes is a node reference.
//! * **Typed literal value** — `{"@value": "<lexical>", "@type": "<compacted-datatype>"}`,
//!   except a canonical `xsd:integer` (a bare JSON integer) and `xsd:boolean`
//!   `true`/`false` (a bare JSON boolean), which the scalar denotes exactly.
//! * **Language-tagged literal** — `{"@value": "<lexical>", "@language": "<tag>"}`,
//!   with `"@direction"` for an `rdf:dirLangString`.
//! * **Plain string** — a bare JSON string.
//! * **Statement metadata** — an optional `@annotation` key on any property value
//!   object, referencing `#/$defs/Annotation` (RDF-1.2 reifier metadata).
//!
//! # SPARQL losses
//!
//! `sh:sparql` / `sh:SPARQLTarget` constraints have no JSON Schema equivalent.
//! They are never silently skipped: each one is dropped, recorded as a
//! [`::purrdf_rdf::loss::LossEntry`] on the compiled [`CompiledSchema::losses`]
//! ledger, and (for node/property-level constraints) annotated with a
//! `$comment` on the affected schema.
//!
//! # Every constraint is projected or recorded
//!
//! The per-shape and per-property compilers match every [`Constraint`] kind
//! explicitly — no catch-all — so a constraint is either projected or dropped
//! with a loss entry under the SHACL parameter that declares it and a
//! `$comment` on the affected schema. What is projected:
//!
//! * a list value of `sh:class`, `sh:datatype` or `sh:nodeKind` on a property
//!   shape is one disjunction (SHACL 1.2 Core), emitted as `anyOf` over its
//!   members' alternatives;
//! * `sh:singleLine true` on a property shape is exactly the negation of "a
//!   string, or an object whose `@value` is a string, containing a line break";
//!   on a node shape it holds of every node the object schema describes (a
//!   subject is never a literal) and projects nothing;
//! * `sh:someValue` on a node shape is projected as `sh:node` is.
//! * Each value-type constraint (`sh:datatype`, `sh:class`, `sh:nodeKind`,
//!   `sh:languageIn`) is one conjunct: several on a property are `allOf`, never
//!   merged into one choice.
//! * `sh:datatype` admits exactly the forms its literals project as, holding the
//!   lexical form to the datatype's lexical and value space where validation
//!   does: a bare string for `xsd:string`; a bare integer or the typed object
//!   for `xsd:integer`, a bare boolean or the typed object for `xsd:boolean`;
//!   only the typed object for every other numeric datatype (so numeric
//!   datatypes are told apart); the language-tagged object without
//!   `@direction` for `rdf:langString` and with it for `rdf:dirLangString`;
//!   otherwise the typed object whose `@type` is the datatype. `sh:nodeKind`
//!   tells an IRI's `@id` from a blank node's `_:` label (`rdf:nil`, an IRI, and
//!   a non-empty list, whose head is a blank node, among them), and a triple
//!   term projects as the JSON-LD-star embedded node.
//! * `sh:pattern`, `sh:minLength` and `sh:maxLength` judge the lexical form
//!   wherever the projection carries it — a bare string, a literal object's
//!   `@value`, an IRI's `@id` — judge the constant forms (`rdf:nil`, `true`,
//!   `false`) at compile time and a bare integer's numeral length as an
//!   integer range, and reject a blank node, a non-empty list and a triple term,
//!   which have none. Every `sh:flags` letter, `i` included, has an exact
//!   ECMA-262 rewrite ([`purrdf_core::xsd_regex::to_ecma_262`]).
//! * `sh:languageIn` compares tags case-insensitively; `sh:hasValue` is
//!   existential (`const` on a lone value, `contains` on an array).
//! * A numeric range bound compares a bare integer by `minimum`/`maximum`
//!   and a typed literal of an integer-family or decimal datatype by an order
//!   pattern on its lexical form (see `numeric_order`), with SPARQL's numeric
//!   promotion against a double or float bound, and rejects every value that
//!   is not comparable with a number. A temporal bound (`xsd:dateTime`,
//!   `xsd:date`, `xsd:time`) holds a typed literal of its datatype to order and
//!   lexical patterns on the XSD timeline (see `temporal_order`) — a timezone
//!   makes the value an instant, and a zoned value and a local bound (or the
//!   reverse) compare only beyond ±14:00 of each other — and rejects every
//!   other value.
//! * The SHACL 1.2 list components judge a list value's `@list`:
//!   `sh:minListLength`/`sh:maxListLength` as `minItems`/`maxItems`,
//!   `sh:uniqueMembers true` as `uniqueItems` (a member list carries its head
//!   cell's label as `@index`, so the projection is injective on members),
//!   `sh:memberShape` as `items` — the member shape compiled as one value's
//!   schema — and each requires a list (`sh:uniqueMembers false` included). On
//!   a node shape they judge the focus node's `rdf:first` and `rdf:rest`.
//! * A node shape's `sh:nodeKind`, `sh:in`, `sh:hasValue` and lexical-form
//!   constraints judge the focus node's `@id`; its `sh:datatype`,
//!   `sh:languageIn` and range bounds, which only a literal could meet, reject
//!   every node (a focus node is the subject of its `rdf:type` triple).
//!
//! Each constraint's violating forms are carried under one `not`, less the
//! forms no conjunct admits anyway.
//!
//! What is recorded, each with its reason — a statement no JSON Schema keyword
//! makes:
//!
//! * a list the projection keeps as linked `@graph` nodes (a cell with another
//!   property, referenced twice, or an IRI; JSON-LD 1.1 §8.4.2 converts only
//!   well-formed lists): its members hang off other `@graph` nodes, and a JSON
//!   Schema keyword judges only the instance location it applies to and those
//!   beneath it (`$ref` resolves schemas, never instance values);
//! * a node-level `sh:uniqueMembers` comparing the focus node's `rdf:first`
//!   with its `rdf:rest`'s members, two instance locations;
//! * a pattern over a canonical `xsd:integer` (a bare number): `pattern` judges
//!   strings only, and the integers whose numerals a pattern matches (those
//!   starting with `1`: 1, 10–19, 100–199, …) are no finite union of the
//!   intervals and residue classes `minimum`, `maximum` and `multipleOf` state
//!   (unless `sh:in` makes the admissible integers finite);
//! * a range bound against an `xsd:double` or `xsd:float` literal: its lexical
//!   forms on one side of a bound are no regular language (among `0.0…01E<n>`
//!   the value is at least 1 exactly when `n` exceeds the count of zeros), so no
//!   pattern states it (unless `sh:in` makes those values finite);
//! * a node shape's `sh:class`: membership runs through `rdfs:subClassOf*`
//!   triples on other `@graph` nodes.
//!
//! The schema states conformance under the default conformance-disallow set
//! (`sh:Violation`, `sh:Warning`, `sh:Info`): a constraint whose results carry
//! any other severity — `sh:Debug`, `sh:Trace` or a custom one, from its shape or
//! a reifier annotation — is not enforced, and records a `sh:severity` loss.
//! Deactivated shapes are ignored, as validation ignores them.
//!
//! # Value-vocabulary enum projection (opt-in, projection-only)
//!
//! [`compile_with_value_vocab`] optionally projects *value vocabularies* — an
//! `owl:Class` whose members are seeded named individuals, marked by a
//! caller-supplied [`ValueVocab`] — to standalone `{ClassLocal}Enum` `$defs`. Such
//! vocabularies are deliberately OPEN in the live SHACL validator ("anchor, not a
//! fence") and carry no `sh:in`; this derivation surfaces their anchor set as a
//! closed `enum` for codegen / API consumers WITHOUT ever injecting `sh:in` or
//! otherwise mutating the validating shape set. Members are `{"@id": iri}`
//! objects (the projector's encoding, so a projected instance validates); the flat
//! `enum` keyword stays load-bearing in every case, with member symbol names and
//! docs carried on the parallel `x-enum-varnames` / `x-enum-descriptions` arrays.
//! A property whose `sh:class` or ontology `rdfs:range` is such a vocabulary emits
//! a `$ref` to its enum `$def`, cardinality preserved.

use purrdf_hash::Domain;
use purrdf_hash::frame::frame_be_labelled;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;

use crate::json_model::{Map, ToJson, Value, ValueKind, json};
use ::purrdf_rdf::RdfDataset;
use ::purrdf_rdf::RdfTextDirection;
use ::purrdf_rdf::loss::{LossEntry, LossLedger};
use purrdf_core::{LossSite, LossSubject, LossTerm};

use crate::data::{GraphFilter, native_quads};
use crate::model::{rdf, rdfs};
use crate::report::{ConformanceDisallows, Severity};
use crate::schema_surface::{
    CoverageForm, DatatypeScope, DefinedBase, ExpressionTerm, Fragment, OntologyExpression,
    OntologyPropertyKind, Restriction, SchemaSurface, SurfaceClass, SurfaceProperty,
    counts_exactly, expand_defined_base, facet_supported, non_negative_integer,
    xsd_pattern_as_xpath,
};
use crate::shapes::{
    AnnotatedConstraint, ClosedMode, Constraint, ConstraintAnnotation, ModelOwner, NodeKindValue,
    Path, PropertyShape, PropertyView, Shape, Shapes, Target,
};
use crate::term::{NamedNode, Term};

mod shared_fields;
use shared_fields::SharedFields;
mod namespace_error;
pub use namespace_error::{NamespaceContext, NamespaceError};
mod numeric_order;
mod temporal_order;

use numeric_order::{BoundNumber, Decimal, Facet, Threshold, order_pattern};

use purrdf_iri::vocab::owl::NS as OWL_NS;
use purrdf_iri::vocab::rdf::{
    DIR_LANG_STRING as RDF_DIR_LANG_STRING, LANG_STRING as RDF_LANG_STRING, NIL as RDF_NIL,
    NS as RDF_NS, PLAIN_LITERAL as RDF_PLAIN_LITERAL,
};
use purrdf_iri::vocab::rdfs::NS as RDFS_NS;
use purrdf_iri::vocab::sh::NS as SH_NS;
use purrdf_xsd::datatype::{
    OWL_RATIONAL, OWL_REAL, XSD_BOOLEAN, XSD_DECIMAL, XSD_DOUBLE, XSD_FLOAT, XSD_INTEGER,
    XSD_LENGTH, XSD_MAX_EXCLUSIVE, XSD_MAX_INCLUSIVE, XSD_MAX_LENGTH, XSD_MIN_EXCLUSIVE,
    XSD_MIN_INCLUSIVE, XSD_MIN_LENGTH, XSD_NS, XSD_PATTERN, XSD_STRING,
};

/// The `xsd:integer`-derived datatypes (local names) with the bounds of their
/// value spaces, `None` where unbounded (XSD 1.1 Part 2 §3.4).
const INTEGER_DATATYPES: &[(&str, Option<&str>, Option<&str>)] = &[
    ("integer", None, None),
    ("nonPositiveInteger", None, Some("0")),
    ("negativeInteger", None, Some("-1")),
    (
        "long",
        Some("-9223372036854775808"),
        Some("9223372036854775807"),
    ),
    ("int", Some("-2147483648"), Some("2147483647")),
    ("short", Some("-32768"), Some("32767")),
    ("byte", Some("-128"), Some("127")),
    ("nonNegativeInteger", Some("0"), None),
    ("unsignedLong", Some("0"), Some("18446744073709551615")),
    ("unsignedInt", Some("0"), Some("4294967295")),
    ("unsignedShort", Some("0"), Some("65535")),
    ("unsignedByte", Some("0"), Some("255")),
    ("positiveInteger", Some("1"), None),
];

/// The W3C builtin prefixes that are ALWAYS available for compaction, whatever
/// the shapes document declares. A document declaration of the same prefix name
/// wins on conflict.
const BUILTIN_PREFIXES: &[(&str, &str)] = &[
    ("xsd", XSD_NS),
    ("rdf", RDF_NS),
    ("rdfs", RDFS_NS),
    ("owl", OWL_NS),
    ("sh", SH_NS),
];

/// The caller-supplied namespace table driving ALL IRI compaction, `$defs`
/// keying, and `@type` discrimination — for BOTH the schema emitter
/// ([`compile`]) and the instance projector ([`crate::instance`]).
///
/// Nothing is hardcoded in the library: the *primary* namespace (whose classes
/// key their `$defs` by bare local name and discriminate `@type` as
/// `primary_prefix:LocalName`) and every other compactable namespace come from
/// the caller, typically the shapes document's own `@prefix` declarations
/// (see [`crate::shapes::from_dataset_with_prefixes`]).
///
/// # Example (downstream call pattern)
///
/// ```
/// use purrdf_shapes::json_schema::{compile, Namespaces};
///
/// // The shapes document's @prefix declarations (prefix → namespace).
/// let doc_prefixes = vec![(
///     "gmeow".to_owned(),
///     "https://blackcatinformatics.ca/gmeow/".to_owned(),
/// )];
/// let ns = Namespaces::new("gmeow", &doc_prefixes)?;
///
/// # let ttl = r"
/// #     @prefix sh:    <http://www.w3.org/ns/shacl#> .
/// #     @prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
/// #     @prefix gmeow: <https://blackcatinformatics.ca/gmeow/> .
/// #     gmeow:CatShape a sh:NodeShape ;
/// #         sh:targetClass gmeow:Cat ;
/// #         sh:property [ sh:path gmeow:name ; sh:minCount 1 ; sh:datatype xsd:string ] .
/// # ";
/// # let dataset = purrdf_shapes::text_ingest::parse_turtle_to_dataset(ttl, None).unwrap();
/// # let shapes = purrdf_shapes::shapes::from_dataset(&dataset).unwrap();
/// let out = compile(&shapes, &ns)?;
/// # assert!(out.schema_json.contains("gmeow:Cat"));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone)]
pub struct Namespaces {
    /// Every `(prefix, namespace)` pair, builtins merged, in prefix order.
    prefixes: Vec<(String, String)>,
    /// `prefixes` as the compaction table of [`purrdf_iri::contract`]: the
    /// longest matching namespace wins, the prefix name breaking ties.
    curies: purrdf_iri::PrefixMap,
    /// The prefix whose classes key `$defs` by bare local name.
    primary_prefix: String,
    /// The namespace `primary_prefix` resolves to.
    primary_ns: String,
    /// Caller-declared `(prefix, namespace)` pairs in lexical prefix order.
    /// Builtins appear here only when the caller explicitly declared or
    /// rebound them. Ontology-complete schema projection uses this set as its
    /// vocabulary boundary; merely knowing a W3C builtin for compaction must
    /// never make that vocabulary caller-owned.
    declared_prefixes: Vec<(String, String)>,
}

impl Namespaces {
    /// Build a namespace table from the primary prefix and the shapes
    /// document's `(prefix, namespace)` declarations.
    ///
    /// The W3C builtins (`xsd`, `rdf`, `rdfs`, `owl`, `sh`) are always merged
    /// in; a document declaration of the same prefix name wins on conflict.
    ///
    /// # Errors
    ///
    /// Returns `Err` when `primary_prefix` resolves in neither `doc_prefixes`
    /// nor the builtins.
    pub fn new(
        primary_prefix: &str,
        doc_prefixes: &[(String, String)],
    ) -> Result<Self, NamespaceError> {
        let declared: BTreeMap<String, String> = doc_prefixes.iter().cloned().collect();
        let mut merged: BTreeMap<String, String> = BUILTIN_PREFIXES
            .iter()
            .map(|(p, n)| ((*p).to_owned(), (*n).to_owned()))
            .collect();
        for (prefix, ns) in doc_prefixes {
            merged.insert(prefix.clone(), ns.clone());
        }
        let Some(primary_ns) = merged.get(primary_prefix).cloned() else {
            return Err(NamespaceError::UndeclaredPrimary {
                prefix: primary_prefix.to_owned(),
            });
        };
        let curies = merged.iter().collect();
        Ok(Self {
            prefixes: merged.into_iter().collect(),
            curies,
            primary_prefix: primary_prefix.to_owned(),
            primary_ns,
            declared_prefixes: declared.into_iter().collect(),
        })
    }

    /// Compact an IRI to `prefix:LocalName` when it begins with a declared
    /// namespace; otherwise return the full IRI unchanged.
    ///
    /// This is the single shared compaction helper used by BOTH the schema
    /// emitter and the instance projector ([`crate::instance`]).
    #[must_use]
    pub fn compact_iri(&self, iri: &str) -> String {
        purrdf_iri::contract(iri, &self.curies).unwrap_or_else(|| iri.to_owned())
    }

    /// Whether an IRI is in the primary namespace (object refs to primary
    /// classes get a `$ref`; external classes get a permissive node-ref /
    /// string).
    #[must_use]
    pub fn is_primary(&self, iri: &str) -> bool {
        iri.starts_with(self.primary_ns.as_str())
    }

    /// The `$defs`/discriminator key for a target class. A primary-namespace
    /// class keeps its bare local name (a valid OpenAPI `components/schemas`
    /// key); any other declared-namespace class is keyed by its full CURIE
    /// (`logic:FormalizationCandidate`), so cross-namespace local-name twins
    /// never collide; an undeclared-namespace IRI is returned verbatim (and
    /// rejected by [`compile`]'s keying guard). A primary local name never
    /// contains a `:`, while a CURIE always does — the discriminator
    /// (`node_def`) relies on that to rebuild each `@type` const.
    #[must_use]
    pub fn def_key(&self, iri: &str) -> String {
        if self.is_primary(iri) {
            let local = local_name(iri);
            // A primary class whose bare local name collides with a purrdf-RESERVED
            // JSON-Schema `$def` key (see `RESERVED_DEF_KEYS`) is disambiguated to its
            // CURIE form (`gmeow:Annotation`) so it never clobbers the reserved
            // definition — the same colon-bearing keying the cross-namespace twins
            // already use. The CURIE is a valid `$defs` key and JSON-pointer segment,
            // and `class_iri_for_def_key` reverses it via `expand_iri`. Falls back to
            // the bare local name if the primary namespace has no declared prefix to
            // compact with (then the reserved-key guard in `compile` still fires).
            if RESERVED_DEF_KEYS.contains(&local) {
                let curie = self.compact_iri(iri);
                if curie.contains(':') {
                    return curie;
                }
            }
            local.to_owned()
        } else {
            self.compact_iri(iri)
        }
    }

    /// The JSON-LD `@context` prefix-map object (every declared prefix plus
    /// the merged builtins), for the instance projector's `@context`.
    #[must_use]
    pub fn context_object(&self) -> Map<String, Value> {
        let mut ctx = Map::new();
        for (prefix, ns) in &self.prefixes {
            ctx.insert(prefix.clone(), Value::String(ns.clone()));
        }
        ctx
    }

    /// The primary namespace IRI (drives the schema `$id`).
    #[must_use]
    pub fn primary_ns(&self) -> &str {
        &self.primary_ns
    }

    /// Expand one caller-declared CURIE, or validate and retain an absolute
    /// IRI. A caller-declared prefix wins over the RFC scheme interpretation,
    /// so `ex:Term` expands through `ex` while an undeclared `urn:...` remains
    /// an absolute IRI.
    ///
    /// # Errors
    ///
    /// Returns an error when the value is neither an absolute IRI nor a valid
    /// CURIE using the caller's prefix table.
    pub fn expand_iri(&self, value: &str) -> Result<String, NamespaceError> {
        if let Some((prefix, local)) = value.split_once(':')
            && let Some(namespace) = self
                .prefixes
                .iter()
                .find_map(|(candidate, namespace)| (candidate == prefix).then_some(namespace))
        {
            if local.is_empty() {
                return Err(NamespaceError::EmptyLocal {
                    input: value.to_owned(),
                });
            }
            return namespace_error::absolute(
                value,
                format!("{namespace}{local}"),
                NamespaceContext::Curie,
            );
        }
        namespace_error::absolute(value, value.to_owned(), NamespaceContext::IriValue)
    }

    /// Recover the caller-owned class IRI represented by one compiled `$defs`
    /// key: colon-free keys belong to the primary namespace, while CURIE or
    /// absolute-IRI keys use [`Self::expand_iri`].
    ///
    /// # Errors
    ///
    /// Returns an error for an empty key or an invalid/unknown qualified key.
    pub fn class_iri_for_def_key(&self, key: &str) -> Result<String, NamespaceError> {
        if key.is_empty() {
            return Err(NamespaceError::EmptyClassKey);
        }
        if key.contains(':') {
            self.expand_iri(key)
        } else {
            namespace_error::absolute(
                key,
                format!("{}{key}", self.primary_ns),
                NamespaceContext::ClassKey,
            )
        }
    }

    /// Whether an IRI is in a declared namespace (i.e. [`Self::compact_iri`]
    /// would compact it to a `prefix:Local` CURIE rather than returning it
    /// verbatim).
    fn is_known(&self, iri: &str) -> bool {
        self.compact_iri(iri) != iri
    }

    /// Whether `iri` belongs to a namespace explicitly declared by the caller.
    ///
    /// This deliberately differs from the internal compaction test: W3C builtins are
    /// always known for compaction, but are not caller-owned ontology surface
    /// unless the caller explicitly supplied their prefix declaration.
    #[must_use]
    pub fn is_caller_owned(&self, iri: &str) -> bool {
        self.declared_prefixes
            .iter()
            .any(|(_, namespace)| iri.starts_with(namespace))
    }
}

/// The bare local name of an IRI: the text after its last `#`, `/` or `:`.
pub use purrdf_iri::local_name;

/// Build a runtime SHACL→JSON-Schema [`LossEntry`]: `from` is `"shacl"`, `to`
/// is `"json-schema"`, and `subject` is the shape or class term the loss concerns. Every `code` passed here MUST be one
/// enumerated in `SHACL_JSON_SCHEMA_PROFILE` (`crates/rdf-core/src/loss.rs`)
/// — a documented, accepted drop, never a bug — since a ledger's `intentional`
/// JSON field is derived (not stored) as membership in that profile.
fn loss_entry(code: &'static str, subject: LossTerm, note: &'static str) -> LossEntry {
    LossEntry {
        code: code.into(),
        from: "shacl".into(),
        to: "json-schema".into(),
        note: note.into(),
        site: LossSite::Unspecified,
        subject: LossSubject::Term(subject),
        detail: Vec::new(),
    }
}

/// A shape as the compiler threads it: the term a recorded loss names, and the
/// display text that bindings, diagnostics and comments key on.
#[derive(Clone, Copy)]
struct ShapeName<'a> {
    term: &'a Term,
    text: &'a str,
}

/// The compiled artifacts: a JSON Schema document, an OpenAPI document, and the
/// ledger of constructs that could not be expressed.
#[derive(Debug, Clone)]
pub struct CompiledSchema {
    /// The JSON Schema (draft 2020-12), pretty-printed with a trailing newline.
    pub schema_json: String,
    /// The OpenAPI 3.1 document embedding the same `$defs`, same convention.
    pub openapi_json: String,
    /// Every dropped, un-mappable construct (never silently skipped) — a
    /// runtime [`LossLedger`] built via [`LossLedger::record`], one entry per
    /// occurrence (codes from `SHACL_JSON_SCHEMA_PROFILE`).
    pub losses: LossLedger,
}

// ── Ontology-complete schema compilation contract ──────────────────────────

/// Selects the property/class surface projected into developer schemas.
///
/// The legacy [`compile`] and [`compile_with_value_vocab`] entry points always
/// use [`Self::ShapedOnly`]. Ontology-aware callers must choose explicitly;
/// there is intentionally no `Default` implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SchemaSurfaceMode {
    /// Emit exactly the active SHACL target-class union.
    ShapedOnly,
    /// Also project caller-vocabulary OWL/RDFS properties and open carrier
    /// classes according to the bounded theory documented by this module.
    /// Repeated optional property schemas can use a shared local reference.
    /// These definitions are outside the `Node` class discriminator.
    OntologyComplete,
}

impl SchemaSurfaceMode {
    const fn key_byte(self) -> u8 {
        match self {
            Self::ShapedOnly => 0,
            Self::OntologyComplete => 1,
        }
    }
}

/// Stable reason attached to one property/class coverage decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SchemaCoverageStatus {
    /// A direct SHACL predicate shape supplies the emitted property.
    HasShape,
    /// An ontology-declared property was emitted without a direct SHACL shape.
    IncludedUnshaped,
    /// The property is catalogued but shaped-only mode does not admit it.
    ExcludedShapedOnly,
    /// The property is outside the caller-declared vocabulary boundary.
    ExcludedNamespace,
    /// The class does not satisfy every effective `rdfs:domain` expression.
    ExcludedDomain,
    /// An authoritative `sh:closed` shape excludes the ontology-only property.
    ExcludedClosedShape,
}

/// Precision of a schema-surface decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SchemaCoveragePrecision {
    /// The emitted structure follows a direct SHACL or exact RDF/RDFS rule.
    Exact,
    /// The representation is deliberately useful but weaker than the source
    /// semantics, such as projecting forward functionality as a scalar field.
    RepresentationApproximation,
}

/// One source axiom supporting a schema-surface decision.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SchemaCoverageProvenance {
    /// Subject IRI in the source axiom, or the canonical rendering of an
    /// anonymous subject expression.
    pub subject: String,
    /// Predicate IRI in the source axiom.
    pub predicate: String,
    /// Canonical source-object rendering.
    pub object: String,
}

/// One catalogued property's decision for one eligible class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaClassPropertyCoverage {
    /// Existing caller-owned class IRI.
    pub class_iri: String,
    /// Whether ontology-complete compilation created an open carrier `$def`
    /// because no active SHACL target shape existed for this class.
    pub synthesized_open_class: bool,
    /// Inclusion or exclusion reason.
    pub status: SchemaCoverageStatus,
    /// Semantic precision of the emitted representation or exclusion proof.
    pub precision: SchemaCoveragePrecision,
    /// Canonically sorted source axioms supporting this decision.
    pub provenance: Vec<SchemaCoverageProvenance>,
}

/// Aggregate coverage for one ontology-declared property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaPropertyCoverage {
    /// Full property IRI.
    pub property_iri: String,
    /// Canonically sorted RDF/OWL declaration or relationship kinds that made
    /// the property a catalog entry.
    pub declarations: Vec<String>,
    /// Distinct inclusion/exclusion outcomes represented by the class rows.
    /// A property with no eligible class still carries one aggregate exclusion
    /// outcome, so its absence is always explained.
    pub outcomes: Vec<SchemaCoverageStatus>,
    /// Canonically sorted per-class decisions. The aggregate property appears
    /// exactly once in a report even when this vector is empty.
    pub classes: Vec<SchemaClassPropertyCoverage>,
}

/// Deterministic audit manifest for ontology property coverage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaCoverageReport {
    /// Surface mode used by the compilation.
    pub mode: SchemaSurfaceMode,
    /// Every catalogued property exactly once, sorted by full IRI.
    pub properties: Vec<SchemaPropertyCoverage>,
}

impl SchemaCoverageReport {
    /// Render canonical, pretty JSON with one trailing newline.
    ///
    /// Struct field order is fixed and every collection is sorted before the
    /// report is constructed, so repeated rendering is byte-identical.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut canonical = self.clone();
        canonical
            .properties
            .sort_by(|left, right| left.property_iri.cmp(&right.property_iri));
        for property in &mut canonical.properties {
            property.declarations.sort();
            property.declarations.dedup();
            property.outcomes.sort();
            property.outcomes.dedup();
            property.classes.sort_by(|left, right| {
                left.class_iri
                    .cmp(&right.class_iri)
                    .then_with(|| left.status.cmp(&right.status))
                    .then_with(|| left.precision.cmp(&right.precision))
            });
            for class in &mut property.classes {
                class.provenance.sort();
                class.provenance.dedup();
            }
        }
        let mut value = json!({ "mode": canonical.mode, "properties": canonical.properties });
        value.sort_keys();
        to_pretty(&value)
    }
}

/// The index of one distinct provenance record in a
/// [`SchemaSparseCoverageReport`].
///
/// An id is only valid in the report that issued it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SchemaProvenanceId(u32);

impl SchemaProvenanceId {
    pub(crate) fn new(index: usize) -> Option<Self> {
        u32::try_from(index).ok().map(Self)
    }

    /// The position of the record in
    /// [`SchemaSparseCoverageReport::provenance_records`].
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// One coverage decision with its provenance by reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SchemaCoverageDecision {
    /// Inclusion or exclusion reason.
    pub status: SchemaCoverageStatus,
    /// Semantic precision of the emitted representation or exclusion proof.
    pub precision: SchemaCoveragePrecision,
    /// The canonically sorted source axioms supporting the decision.
    pub provenance: SchemaProvenanceId,
}

/// One eligible class of a sparse coverage report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaCoverageClass {
    /// Existing caller-owned class IRI.
    pub class_iri: String,
    /// Whether ontology-complete compilation created an open carrier `$def`
    /// because no active SHACL target shape existed for this class.
    pub synthesized_open_class: bool,
}

/// A class whose decision for a property is stated explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaSparseClassCoverage {
    /// Class IRI.
    pub class_iri: String,
    /// Whether the class is an open carrier `$def` synthesized by
    /// ontology-complete compilation.
    pub synthesized_open_class: bool,
    /// The decision for this class.
    pub decision: SchemaCoverageDecision,
}

/// Aggregate sparse coverage for one ontology-declared property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaSparsePropertyCoverage {
    /// Full property IRI.
    pub property_iri: String,
    /// Canonically sorted RDF/OWL declaration or relationship kinds that made
    /// the property a catalog entry.
    pub declarations: Vec<String>,
    /// Distinct inclusion/exclusion outcomes represented by the class rows.
    pub outcomes: Vec<SchemaCoverageStatus>,
    /// The decision shared by most of the report's eligible classes, which
    /// covers every eligible class that has no row in `classes`. `None` only
    /// where the report has no eligible class.
    pub default: Option<SchemaCoverageDecision>,
    /// Sorted rows for the classes that differ from `default`, and for every
    /// class outside the eligible set that a direct shape covers.
    pub classes: Vec<SchemaSparseClassCoverage>,
}

/// The coverage manifest in sparse form: one default decision per property and
/// a row only where a class differs from it, with each distinct provenance
/// record stored once.
///
/// [`Self::expand`] yields exactly the [`SchemaCoverageReport`] the dense
/// derivation produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaSparseCoverageReport {
    mode: SchemaSurfaceMode,
    provenance: Vec<Vec<SchemaCoverageProvenance>>,
    classes: Vec<SchemaCoverageClass>,
    properties: Vec<SchemaSparsePropertyCoverage>,
}

impl SchemaSparseCoverageReport {
    pub(crate) const fn new(
        mode: SchemaSurfaceMode,
        provenance: Vec<Vec<SchemaCoverageProvenance>>,
        classes: Vec<SchemaCoverageClass>,
        properties: Vec<SchemaSparsePropertyCoverage>,
    ) -> Self {
        Self {
            mode,
            provenance,
            classes,
            properties,
        }
    }

    /// Surface mode used by the compilation.
    #[must_use]
    pub const fn mode(&self) -> SchemaSurfaceMode {
        self.mode
    }

    /// Every distinct provenance record, in first-use order.
    #[must_use]
    pub fn provenance_records(&self) -> &[Vec<SchemaCoverageProvenance>] {
        &self.provenance
    }

    /// The axioms of one record.
    ///
    /// # Panics
    ///
    /// Panics when `id` was issued by a different report. An id taken from this
    /// report's decisions is always valid; use
    /// [`Self::provenance_records`] with [`SchemaProvenanceId::index`] and
    /// `get` to probe an id of unknown origin.
    #[must_use]
    pub fn provenance(&self, id: SchemaProvenanceId) -> &[SchemaCoverageProvenance] {
        // INVARIANT: an id is only issued by the build that filled this
        // report's records, and the records are never removed.
        &self.provenance[id.index()]
    }

    /// The eligible classes every default decision covers, sorted by IRI.
    #[must_use]
    pub fn classes(&self) -> &[SchemaCoverageClass] {
        &self.classes
    }

    /// Every catalogued property exactly once, sorted by full IRI.
    #[must_use]
    pub fn properties(&self) -> &[SchemaSparsePropertyCoverage] {
        &self.properties
    }

    /// The dense report this sparse form stands for: one row per eligible
    /// class and per direct-shape class for every property, each with its own
    /// copy of its provenance, in the dense report's order.
    #[must_use]
    pub fn expand(&self) -> SchemaCoverageReport {
        let row = |class_iri: &str, open: bool, decision: SchemaCoverageDecision| {
            SchemaClassPropertyCoverage {
                class_iri: class_iri.to_owned(),
                synthesized_open_class: open,
                status: decision.status,
                precision: decision.precision,
                provenance: self.provenance(decision.provenance).to_vec(),
            }
        };
        let properties = self
            .properties
            .iter()
            .map(|property| {
                let mut classes = Vec::new();
                if let Some(default) = property.default {
                    for class in &self.classes {
                        let stated = property
                            .classes
                            .binary_search_by(|row| row.class_iri.as_str().cmp(&class.class_iri))
                            .is_ok();
                        if !stated {
                            classes.push(row(
                                &class.class_iri,
                                class.synthesized_open_class,
                                default,
                            ));
                        }
                    }
                }
                classes.extend(property.classes.iter().map(|stated| {
                    row(
                        &stated.class_iri,
                        stated.synthesized_open_class,
                        stated.decision,
                    )
                }));
                classes.sort_by(|left, right| left.class_iri.cmp(&right.class_iri));
                SchemaPropertyCoverage {
                    property_iri: property.property_iri.clone(),
                    declarations: property.declarations.clone(),
                    outcomes: property.outcomes.clone(),
                    classes,
                }
            })
            .collect();
        SchemaCoverageReport {
            mode: self.mode,
            properties,
        }
    }
}

impl ToJson for SchemaSurfaceMode {
    fn to_json(&self) -> Value {
        Value::from(match self {
            Self::ShapedOnly => "shaped_only",
            Self::OntologyComplete => "ontology_complete",
        })
    }
}

impl ToJson for SchemaCoverageStatus {
    fn to_json(&self) -> Value {
        Value::from(match self {
            Self::HasShape => "has_shape",
            Self::IncludedUnshaped => "included_unshaped",
            Self::ExcludedShapedOnly => "excluded_shaped_only",
            Self::ExcludedNamespace => "excluded_namespace",
            Self::ExcludedDomain => "excluded_domain",
            Self::ExcludedClosedShape => "excluded_closed_shape",
        })
    }
}

impl ToJson for SchemaCoveragePrecision {
    fn to_json(&self) -> Value {
        Value::from(match self {
            Self::Exact => "exact",
            Self::RepresentationApproximation => "representation_approximation",
        })
    }
}

impl ToJson for SchemaCoverageProvenance {
    fn to_json(&self) -> Value {
        json!({ "subject": self.subject, "predicate": self.predicate, "object": self.object })
    }
}

impl ToJson for SchemaClassPropertyCoverage {
    fn to_json(&self) -> Value {
        json!({
            "class_iri": self.class_iri,
            "synthesized_open_class": self.synthesized_open_class,
            "status": self.status,
            "precision": self.precision,
            "provenance": self.provenance,
        })
    }
}

impl ToJson for SchemaPropertyCoverage {
    fn to_json(&self) -> Value {
        json!({
            "property_iri": self.property_iri,
            "declarations": self.declarations,
            "outcomes": self.outcomes,
            "classes": self.classes,
        })
    }
}

/// How the developer schemas carry one component of an anonymous OWL class
/// expression asserted of a class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum SchemaExpressionOutcome {
    /// Projected with the meaning the bounded schema theory gives the
    /// equivalent RDF/RDFS statement: a named superclass joins the hierarchy,
    /// and an `owl:allValuesFrom` filler holds every value as an `rdfs:range`
    /// does.
    Projected,
    /// Projected, but weaker or stronger than the OWL semantics: an
    /// existential or a minimum becomes a required property (a closed-world
    /// reading of an open-world axiom), a maximum counts distinct terms (a
    /// unique-name reading), and a filler whose value schema admits more than
    /// the filler is checked only that far.
    Approximated,
    /// No developer-schema keyword states the component, so nothing is
    /// projected for it; the reason says why.
    Unrepresented,
    /// The emitters could state the component, but surface policy does not
    /// project it here: shaped-only mode, a property outside the caller
    /// vocabulary or the class's domain, an authoritative SHACL shape, or a
    /// closed shape.
    Excluded,
}

/// One component of an anonymous class expression and how a class's
/// developer schema carries it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub struct SchemaExpressionComponent {
    /// Canonical rendering of the component: a named class `<iri>`, or a
    /// functional form such as `some(<p>,<C>)`, `max(2,<p>,<C>)`,
    /// `union(...)`, `complement(...)` or `one_of(...)`.
    pub expression: String,
    /// The named property a restriction component constrains, if any.
    pub property_iri: Option<String>,
    /// How the component is carried.
    pub outcome: SchemaExpressionOutcome,
    /// Stable explanation of the outcome.
    pub reason: String,
}

/// The components one anonymous class axiom contributes to one class, the
/// class itself or a subclass that inherits the axiom.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchemaClassExpressionCoverage {
    /// Caller-owned class IRI.
    pub class_iri: String,
    /// Canonically sorted components.
    pub components: Vec<SchemaExpressionComponent>,
}

/// One `rdfs:subClassOf` or `owl:equivalentClass` axiom with an anonymous
/// class expression on either side.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchemaClassExpressionAxiom {
    /// The source axiom: subject IRI (or canonical rendering of an anonymous
    /// subject), predicate IRI, and canonical rendering of the object.
    pub provenance: SchemaCoverageProvenance,
    /// Components no named class carries — the sufficient-condition direction
    /// of an equivalence, a general class inclusion with an anonymous subclass,
    /// or an axiom no caller-owned class carries — sorted.
    pub components: Vec<SchemaExpressionComponent>,
    /// Per-class components, sorted by class IRI: every caller-owned class that
    /// owns the axiom (carries it, or inherits it with no caller-owned
    /// superclass that also does), and every class below an owner whose
    /// outcome differs from the owner's. A class below an owner with no row
    /// of its own has the owner's outcome, reached through the class
    /// hierarchy, so the manifest grows with the axioms rather than with the
    /// hierarchy's depth.
    pub classes: Vec<SchemaClassExpressionCoverage>,
}

/// Deterministic audit manifest for anonymous OWL class expressions.
///
/// Every `rdfs:subClassOf` or `owl:equivalentClass` axiom with an anonymous
/// side appears once, and every component of it appears with an outcome on
/// at least one class or on the axiom itself: none is dropped silently.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchemaClassExpressionReport {
    /// Surface mode used by the compilation.
    pub mode: SchemaSurfaceMode,
    /// Every anonymous class axiom exactly once, sorted by provenance.
    pub axioms: Vec<SchemaClassExpressionAxiom>,
}

impl SchemaClassExpressionReport {
    /// Render canonical, pretty JSON with one trailing newline.
    ///
    /// Every collection is sorted when the report is built, so repeated
    /// rendering is byte-identical.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut value = json!({ "mode": self.mode, "axioms": self.axioms });
        value.sort_keys();
        to_pretty(&value)
    }
}

impl ToJson for SchemaExpressionOutcome {
    fn to_json(&self) -> Value {
        Value::from(match self {
            Self::Projected => "projected",
            Self::Approximated => "approximated",
            Self::Unrepresented => "unrepresented",
            Self::Excluded => "excluded",
        })
    }
}

impl ToJson for SchemaExpressionComponent {
    fn to_json(&self) -> Value {
        json!({
            "expression": self.expression,
            "property_iri": self.property_iri,
            "outcome": self.outcome,
            "reason": self.reason,
        })
    }
}

impl ToJson for SchemaClassExpressionCoverage {
    fn to_json(&self) -> Value {
        json!({ "class_iri": self.class_iri, "components": self.components })
    }
}

impl ToJson for SchemaClassExpressionAxiom {
    fn to_json(&self) -> Value {
        json!({
            "subject": self.provenance.subject,
            "predicate": self.provenance.predicate,
            "object": self.provenance.object,
            "components": self.components,
            "classes": self.classes,
        })
    }
}

/// Compiler-owned cache identity for one complete schema request.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SchemaCompilationKey(String);

impl SchemaCompilationKey {
    /// Lowercase SHA-256 cache-key text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SchemaCompilationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Which graph failed canonicalization while deriving a schema cache key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaCompilationInput {
    /// Parsed SHACL shapes graph retained by [`Shapes`].
    Shapes,
    /// Caller-supplied ontology graph.
    Ontology,
}

/// Typed failures from ontology-aware schema compilation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SchemaCompileError {
    /// Input graph materialization refused before schema compilation.
    Materialization(crate::error::ShapesError),
    /// A SHACL pattern cannot be emitted with its accepted language intact.
    Pattern {
        /// Shape carrying the constraint.
        shape: String,
        /// Projected property key.
        property: String,
        /// Precise source or translation failure.
        reason: String,
    },
    /// Original native failure while canonicalizing a compilation input.
    Canonicalization {
        /// Graph that could not be canonicalized.
        input: SchemaCompilationInput,
        /// Original typed canonicalizer failure.
        cause: purrdf_core::CanonError,
    },
    /// A shared depth guard or input-derived schema-surface bound was exceeded.
    LimitExceeded {
        /// Resource whose ceiling was exceeded.
        resource: &'static str,
        /// Shared depth ceiling or bound derived from the current input.
        limit: usize,
        /// Observed input size.
        observed: usize,
    },
    /// The coverage relation, and the schema emitted from it where the entry
    /// point emits one, need more memory than the caller allowed.
    ///
    /// The relation is counted from the facts alone, and a relation over the
    /// limit is refused before any cell or report row is allocated. When the
    /// relation fits, an entry point that emits a schema builds the relation
    /// and then estimates the emitted schema from one sampled cell of each
    /// distinct kind, and refuses before anything is emitted. `emission_bytes`
    /// is that estimate, not a guarantee: it counts the catalog definitions
    /// the scratch catalog holds after the sampled cells are emitted, shared
    /// field definitions included, and omits the class bodies derived from
    /// shapes, the value-vocabulary enumerations and the catalog definitions
    /// only production emission generates. The measured margin over the real
    /// peak is reported with the compile-path numbers of the crate's
    /// optimization guide.
    CoverageMemoryLimit {
        /// The memory limit the request stated, in bytes.
        limit: usize,
        /// The bytes the coverage relation and the emitted schema need in the
        /// requested form.
        required: usize,
        /// The class/property cells the relation holds.
        cells: usize,
        /// The part of `required` that is provenance.
        provenance_bytes: usize,
        /// The part of `required` that is the emitted schema: zero for an
        /// entry point that emits none.
        emission_bytes: usize,
    },
    /// An input-derived output or storage dimension is not representable on this target.
    SizeOverflow {
        /// Resource whose exact input-derived count overflowed.
        resource: &'static str,
    },
    /// An OWL/RDFS axiom is structurally invalid for the supported expression
    /// fragment.
    InvalidOntology {
        /// Canonical subject rendering or IRI.
        subject: String,
        /// Explanation of the structural violation.
        reason: String,
    },
    /// An eligible class/property cannot be represented under caller namespace
    /// and `$defs` keying rules.
    Namespace {
        /// Offending IRI.
        iri: String,
        /// Explanation of the keying/admission violation.
        reason: String,
    },
    /// Two distinct ontology resources map to the same emitted key.
    DefinitionCollision {
        /// Colliding `$defs` key.
        key: String,
        /// First resource IRI.
        first: String,
        /// Second resource IRI.
        second: String,
    },
}

impl purrdf_hash::error::StructuredError for SchemaCompileError {
    purrdf_hash::error_visit! {
        Materialization(cause) => "schema-compile-materialization" { "cause" => Cause(cause) },
        Pattern { shape, property, reason } => "schema-compile-pattern" {
            "shape" => Text(shape), "property" => Text(property), "reason" => Text(reason)
        },
        Canonicalization { input, cause } => "schema-compile-canonicalization" {
            "input" => Code(match input {
                SchemaCompilationInput::Shapes => "shapes",
                SchemaCompilationInput::Ontology => "ontology",
            }),
            "cause" => Cause(cause)
        },
        LimitExceeded { resource, limit, observed } => "schema-compile-limit" {
            "resource" => Code(resource), "limit" => Unsigned(*limit as u128), "observed" => Unsigned(*observed as u128)
        },
        CoverageMemoryLimit { limit, required, cells, provenance_bytes, emission_bytes } => "schema-compile-coverage-memory" {
            "limit" => Unsigned(*limit as u128),
            "required" => Unsigned(*required as u128),
            "cells" => Unsigned(*cells as u128),
            "provenance_bytes" => Unsigned(*provenance_bytes as u128),
            "emission_bytes" => Unsigned(*emission_bytes as u128)
        },
        SizeOverflow { resource } => "schema-compile-size-overflow" { "resource" => Code(resource) },
        InvalidOntology { subject, reason } => "schema-compile-ontology" {
            "subject" => Text(subject), "reason" => Text(reason)
        },
        Namespace { iri, reason } => "schema-compile-namespace" { "iri" => Iri(iri), "reason" => Text(reason) },
        DefinitionCollision { key, first, second } => "schema-compile-definition-collision" {
            "key" => Text(key), "first" => Text(first), "second" => Text(second)
        },
    }
}

impl std::fmt::Display for SchemaCompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Materialization(error) => error.fmt(f),
            Self::Pattern {
                shape,
                property,
                reason,
            } => {
                write!(
                    f,
                    "cannot emit sh:pattern at {shape} property {property}: {reason}"
                )
            }
            Self::Canonicalization { input, cause } => {
                write!(f, "failed to canonicalize {input:?} graph: {cause}")
            }
            Self::LimitExceeded {
                resource,
                limit,
                observed,
            } => write!(
                f,
                "schema surface {resource} limit exceeded: observed {observed}, limit {limit}"
            ),
            Self::CoverageMemoryLimit {
                limit,
                required,
                cells,
                provenance_bytes,
                emission_bytes,
            } => write!(
                f,
                "schema coverage relation needs {required} bytes ({cells} cells, \
                 {provenance_bytes} bytes of provenance, {emission_bytes} bytes of \
                 emitted schema) but the memory limit is {limit}"
            ),
            Self::SizeOverflow { resource } => write!(
                f,
                "schema surface {resource} count exceeds the target address space"
            ),
            Self::InvalidOntology { subject, reason } => {
                write!(f, "invalid ontology expression at {subject}: {reason}")
            }
            Self::Namespace { iri, reason } => {
                write!(f, "cannot project ontology resource {iri}: {reason}")
            }
            Self::DefinitionCollision { key, first, second } => write!(
                f,
                "distinct ontology resources {first} and {second} share schema definition key {key:?}"
            ),
        }
    }
}

impl std::error::Error for SchemaCompileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Materialization(error) => Some(error),
            Self::Canonicalization { cause, .. } => Some(cause),
            _ => None,
        }
    }
}

impl From<purrdf_core::RdfDiagnostic> for SchemaCompileError {
    fn from(error: purrdf_core::RdfDiagnostic) -> Self {
        Self::Materialization(error.into())
    }
}

/// Complete input contract for ontology-aware schema compilation.
///
/// Every request owns one ontology graph and one explicit mode. Value-vocabulary
/// projection can only be enabled through [`Self::from_value_vocab_projection`],
/// which reuses that projection's ontology and makes a mismatched pair
/// unrepresentable.
#[derive(Debug, Clone, Copy)]
pub struct SchemaCompileRequest<'a> {
    shapes: &'a Shapes,
    namespaces: &'a Namespaces,
    ontology: &'a RdfDataset,
    mode: SchemaSurfaceMode,
    value_vocab: Option<&'a ValueVocab>,
    coverage_memory_limit: Option<usize>,
}

impl<'a> SchemaCompileRequest<'a> {
    /// Construct a request without value-vocabulary enum projection.
    #[must_use]
    pub fn new(
        shapes: &'a Shapes,
        namespaces: &'a Namespaces,
        ontology: &'a RdfDataset,
        mode: SchemaSurfaceMode,
    ) -> Self {
        Self {
            shapes,
            namespaces,
            ontology,
            mode,
            value_vocab: None,
            coverage_memory_limit: None,
        }
    }

    /// Construct a request using an existing co-bound value-vocabulary marker
    /// and ontology graph.
    #[must_use]
    pub fn from_value_vocab_projection(
        shapes: &'a Shapes,
        namespaces: &'a Namespaces,
        projection: &'a ValueVocabProjection<'a>,
        mode: SchemaSurfaceMode,
    ) -> Self {
        Self {
            shapes,
            namespaces,
            ontology: projection.ontology,
            mode,
            value_vocab: Some(projection.vocab),
            coverage_memory_limit: None,
        }
    }

    /// Bound the memory of the coverage relation to `bytes`.
    ///
    /// Before any cell or row is allocated, the builder computes the number of
    /// class/property cells and the provenance they hold, and refuses with
    /// [`SchemaCompileError::CoverageMemoryLimit`], naming this limit and the
    /// bytes needed, when the relation in the form the entry point produces
    /// would exceed it. The bytes counted are the cell rows and their
    /// provenance (a dense report row holds its class IRI and its own copy of
    /// its provenance, and a sparse or relation-only cell holds one
    /// [`SchemaCoverageDecision`] beside the distinct provenance records
    /// stored once), a conservative count of each cell's property definition
    /// (its names, ranges, datatype set, owners and restrictions, in the node
    /// capacity of the maps that hold them), the status map, and in the sparse
    /// form its exception rows and second provenance table. The count does
    /// not cover the class bodies, restriction fragments and facts the build
    /// derives beside the cells.
    /// [`compile_schema`] and [`compile_schema_relation`] add an estimate of
    /// the schema they emit, taken after the relation is built; see
    /// [`SchemaCompileError::CoverageMemoryLimit`]. A request without a limit
    /// is never refused for size.
    #[must_use]
    pub const fn with_coverage_memory_limit(mut self, bytes: usize) -> Self {
        self.coverage_memory_limit = Some(bytes);
        self
    }

    /// The coverage memory limit in bytes, when the request states one.
    #[must_use]
    pub const fn coverage_memory_limit(&self) -> Option<usize> {
        self.coverage_memory_limit
    }

    /// Parsed SHACL shapes.
    #[must_use]
    pub fn shapes(&self) -> &Shapes {
        self.shapes
    }

    /// Caller namespace configuration.
    #[must_use]
    pub fn namespaces(&self) -> &Namespaces {
        self.namespaces
    }

    /// Exact ontology graph used for surface derivation.
    #[must_use]
    pub fn ontology(&self) -> &RdfDataset {
        self.ontology
    }

    /// Explicit surface mode.
    #[must_use]
    pub const fn mode(&self) -> SchemaSurfaceMode {
        self.mode
    }

    /// Caller marker used for value-vocabulary projection, when active.
    #[must_use]
    pub fn value_vocab(&self) -> Option<&ValueVocab> {
        self.value_vocab
    }

    /// Derive the exact pre-compilation cache key for this request.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaCompileError::Canonicalization`] if either graph exceeds
    /// the canonicalizer's fixed safety budget.
    pub fn compilation_key(
        &self,
        control: &mut purrdf_core::CanonicalizationControl<'_>,
    ) -> Result<SchemaCompilationKey, SchemaCompileError> {
        schema_compilation_key(self, control)
    }

    /// Derive the deterministic ontology property coverage manifest without
    /// serializing any developer-schema artifact.
    ///
    /// This uses the same internal relation consumed by full compilation, so a
    /// cache planner can inspect both the key and coverage before emission.
    ///
    /// # Errors
    ///
    /// Returns a typed error for malformed OWL/RDFS expressions, contradictory
    /// property kinds/ranges, or a fixed resource ceiling breach, and
    /// [`SchemaCompileError::CoverageMemoryLimit`] when the request states a
    /// memory limit the relation exceeds.
    pub fn coverage_report(&self) -> Result<SchemaCoverageReport, SchemaCompileError> {
        Ok(crate::schema_surface::build(self)?.report)
    }

    /// Derive the coverage manifest in sparse form: a default decision per
    /// property and a row only where a class differs from it, with each
    /// distinct provenance record stored once.
    ///
    /// [`SchemaSparseCoverageReport::expand`] yields exactly
    /// [`Self::coverage_report`]'s report. The relation is counted against the
    /// request's [`Self::coverage_memory_limit`] before any cell or report row
    /// is allocated. The count reads the property facts, the provenance
    /// table, the per-property plans and the class facts, which are allocated
    /// before it and which the limit does not bound.
    ///
    /// # Errors
    ///
    /// As [`Self::coverage_report`], and
    /// [`SchemaCompileError::CoverageMemoryLimit`] when the relation exceeds
    /// the stated memory limit.
    pub fn sparse_coverage_report(&self) -> Result<SchemaSparseCoverageReport, SchemaCompileError> {
        let surface = crate::schema_surface::build_form(self, CoverageForm::Sparse)?;
        // INVARIANT: a build in the sparse form always fills the sparse report.
        Ok(surface
            .sparse
            .expect("a sparse build carries its sparse report"))
    }

    /// Derive the deterministic anonymous class-expression manifest without
    /// serializing any developer-schema artifact.
    ///
    /// It reports, for every `rdfs:subClassOf` or `owl:equivalentClass` axiom
    /// with an anonymous side, how each component is carried on each class:
    /// projected, approximated, unrepresented or excluded, with the reason.
    ///
    /// # Errors
    ///
    /// Returns a typed error for malformed OWL/RDFS expressions, contradictory
    /// property kinds/ranges, or a fixed resource ceiling breach, and
    /// [`SchemaCompileError::CoverageMemoryLimit`] when the request states a
    /// memory limit the relation exceeds.
    pub fn class_expression_report(
        &self,
    ) -> Result<SchemaClassExpressionReport, SchemaCompileError> {
        Ok(crate::schema_surface::build_form(self, CoverageForm::Relation)?.class_expressions)
    }
}

/// Ontology-aware compilation output.
#[derive(Debug, Clone)]
pub struct SchemaCompilation {
    /// Existing schema/OpenAPI/loss artifacts.
    pub compiled: CompiledSchema,
    /// Complete deterministic property coverage manifest.
    pub coverage: SchemaCoverageReport,
    /// Exact identity of every compilation input and policy constant.
    pub key: SchemaCompilationKey,
}

const SCHEMA_KEY_SALT: Domain = Domain::new(b"purrdf-shapes/schema-compilation-key/v1");
const SCHEMA_POLICY_SALT: &str = "rdf12;json-schema-2020-12;openapi-3.1-local-refs-v1;input-derived-surface-v2;owl-rdfs-fragment-v3;shared-ontology-fields-v1";
pub(crate) const MAX_OWL_EXPRESSION_DEPTH: usize = 64;
/// Existing guard for exponential anonymous-expression expansion, independent
/// of the input-derived class, property-coverage and emitter width bounds.
pub(crate) const MAX_OWL_EXPRESSION_NODES: usize = 1_048_576;

fn schema_compilation_key(
    request: &SchemaCompileRequest<'_>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<SchemaCompilationKey, SchemaCompileError> {
    let shapes = ::purrdf_rdf::try_canonicalize(request.shapes.shapes_dataset.as_ref(), control)
        .map_err(|error| SchemaCompileError::Canonicalization {
            input: SchemaCompilationInput::Shapes,
            cause: error,
        })?;
    let ontology = ::purrdf_rdf::try_canonicalize(request.ontology, control).map_err(|error| {
        SchemaCompileError::Canonicalization {
            input: SchemaCompilationInput::Ontology,
            cause: error,
        }
    })?;

    let mut bytes = Vec::with_capacity(
        shapes.nquads().len()
            + ontology.nquads().len()
            + request.namespaces.prefixes.len() * 64
            + 256,
    );
    frame_be_labelled(&mut bytes, "key-salt", SCHEMA_KEY_SALT.as_bytes());
    frame_be_labelled(&mut bytes, "policy", SCHEMA_POLICY_SALT.as_bytes());
    frame_be_labelled(&mut bytes, "crate-version", crate::VERSION.as_bytes());
    frame_be_labelled(&mut bytes, "shapes-rdfc", shapes.nquads().as_bytes());
    frame_be_labelled(&mut bytes, "ontology-rdfc", ontology.nquads().as_bytes());
    frame_be_labelled(
        &mut bytes,
        "primary-prefix",
        request.namespaces.primary_prefix.as_bytes(),
    );
    for (prefix, namespace) in &request.namespaces.declared_prefixes {
        frame_be_labelled(&mut bytes, "namespace-prefix", prefix.as_bytes());
        frame_be_labelled(&mut bytes, "namespace-iri", namespace.as_bytes());
    }
    frame_be_labelled(&mut bytes, "surface-mode", &[request.mode.key_byte()]);
    frame_be_labelled(
        &mut bytes,
        "value-vocab-marker",
        request
            .value_vocab
            .map_or(&[][..], |vocab| vocab.abstract_individual_type().as_bytes()),
    );
    frame_be_labelled(
        &mut bytes,
        "expression-depth",
        &MAX_OWL_EXPRESSION_DEPTH.to_be_bytes(),
    );
    frame_be_labelled(
        &mut bytes,
        "expression-expansion",
        &MAX_OWL_EXPRESSION_NODES.to_be_bytes(),
    );
    Ok(SchemaCompilationKey(
        ::purrdf_rdf::ContentDigest::of(&bytes).to_hex(),
    ))
}

// ── Value-vocabulary projection config ───────────────────────────────────────

/// A caller-supplied marker identifying *value-vocabulary* classes.
///
/// A value vocabulary is an `owl:Class` whose members are seeded named
/// individuals (e.g. `TermStability` = `stable` / `experimental` / `deprecated`).
/// These classes are deliberately OPEN in the live SHACL validator ("anchor, not
/// a fence") and so carry no `sh:in`; [`compile_with_value_vocab`] nonetheless
/// projects each one to a standalone `{ClassLocal}Enum` `$def` for JSON-Schema /
/// OpenAPI consumers, WITHOUT ever mutating the validating shape set.
///
/// `abstract_individual_type` is the IRI of the marker class: a class `V` is a
/// value vocabulary iff `V rdf:type <abstract_individual_type>`. PurRDF mints no
/// vocabulary IRIs, so this is caller configuration with NO `Default` — mirroring
/// [`crate::model::BoxRoleVocab`] and `SliceVocab`. A `None` projection (see
/// [`compile_with_value_vocab`]) means the feature is INACTIVE, not that a
/// required dependency is missing; compilation then matches [`compile`] exactly.
#[derive(Debug, Clone)]
pub struct ValueVocab {
    abstract_individual_type: String,
}

impl ValueVocab {
    /// Construct a value-vocabulary marker from the marker class IRI.
    #[must_use]
    pub fn new(abstract_individual_type: &str) -> Self {
        Self {
            abstract_individual_type: abstract_individual_type.to_owned(),
        }
    }

    /// The marker class IRI whose instances are value-vocabulary classes.
    #[must_use]
    pub fn abstract_individual_type(&self) -> &str {
        &self.abstract_individual_type
    }
}

/// The co-required inputs enabling the value-vocabulary enum projection: the
/// caller's [`ValueVocab`] marker AND the ontology/data graph holding the
/// individuals to enumerate.
///
/// Bundling the two makes "a marker with no ontology to enumerate" unrepresentable
/// (fail-closed by type). Enumeration additionally scans the shapes graph, so
/// range/label axioms declared shapes-side are honored (see
/// [`compile_with_value_vocab`]).
#[derive(Debug, Clone, Copy)]
pub struct ValueVocabProjection<'a> {
    /// The caller-supplied value-vocabulary marker.
    pub vocab: &'a ValueVocab,
    /// The ontology / data graph holding the value-vocabulary individuals.
    pub ontology: &'a RdfDataset,
}

mod tool_arguments;
pub use tool_arguments::{
    ToolArgumentProfile, ToolFieldBinding, ToolRepresentationError, ToolSchemaError,
    ToolSchemaLimits, compile_tool_arguments,
};

// ── Compilation context ──────────────────────────────────────────────────────

/// Accumulates losses while compiling so every emitter helper can record one,
/// and carries the caller-supplied [`Namespaces`] every helper compacts with.
struct Ctx<'ns> {
    model: Option<Arc<ModelOwner>>,
    tool: Option<tool_arguments::ToolPolicy>,
    catalog_keys: ::purrdf_rdf::FastMap<(usize, usize, bool, u8), String>,
    catalog_defs: Map<String, (Value, String)>,
    catalog_ordinal: usize,
    fields: SharedFields,
    reserved_defs: BTreeSet<String>,
    pattern_error: Option<SchemaCompileError>,
    /// The runtime loss ledger this compilation accumulates into (surfaced as
    /// [`CompiledSchema::losses`]).
    ledger: LossLedger,
    /// The set of `Namespaces::def_key` keys that WILL receive a `$def` — i.e.
    /// every `def_key(target_class)` over all non-deactivated
    /// `Target::Class(..)` shapes. This MUST use the same key function as the
    /// `$defs` map built in [`compile`] (`ns.def_key`, not a bare local name):
    /// a primary-namespace class and a non-primary class sharing a local name
    /// (e.g. `gmeow:Distribution` vs `math:Distribution`) are DISTINCT
    /// `def_key`s but would collapse to the same bare local name, which would
    /// make one twin's absence from `$defs` invisible to this set. An object
    /// property's `sh:class C` may only emit a `#/$defs/<def_key(C)>` ref when
    /// `def_key(C)` is in this set; otherwise the ref would dangle (no shape ⇒
    /// no `$def`).
    emitted_defs: BTreeSet<String>,
    /// Value-vocabulary classes → their `{Local}Enum` `$def` key. A `sh:class`
    /// pointing at one of these resolves to the enum `$ref` (projection-only)
    /// rather than the permissive node-ref. Empty unless a value-vocabulary
    /// projection is active.
    value_vocab_enums: BTreeMap<String, String>,
    /// Predicate IRIs whose `rdfs:range` is a value-vocabulary class → that
    /// class's `{Local}Enum` `$def` key. Drives the enum `$ref` for OPEN
    /// vocabularies that carry no `sh:class`. Empty unless a projection is active.
    predicate_ranges: BTreeMap<String, Vec<String>>,
    /// The namespace table driving ALL compaction / keying decisions.
    ns: &'ns Namespaces,
    /// The shapes whose value schema [`compile_member_schema`] is compiling, innermost
    /// last: a shape reached again through its own value-position constraints is not
    /// inlined a second time.
    member_stack: Vec<(usize, usize)>,
    /// The ontology's declared datatypes (`rdfs:Datatype`, `owl:DataRange`),
    /// which decide whether a named OWL filler projects as a literal or as a
    /// node. Empty outside ontology-complete compilation.
    surface_datatypes: BTreeSet<String>,
    /// The named classes no literal is in (declared disjoint with
    /// `rdfs:Literal`, or below such a class). Empty outside
    /// ontology-complete compilation.
    literal_disjoint: BTreeSet<String>,
    /// Whether a value schema references the reserved `Literal` definition.
    literal_def_used: bool,
    /// Each datatype the ontology defines by an equivalence, with its
    /// defining data range. Empty outside ontology-complete compilation.
    datatype_definitions: BTreeMap<String, OntologyExpression>,
    /// The defined datatypes whose definitions are being expanded, innermost
    /// last: a definition reached again through itself is not expanded again.
    defining: Vec<String>,
    /// Whether value schemas leave out the `owl:rational` literals they would
    /// admit unjudged, for a count that must not exceed the true one.
    judged_only: bool,
}

impl<'ns> Ctx<'ns> {
    fn new(
        emitted_defs: BTreeSet<String>,
        value_vocab_enums: BTreeMap<String, String>,
        predicate_ranges: BTreeMap<String, Vec<String>>,
        ns: &'ns Namespaces,
    ) -> Self {
        Self {
            model: None,
            tool: None,
            catalog_keys: ::purrdf_rdf::FastMap::default(),
            catalog_defs: Map::new(),
            catalog_ordinal: 0,
            fields: SharedFields::default(),
            reserved_defs: BTreeSet::new(),
            pattern_error: None,
            ledger: LossLedger::new(),
            emitted_defs,
            value_vocab_enums,
            predicate_ranges,
            ns,
            member_stack: Vec::new(),
            surface_datatypes: BTreeSet::new(),
            literal_disjoint: BTreeSet::new(),
            literal_def_used: false,
            datatype_definitions: BTreeMap::new(),
            defining: Vec::new(),
            judged_only: false,
        }
    }

    /// The ontology's datatypes and definitions, as the surface judges them.
    fn catalog_ref(&mut self, target: &Term, member: Option<(ShapeName<'_>, &str)>) -> Value {
        if !tool_arguments::step(self) {
            return json!({});
        }
        let Some(model) = self.model.clone() else {
            self.pattern_error.get_or_insert_with(|| {
                SchemaCompileError::Materialization(
                    crate::PreparationRefusal::UnboundReference.into(),
                )
            });
            return json!({});
        };
        let Some(definition) = model.definition(target) else {
            self.pattern_error.get_or_insert_with(|| {
                SchemaCompileError::Materialization(
                    crate::PreparationRefusal::UnknownReference(Arc::new(target.clone())).into(),
                )
            });
            return json!({});
        };
        // Runtime identities never enter the artifact. A cache hit borrows the
        // original body without allocating another owned RDF term key.
        let identity = (
            Arc::as_ptr(&model).addr(),
            std::ptr::from_ref(definition).addr(),
            member.is_some(),
            tool_arguments::numeric::cache_key(self, definition),
        );
        if let Some(key) = self.catalog_keys.get(&identity) {
            let reference =
                tool_arguments::format_policy(&mut self.tool, format_args!("#/$defs/{key}"));
            return tool_arguments::emitted_json!(self; { "$ref": reference });
        }
        let key = loop {
            let key = tool_arguments::format_policy(
                &mut self.tool,
                format_args!("ShapeRef{}", self.catalog_ordinal),
            );
            let Some(next) = self.catalog_ordinal.checked_add(1) else {
                self.pattern_error
                    .get_or_insert(SchemaCompileError::SizeOverflow {
                        resource: "catalog definition keys",
                    });
                return json!({});
            };
            self.catalog_ordinal = next;
            if key != "Annotation"
                && key != "Node"
                && key != LITERAL_DEF_KEY
                && !self.emitted_defs.contains(&key)
                && !self.reserved_defs.contains(&key)
            {
                break key;
            }
        };
        if !tool_arguments::resident(self, 0, 1) {
            return Value::Null;
        }
        let catalog_key = tool_arguments::copy_text(self, &key);
        self.catalog_keys.insert(identity, catalog_key);
        let body = match member {
            Some((shape, property)) => compile_member_schema(definition, shape, property, self),
            None => compile_object_schema(definition, self),
        };
        if !tool_arguments::resident(self, 0, 1) {
            return Value::Null;
        }
        let definition_key = tool_arguments::copy_text(self, &key);
        let target = tool_arguments::format_text(self, format_args!("{target}"));
        self.catalog_defs.insert(definition_key, (body, target));
        let reference = tool_arguments::format_text(self, format_args!("#/$defs/{key}"));
        tool_arguments::emitted_json!(self; { "$ref": reference })
    }

    fn append_catalog_defs(
        &mut self,
        defs: &mut Map<String, Value>,
    ) -> Result<(), SchemaCompileError> {
        if let Some(error) = self.pattern_error.take() {
            return Err(error);
        }
        for (key, (body, target)) in std::mem::take(&mut self.catalog_defs) {
            if defs.contains_key(&key) {
                return Err(SchemaCompileError::DefinitionCollision {
                    key,
                    first: "existing schema definition".to_owned(),
                    second: target,
                });
            }
            if tool_arguments::resident(self, 0, 1) {
                defs.insert(key, body);
            }
        }
        Ok(())
    }

    const fn datatype_scope(&self) -> DatatypeScope<'_> {
        DatatypeScope {
            names: &self.surface_datatypes,
            definitions: &self.datatype_definitions,
        }
    }

    /// The number of losses recorded so far: a compilation that records none between
    /// two readings projected everything it read.
    fn loss_count(&self) -> usize {
        self.ledger.entries().len()
    }

    /// Record one runtime loss; see [`tool_arguments::record_loss`].
    fn record(
        &mut self,
        code: &'static str,
        subject: &Term,
        note: &'static str,
        facts: &[tool_arguments::Fact<'_>],
    ) {
        tool_arguments::record_loss(self, code, subject, note, facts);
    }

    /// Absorb a batch of already-built [`LossEntry`] values (e.g. the
    /// value-vocabulary enumeration losses computed ahead of [`Ctx`]
    /// construction) into this compilation's ledger.
    fn record_entries(&mut self, entries: Vec<LossEntry>) {
        for entry in entries {
            self.ledger.record(entry);
        }
    }
}

// ── Public entry points ──────────────────────────────────────────────────────

/// Compile a parsed [`Shapes`] graph into a closed-world JSON Schema + OpenAPI.
///
/// Every compaction / keying decision — CURIE compaction, `$defs` keys, the
/// `@type` discriminator, the schema `$id` — flows through the caller-supplied
/// [`Namespaces`], so downstream shape corpora in any namespace compile without
/// touching this crate:
///
/// ```text
/// let ns = Namespaces::new("gmeow", &doc_prefixes)?;
/// let out = compile(&shapes, &ns).map_err(|error| error.to_string())?;
/// ```
///
/// # Errors
/// Returns [`SchemaCompileError`] for unsafe namespace keying or a pattern
/// which cannot be emitted with its accepted language intact.
pub fn compile(shapes: &Shapes, ns: &Namespaces) -> Result<CompiledSchema, SchemaCompileError> {
    compile_with_value_vocab(shapes, ns, None)
}

/// Compile an explicit ontology-aware schema request.
///
/// [`SchemaSurfaceMode::ShapedOnly`] delegates to the legacy emitter and is
/// byte-identical for the same shapes/value-vocabulary inputs. The
/// ontology-complete mode injects optional OWL/RDFS properties and synthesized
/// open carrier classes from the same relation returned in
/// [`SchemaCompilation::coverage`].
///
/// # Errors
///
/// Returns a typed error for unsafe canonicalization, malformed/contradictory
/// ontology axioms, fixed resource ceiling breaches, schema key collisions, or
/// a pattern that cannot be emitted faithfully, and
/// [`SchemaCompileError::CoverageMemoryLimit`] when the request states a memory
/// limit that the relation, or the estimate of the schema emitted from it,
/// exceeds.
pub fn compile_schema(
    request: &SchemaCompileRequest<'_>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<SchemaCompilation, SchemaCompileError> {
    compile_schema_with_class_expressions(request, control).map(|(compilation, _)| compilation)
}

/// Compile an explicit ontology-aware schema request and return the anonymous
/// class-expression manifest beside it, from the one relation both derive.
///
/// The compilation is exactly [`compile_schema`]'s; the manifest is exactly
/// [`SchemaCompileRequest::class_expression_report`]'s.
///
/// # Errors
///
/// As [`compile_schema`], including
/// [`SchemaCompileError::CoverageMemoryLimit`] when the request states a
/// memory limit that the relation, or the estimate of the schema emitted from
/// it, exceeds.
pub fn compile_schema_with_class_expressions(
    request: &SchemaCompileRequest<'_>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<(SchemaCompilation, SchemaClassExpressionReport), SchemaCompileError> {
    let key = request.compilation_key(control)?;
    let surface = crate::schema_surface::build_form(request, CoverageForm::Dense)?;
    let compiled = compile_from_surface(request, &surface)?;
    Ok((
        SchemaCompilation {
            compiled,
            coverage: surface.report,
            key,
        },
        surface.class_expressions,
    ))
}

/// The output of [`compile_schema_relation`]: the compiled schemas and the
/// exact identity of their inputs, without a coverage manifest.
#[derive(Debug, Clone)]
pub struct SchemaRelationCompilation {
    /// Existing schema/OpenAPI/loss artifacts.
    pub compiled: CompiledSchema,
    /// Exact identity of every compilation input and policy constant.
    pub key: SchemaCompilationKey,
}

/// Compile an explicit ontology-aware schema request from the surface
/// relation alone, building no per-cell coverage rows.
///
/// The compiled artifacts are exactly [`compile_schema`]'s. The coverage
/// manifest is not built, so the memory of a request is the relation and its
/// shared provenance records, which the request's
/// [`SchemaCompileRequest::coverage_memory_limit`] bounds before any cell is
/// allocated, and the schema emitted from it, which the limit bounds by an
/// estimate before anything is emitted. A consumer that needs the manifest
/// derives it with
/// [`SchemaCompileRequest::coverage_report`] or
/// [`SchemaCompileRequest::sparse_coverage_report`].
///
/// # Errors
///
/// As [`compile_schema`], and [`SchemaCompileError::CoverageMemoryLimit`] when
/// the relation, or the estimate of the schema emitted from it, exceeds the
/// stated memory limit.
pub fn compile_schema_relation(
    request: &SchemaCompileRequest<'_>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<SchemaRelationCompilation, SchemaCompileError> {
    let key = request.compilation_key(control)?;
    let surface = crate::schema_surface::build_form(request, CoverageForm::Relation)?;
    let compiled = compile_from_surface(request, &surface)?;
    Ok(SchemaRelationCompilation { compiled, key })
}

/// The bytes of a JSON value held as a tree: one [`Value`] per node, each key
/// and each string.
fn value_tree_bytes(value: &Value) -> usize {
    let mut total = 0_usize;
    let mut pending = vec![value];
    while let Some(node) = pending.pop() {
        total = total.saturating_add(size_of::<Value>());
        match node {
            Value::String(text) => total = total.saturating_add(text.len()),
            Value::Array(items) => pending.extend(items),
            Value::Object(object) => {
                for (name, member) in object.iter() {
                    total = total
                        .saturating_add(size_of::<String>())
                        .saturating_add(name.len());
                    pending.push(member);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
    total
}

/// A definition contributes one tree, pretty text to both documents,
/// and any losses recorded during projection.
#[derive(Debug, Clone, Copy, Default)]
struct EmittedBytes {
    tree: usize,
    text: usize,
    ledger: usize,
}

impl EmittedBytes {
    /// `value` placed `depths` levels deep in each of two pretty documents.
    fn of(value: &Value, depths: [usize; 2]) -> Self {
        let text = crate::json_model::write_pretty(value);
        let lines = text.bytes().filter(|byte| *byte == b'\n').count();
        let shifted = depths.iter().fold(0_usize, |sum, depth| {
            sum.saturating_add(text.len())
                .saturating_add(lines.saturating_mul(2 * depth))
        });
        Self {
            tree: value_tree_bytes(value),
            text: shifted,
            ledger: 0,
        }
    }

    fn add(&mut self, other: Self, times: usize) {
        self.tree = self.tree.saturating_add(other.tree.saturating_mul(times));
        self.text = self.text.saturating_add(other.text.saturating_mul(times));
        self.ledger = self
            .ledger
            .saturating_add(other.ledger.saturating_mul(times));
    }

    /// Reserve twice the tree payload for container capacity and both
    /// documents' growing strings at up to twice their length, plus the ledger.
    fn required(self) -> usize {
        self.tree
            .saturating_add(self.text)
            .saturating_mul(2)
            .saturating_add(self.ledger)
    }
}

/// The loss entries of a ledger, as the bytes of their rendering.
fn ledger_bytes(ledger: &LossLedger) -> usize {
    ledger
        .entries()
        .iter()
        .map(|entry| size_of::<LossEntry>() + format!("{entry:?}").len())
        .sum()
}

/// The bytes the schema emitted from `surface` holds, counted before any of it
/// is emitted into the output.
///
/// Every included class/property cell emits a schema that depends only on its
/// property and the owners of its restrictions, so one cell of each distinct
/// kind is emitted into a scratch context and measured, and each cell is
/// charged the measure of its kind: the work and memory of this count grow with
/// the distinct kinds, not with the cells. Each class's own body, the node
/// discriminator and every restriction fragment are measured the same way.
fn surface_emission_bytes(
    shapes: &Shapes,
    ns: &Namespaces,
    surface: &SchemaSurface,
) -> Result<usize, SchemaCompileError> {
    // A cell's schema sits in `$defs.Class.properties.key` of the root
    // document and in `components.schemas.Class.properties.key` of the other.
    const CELL_DEPTHS: [usize; 2] = [4, 5];
    const DEFINITION_DEPTHS: [usize; 2] = [2, 3];
    let emitted_defs: BTreeSet<String> = surface
        .classes
        .keys()
        .map(|class_iri| ns.def_key(class_iri))
        .collect();
    let mut ctx = Ctx::new(emitted_defs, BTreeMap::new(), BTreeMap::new(), ns);
    ctx.model = Some(Arc::clone(&shapes.owner));
    ctx.reserved_defs.extend(
        surface
            .fragments
            .keys()
            .map(|(owner, property)| fragment_key(ns, owner, property.as_deref())),
    );
    SharedFields::plan(surface, &mut ctx);
    ctx.surface_datatypes.clone_from(&surface.datatypes);
    ctx.literal_disjoint.clone_from(&surface.literal_disjoint);
    ctx.datatype_definitions
        .clone_from(&surface.datatype_definitions);

    let mut total = EmittedBytes::default();
    let mut kinds: BTreeMap<(&str, &[String]), EmittedBytes> = BTreeMap::new();
    let mut class_names: Vec<String> = Vec::with_capacity(surface.classes.len());
    for (class_iri, class) in &surface.classes {
        class_names.push(ns.def_key(class_iri));
        let stripped = SurfaceClass {
            synthesized_open: class.synthesized_open,
            unsatisfiable: class.unsatisfiable,
            properties: BTreeMap::new(),
            focus: class.focus.clone(),
            unrepresented: class.unrepresented.clone(),
            disjunction_owners: class.disjunction_owners.clone(),
        };
        let body = open_surface_class_schema(&stripped, class_iri, &mut ctx);
        total.add(EmittedBytes::of(&body, DEFINITION_DEPTHS), 1);
        for property in class.properties.values() {
            let kind = (
                property.iri.as_str(),
                property.restriction_owners.as_slice(),
            );
            let measured = if let Some(measured) = kinds.get(&kind) {
                *measured
            } else {
                let ledger_before = ledger_bytes(&ctx.ledger);
                let (schema, required) = ontology_property_schema(property, class_iri, &mut ctx);
                let mut measured = EmittedBytes::of(&schema, CELL_DEPTHS);
                let key = ctx.ns.compact_iri(&property.iri);
                // The member's name, and its entry in `required`.
                let name = key.len() + size_of::<String>();
                measured.tree = measured.tree.saturating_add(name);
                measured.text = measured.text.saturating_add(2 * (key.len() + 12));
                if required {
                    measured.text = measured.text.saturating_add(2 * (key.len() + 8));
                }
                measured.ledger = ledger_bytes(&ctx.ledger).saturating_sub(ledger_before);
                kinds.insert(kind, measured);
                measured
            };
            total.add(measured, 1);
        }
    }
    total.add(
        EmittedBytes::of(&node_def(&class_names, ns), DEFINITION_DEPTHS),
        1,
    );
    for ((owner, property), fragment) in &surface.fragments {
        if !surface.classes.contains_key(owner) {
            continue;
        }
        if let Some(schema) = fragment_schema(
            owner,
            property.as_deref(),
            fragment,
            &surface.property_templates,
            &mut ctx,
        ) {
            total.add(EmittedBytes::of(&schema, DEFINITION_DEPTHS), 1);
        }
    }
    for (definition, _) in ctx.catalog_defs.values() {
        total.add(EmittedBytes::of(definition, DEFINITION_DEPTHS), 1);
    }
    Ok(total.required())
}

fn compile_from_surface(
    request: &SchemaCompileRequest<'_>,
    surface: &SchemaSurface,
) -> Result<CompiledSchema, SchemaCompileError> {
    let projection = request.value_vocab().map(|vocab| ValueVocabProjection {
        vocab,
        ontology: request.ontology(),
    });
    if let Some(limit) = request.coverage_memory_limit() {
        // The relation fit the limit before it was built; its bytes and, for
        // an ontology-complete compilation, an estimate of the schema emitted
        // from it are compared with the limit before the schema is emitted.
        let emission_bytes = match request.mode() {
            SchemaSurfaceMode::ShapedOnly => 0,
            SchemaSurfaceMode::OntologyComplete => {
                surface_emission_bytes(request.shapes(), request.namespaces(), surface)?
            }
        };
        surface.relation.enforce(limit, emission_bytes)?;
    }
    match request.mode() {
        SchemaSurfaceMode::ShapedOnly => {
            compile_with_value_vocab(request.shapes(), request.namespaces(), projection.as_ref())
        }
        SchemaSurfaceMode::OntologyComplete => compile_with_surface(
            request.shapes(),
            request.namespaces(),
            projection.as_ref(),
            surface,
        ),
    }
}

/// Compile a parsed [`Shapes`] graph, optionally projecting *value vocabularies*
/// to enum `$defs`.
///
/// Identical to [`compile`] when `projection` is `None`. When `Some`, each class
/// `V` marked as a value vocabulary (`V rdf:type <marker>`, the marker taken from
/// [`ValueVocab`]) is projected to a standalone `{LocalName(V)}Enum` `$def` whose
/// members are `V`'s named individuals — enumerated from the projection's ontology
/// graph UNIONED with the shapes graph — encoded as `{"@id": iri}` objects (the
/// same encoding the instance projector emits, so a projected instance validates).
/// The flat JSON-Schema `enum` keyword is always the load-bearing form; member
/// symbol names and docs ride the parallel `x-enum-varnames` / `x-enum-descriptions`
/// extension arrays. The projection is DERIVATION-ONLY: it never injects `sh:in`
/// and never mutates the validating shape set, so the live SHACL validator stays
/// open-world.
///
/// # Errors
/// Returns [`SchemaCompileError`] for unsafe keying, invalid value vocabularies,
/// resource ceilings, or a pattern that cannot be emitted faithfully.
pub fn compile_with_value_vocab(
    shapes: &Shapes,
    ns: &Namespaces,
    projection: Option<&ValueVocabProjection<'_>>,
) -> Result<CompiledSchema, SchemaCompileError> {
    // Keying invariant (fail-closed): every primary-namespace `$def`
    // is keyed by the class LOCAL NAME and the `@type` discriminator is
    // `<primary_prefix>:<LocalName>`. That is sound ONLY while every target
    // class is in a declared namespace and no two distinct class IRIs share a
    // key. Local-name keys are deliberate — a colon-bearing compact IRI is not
    // a valid OpenAPI `components/schemas` key (`^[a-zA-Z0-9._-]+$`) — so this
    // guard protects the precondition rather than widening the keys. A target
    // class from an undeclared namespace or a colliding key HARD-fails the
    // build here instead of silently mis-discriminating or clobbering a `$def`.
    validate_target_class_keys(shapes, ns)?;

    // Value-vocabulary enum `$defs` (projection-only): class IRI → (enum key,
    // `$def` body). Empty when `projection` is `None`. Enum keys are guarded for
    // collisions against each other and the class `$def` keys before use.
    let (vocab_enums, vocab_losses) = value_vocab_enum_defs(shapes, ns, projection)?;
    validate_value_vocab_enum_keys(shapes, ns, &vocab_enums)?;

    // PASS 1: compute the set of `def_key`s that WILL receive a `$def`, using
    // the EXACT same iteration AND the EXACT same key function (`ns.def_key`)
    // as the `$defs` map built below (every `Target::Class(..)` AND every
    // `Target::ImplicitClass(..)` of every non-deactivated node shape — both
    // mint a class `$def`). Keying this set by bare local name instead would
    // conflate a primary class with any non-primary class sharing its local
    // name (e.g. `gmeow:Distribution` vs `math:Distribution` both reducing to
    // `"Distribution"`), making one twin's presence mask the other's absence
    // from `$defs` — a dangling `$ref`. This lets the per-property emitter
    // decide whether a `sh:class C` ref can resolve before the `$defs` map is
    // fully built, so it never writes a dangling `$ref`.
    let mut emitted_defs: BTreeSet<String> = BTreeSet::new();
    for shape in &shapes.node_shapes {
        if shape.deactivated {
            continue;
        }
        for target in &shape.targets {
            if let Some(iri) = class_def_target_iri(target) {
                emitted_defs.insert(ns.def_key(iri));
            }
        }
    }
    // The value-vocabulary enum `$defs` are always emitted, so a `$ref` to one
    // (the referencing-property path) never dangles.
    for (key, _def) in vocab_enums.values() {
        emitted_defs.insert(key.clone());
    }

    // The referencing-property lookups: `sh:class` → enum key (class IRI keyed),
    // and predicate `rdfs:range` → enum key (predicate IRI keyed).
    let value_vocab_enums: BTreeMap<String, String> = vocab_enums
        .iter()
        .map(|(class_iri, (key, _def))| (class_iri.clone(), key.clone()))
        .collect();
    let predicate_ranges = value_vocab_predicate_ranges(shapes, projection, &vocab_enums);

    let mut ctx = Ctx::new(emitted_defs, value_vocab_enums, predicate_ranges, ns);
    ctx.model = Some(Arc::clone(&shapes.owner));
    // Enum enumeration losses (empty vocab, blank-node member) recorded first,
    // deterministically, ahead of the per-shape losses.
    ctx.record_entries(vocab_losses);
    ctx.record_entries(node_expression_deactivation_losses(shapes));

    // Build $defs: one entry per `sh:targetClass` of every active node shape,
    // keyed by the class local name; the body is the shape compiled as an object
    // schema.  Multiple target classes on one shape reuse the same body.
    let mut defs: Map<String, Value> = Map::new();
    for shape in &shapes.node_shapes {
        if shape.deactivated {
            continue;
        }
        let body = compile_object_schema(shape, &mut ctx);
        for target in &shape.targets {
            match target {
                Target::Class(c) => {
                    let name = ns.def_key(c.as_str());
                    // First writer wins for a given class name; bodies are identical
                    // per shape so this only matters if two shapes target the same
                    // class (last one would otherwise clobber). Keep deterministic by
                    // not overwriting an existing identical-by-construction entry.
                    defs.entry(name).or_insert_with(|| body.clone());
                }
                Target::ImplicitClass(t) => {
                    // The shape node IS the class (an implicit class target: the
                    // shape is also an `rdfs:Class`, or a `sh:ShapeClass`, with no
                    // explicit sh:targetClass) — genuinely representable as a `$def` keyed by
                    // the class itself, exactly like `Target::Class`. Not lossy, so
                    // no loss is recorded for it.
                    let name = ns.def_key(implicit_class_iri(t));
                    defs.entry(name).or_insert_with(|| body.clone());
                }
                Target::Sparql { .. } => {
                    // SHACL-AF `sh:target`/`sh:SPARQLTarget` selects focus nodes via
                    // an arbitrary SPARQL SELECT — there is no closed-world JSON
                    // Schema equivalent (it is not a class extension, so no `$def`
                    // can be keyed for it). This USED to be a silent exclusion (no
                    // `$def`, no loss); every SPARQL-targeted shape now records the
                    // drop instead of vanishing quietly.
                    ctx.record(
                        "sh:SPARQLTarget",
                        &shape.id,
                        "SHACL-AF SPARQL target (sh:target/sh:SPARQLTarget) selects focus \
                         nodes via an arbitrary SPARQL query with no closed-world JSON \
                         Schema equivalent; the shape's SPARQL-selected instances are not \
                         enforced by the emitted schema",
                        &[],
                    );
                }
                Target::Node(_) => {
                    // sh:targetNode selects specific focus nodes, not a class
                    // extension — no closed-world JSON Schema `$def` can be keyed
                    // for it. Record the drop instead of vanishing quietly.
                    ctx.record(
                        "sh:targetNode",
                        &shape.id,
                        "A shape targeted only via sh:targetNode selects specific focus \
                         nodes, not a class extension; it has no closed-world JSON Schema \
                         $def and its constraints are not enforced by the emitted schema.",
                        &[],
                    );
                }
                Target::SubjectsOf(_) => {
                    // sh:targetSubjectsOf selects focus nodes by a predicate's
                    // subject position, not a class extension — same non-representability
                    // as sh:targetNode.
                    ctx.record(
                        "sh:targetSubjectsOf",
                        &shape.id,
                        "A shape targeted only via sh:targetSubjectsOf selects focus nodes \
                         by a predicate's subject position, not a class extension; no \
                         closed-world JSON Schema $def can be keyed and its constraints are \
                         not enforced.",
                        &[],
                    );
                }
                Target::ObjectsOf(_) => {
                    // sh:targetObjectsOf selects focus nodes by a predicate's object
                    // position, not a class extension — same non-representability as
                    // sh:targetNode.
                    ctx.record(
                        "sh:targetObjectsOf",
                        &shape.id,
                        "A shape targeted only via sh:targetObjectsOf selects focus nodes \
                         by a predicate's object position, not a class extension; no \
                         closed-world JSON Schema $def can be keyed and its constraints are \
                         not enforced.",
                        &[],
                    );
                }
                Target::NodeExpression(_) => {
                    // A structured sh:targetNode selects the output of a node
                    // expression — no class extension, so no `$def` can be keyed.
                    ctx.record("sh:targetNode", &shape.id, NODE_EXPRESSION_TARGET_NOTE, &[]);
                }
                Target::Where(_) => {
                    // sh:targetWhere selects the nodes that conform to a shape —
                    // a definition, not a class extension a `$def` could key.
                    ctx.record("sh:targetWhere", &shape.id, WHERE_TARGET_NOTE, &[]);
                }
            }
        }
    }

    // The shared statement-metadata fragment.
    defs.insert("Annotation".to_owned(), annotation_def());

    let class_names: Vec<String> = defs
        .keys()
        .filter(|k| *k != "Annotation")
        .cloned()
        .collect();
    // `class_names` is already sorted because `defs` is a BTree-ordered Map iter.

    // The `@type`-discriminated `Node` schema (closed-world enforcement):
    // a node typed `<primary>:Foo` MUST satisfy `#/$defs/Foo`. Inserted AFTER
    // `class_names` is snapshotted so `Node` itself is never treated as a class
    // branch.
    defs.insert("Node".to_owned(), node_def(&class_names, ns));

    // Value-vocabulary enum `$defs` are inserted AFTER the `class_names` snapshot
    // (mirroring `Node`) so they are never treated as `@type` class branches, yet
    // still flow into both surfaces (JSON Schema `$defs` + OpenAPI
    // `components/schemas`) via the shared `defs` map.
    for (key, def) in vocab_enums.values() {
        defs.insert(key.clone(), def.clone());
    }
    debug_assert!(
        !ctx.literal_def_used,
        "only the ontology surface reads OWL values"
    );

    ctx.append_catalog_defs(&mut defs)?;
    render_documents(defs, ns, ctx.ledger)
}

fn compile_with_surface(
    shapes: &Shapes,
    ns: &Namespaces,
    projection: Option<&ValueVocabProjection<'_>>,
    surface: &SchemaSurface,
) -> Result<CompiledSchema, SchemaCompileError> {
    let (vocab_enums, vocab_losses) = value_vocab_enum_defs(shapes, ns, projection)?;
    validate_surface_keys(surface, ns, &vocab_enums)?;

    let mut emitted_defs: BTreeSet<String> = surface
        .classes
        .keys()
        .map(|class_iri| ns.def_key(class_iri))
        .collect();
    for (key, _definition) in vocab_enums.values() {
        emitted_defs.insert(key.clone());
    }
    let value_vocab_enums: BTreeMap<String, String> = vocab_enums
        .iter()
        .map(|(class_iri, (key, _definition))| (class_iri.clone(), key.clone()))
        .collect();
    let predicate_ranges = value_vocab_predicate_ranges(shapes, projection, &vocab_enums);
    let mut ctx = Ctx::new(emitted_defs, value_vocab_enums, predicate_ranges, ns);
    ctx.model = Some(Arc::clone(&shapes.owner));
    ctx.reserved_defs.extend(
        surface
            .fragments
            .keys()
            .map(|(owner, property)| fragment_key(ns, owner, property.as_deref())),
    );
    SharedFields::plan(surface, &mut ctx);
    ctx.surface_datatypes.clone_from(&surface.datatypes);
    ctx.literal_disjoint.clone_from(&surface.literal_disjoint);
    ctx.datatype_definitions
        .clone_from(&surface.datatype_definitions);
    ctx.record_entries(vocab_losses);
    ctx.record_entries(node_expression_deactivation_losses(shapes));

    let mut defs: Map<String, Value> = Map::new();
    for shape in &shapes.node_shapes {
        if shape.deactivated {
            continue;
        }
        let body = compile_object_schema(shape, &mut ctx);
        for target in &shape.targets {
            match target {
                Target::Class(class) => {
                    let class_iri = class.as_str();
                    let name = ns.def_key(class_iri);
                    defs.entry(name).or_insert_with(|| {
                        augment_object_schema(
                            body.clone(),
                            surface.classes.get(class_iri),
                            class_iri,
                            &mut ctx,
                        )
                    });
                }
                Target::ImplicitClass(term) => {
                    let class_iri = implicit_class_iri(term);
                    let name = ns.def_key(class_iri);
                    defs.entry(name).or_insert_with(|| {
                        augment_object_schema(
                            body.clone(),
                            surface.classes.get(class_iri),
                            class_iri,
                            &mut ctx,
                        )
                    });
                }
                Target::Sparql { .. } => ctx.record(
                    "sh:SPARQLTarget",
                    &shape.id,
                    "SHACL-AF SPARQL target (sh:target/sh:SPARQLTarget) selects focus \
                     nodes via an arbitrary SPARQL query with no closed-world JSON \
                     Schema equivalent; the shape's SPARQL-selected instances are not \
                     enforced by the emitted schema",
                    &[],
                ),
                Target::Node(_) => ctx.record(
                    "sh:targetNode",
                    &shape.id,
                    "A shape targeted only via sh:targetNode selects specific focus \
                     nodes, not a class extension; it has no closed-world JSON Schema \
                     $def and its constraints are not enforced by the emitted schema.",
                    &[],
                ),
                Target::SubjectsOf(_) => ctx.record(
                    "sh:targetSubjectsOf",
                    &shape.id,
                    "A shape targeted only via sh:targetSubjectsOf selects focus nodes \
                     by a predicate's subject position, not a class extension; no \
                     closed-world JSON Schema $def can be keyed and its constraints are \
                     not enforced.",
                    &[],
                ),
                Target::ObjectsOf(_) => ctx.record(
                    "sh:targetObjectsOf",
                    &shape.id,
                    "A shape targeted only via sh:targetObjectsOf selects focus nodes \
                     by a predicate's object position, not a class extension; no \
                     closed-world JSON Schema $def can be keyed and its constraints are \
                     not enforced.",
                    &[],
                ),
                Target::NodeExpression(_) => {
                    ctx.record("sh:targetNode", &shape.id, NODE_EXPRESSION_TARGET_NOTE, &[]);
                }
                Target::Where(_) => ctx.record("sh:targetWhere", &shape.id, WHERE_TARGET_NOTE, &[]),
            }
        }
    }

    for (class_iri, class) in &surface.classes {
        let key = ns.def_key(class_iri);
        if class.synthesized_open {
            defs.entry(key)
                .or_insert_with(|| open_surface_class_schema(class, class_iri, &mut ctx));
        } else {
            debug_assert!(
                defs.contains_key(&key),
                "every non-synthesized surface class has an active SHACL target"
            );
        }
    }

    // A subclass of `owl:Nothing` has no instance, whatever else it states.
    for (class_iri, class) in &surface.classes {
        if class.unsatisfiable {
            defs.insert(ns.def_key(class_iri), json!(false));
        }
    }

    defs.insert("Annotation".to_owned(), annotation_def());
    let class_names: Vec<String> = defs
        .keys()
        .filter(|key| *key != "Annotation")
        .cloned()
        .collect();
    defs.insert("Node".to_owned(), node_def(&class_names, ns));
    for (key, definition) in vocab_enums.values() {
        defs.insert(key.clone(), definition.clone());
    }
    // Restriction and disjunction fragments, inserted after the `Node`
    // discriminator is built so that none is mistaken for a class.
    for ((owner, property), fragment) in &surface.fragments {
        if !surface.classes.contains_key(owner) {
            continue;
        }
        if let Some(schema) = fragment_schema(
            owner,
            property.as_deref(),
            fragment,
            &surface.property_templates,
            &mut ctx,
        ) {
            defs.insert(fragment_key(ns, owner, property.as_deref()), schema);
        }
    }
    // The shared well-typed-literal definition, inserted after the `Node`
    // discriminator is built so that it is never mistaken for a class.
    if ctx.literal_def_used {
        defs.insert(LITERAL_DEF_KEY.to_owned(), checked_literal_def(ns));
    }

    ctx.append_catalog_defs(&mut defs)?;
    render_documents(defs, ns, ctx.ledger)
}

/// Serialize the definitions once in each dialect. Move the tree out of the
/// first envelope before rewriting its local references for OpenAPI.
fn render_documents(
    defs: Map<String, Value>,
    ns: &Namespaces,
    losses: LossLedger,
) -> Result<CompiledSchema, SchemaCompileError> {
    let mut schema = root_schema(ns);
    schema["$defs"] = crate::json_model::object(defs);
    let schema_json = to_pretty(&schema);
    let defs = std::mem::take(
        schema["$defs"]
            .as_object_mut()
            .expect("object installed above"),
    );
    let openapi = openapi_doc(defs.into_members().into_iter().collect())?;
    Ok(CompiledSchema {
        schema_json,
        openapi_json: to_pretty(&openapi),
        losses,
    })
}

/// The instance schema's `$id`: `schema/instance.schema.json` under the
/// primary namespace. JSON Schema draft 2020-12 §8.2.1 requires a `$id` to
/// carry no fragment, so a hash namespace (`http://purl.org/goodrelations/v1#`)
/// contributes its document IRI, as a directory, before the `#`.
pub(crate) fn instance_schema_id(ns: &Namespaces) -> String {
    let primary = ns.primary_ns();
    match primary.split_once('#') {
        Some((document, _)) if document.ends_with('/') => {
            format!("{document}schema/instance.schema.json")
        }
        Some((document, _)) => format!("{document}/schema/instance.schema.json"),
        None => format!("{primary}schema/instance.schema.json"),
    }
}

fn validate_surface_keys(
    surface: &SchemaSurface,
    ns: &Namespaces,
    vocab_enums: &BTreeMap<String, (String, Value)>,
) -> Result<(), SchemaCompileError> {
    let mut keys: BTreeMap<String, String> = reserved_key_seed();
    for class_iri in surface.classes.keys() {
        if !ns.is_known(class_iri) {
            return Err(SchemaCompileError::Namespace {
                iri: class_iri.clone(),
                reason: "class has no caller-declared prefix for discriminator/key emission"
                    .to_owned(),
            });
        }
        insert_definition_key(&mut keys, ns.def_key(class_iri), class_iri)?;
    }
    for (class_iri, (key, _definition)) in vocab_enums {
        if !ns.is_known(class_iri) {
            return Err(SchemaCompileError::Namespace {
                iri: class_iri.clone(),
                reason: "value-vocabulary class has no caller-declared prefix".to_owned(),
            });
        }
        insert_definition_key(&mut keys, key.clone(), class_iri)?;
    }
    for (owner, property) in surface.fragments.keys() {
        if surface.classes.contains_key(owner) {
            insert_definition_key(
                &mut keys,
                fragment_key(ns, owner, property.as_deref()),
                &format!("{owner} {}", property.as_deref().unwrap_or("disjunctions")),
            )?;
        }
    }
    for (class_iri, class) in &surface.classes {
        let mut property_keys: BTreeMap<String, String> = BTreeMap::new();
        for property_iri in class.properties.keys() {
            let key = ns.compact_iri(property_iri);
            if let Some(first) = property_keys.insert(key.clone(), property_iri.clone())
                && first != *property_iri
            {
                return Err(SchemaCompileError::DefinitionCollision {
                    key: format!("{}::{key}", ns.def_key(class_iri)),
                    first,
                    second: property_iri.clone(),
                });
            }
        }
    }
    Ok(())
}

fn insert_definition_key(
    keys: &mut BTreeMap<String, String>,
    key: String,
    resource: &str,
) -> Result<(), SchemaCompileError> {
    if let Some(first) = keys.insert(key.clone(), resource.to_owned())
        && first != resource
    {
        return Err(SchemaCompileError::DefinitionCollision {
            key,
            first,
            second: resource.to_owned(),
        });
    }
    Ok(())
}

fn augment_object_schema(
    mut body: Value,
    class: Option<&SurfaceClass>,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    let Some(class) = class else {
        return body;
    };
    let mut required: Vec<String> = Vec::new();
    if !class.properties.is_empty() {
        let properties = body
            .as_object_mut()
            .and_then(|object| object.get_mut("properties"))
            .and_then(Value::as_object_mut)
            .expect("compiled class object always has a properties map");
        let mut members: Map<_, _> = std::mem::take(properties)
            .into_members()
            .into_iter()
            .collect();
        for property in class.properties.values() {
            let key = ctx.ns.compact_iri(&property.iri);
            if let std::collections::btree_map::Entry::Vacant(slot) = members.entry(key) {
                let (schema, is_required) = ontology_property_schema(property, class_iri, ctx);
                if is_required {
                    required.push(slot.key().clone());
                }
                slot.insert(schema);
            }
        }
        *properties = members.into_iter().collect();
    }
    let object = body
        .as_object_mut()
        .expect("compiled class schema is an object");
    if !required.is_empty() {
        let mut keys: Vec<String> = object
            .get("required")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
        keys.extend(required);
        keys.sort();
        keys.dedup();
        crate::json_model::insert_sorted(
            object,
            "required",
            Value::Array(keys.into_iter().map(Value::String).collect()),
        );
    }
    // An enumeration narrows the focus node's `@id` and a named complement
    // its `@type`, each on that keyword's own property schema, so an emitter
    // that types properties keeps the class typed; a disjunction relates
    // several properties and is a class-level `allOf` conjunct.
    let mut identifiers: Option<BTreeSet<String>> = None;
    let mut excluded_types: BTreeSet<String> = BTreeSet::new();
    let mut disjunctions: Vec<Value> = Vec::new();
    for expression in &class.focus {
        match expression {
            OntologyExpression::OneOf(members) => {
                let enumerated: BTreeSet<String> = members
                    .iter()
                    .filter_map(|member| match &member.term {
                        Term::NamedNode(node) => Some(node.as_str().to_owned()),
                        _ => None,
                    })
                    .collect();
                identifiers = Some(match identifiers {
                    Some(previous) => previous.intersection(&enumerated).cloned().collect(),
                    None => enumerated,
                });
            }
            OntologyExpression::Complement(inner) => {
                if let OntologyExpression::Named(iri) = inner.as_ref() {
                    excluded_types.insert(ctx.ns.compact_iri(iri));
                }
            }
            _ => disjunctions.push(focus_schema(expression, &class.properties, class_iri, ctx)),
        }
    }
    if let Some(identifiers) = identifiers
        && let Some(Value::Object(id)) = object
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .and_then(|properties| properties.get_mut("@id"))
    {
        crate::json_model::insert_sorted(
            id,
            "enum",
            Value::Array(identifiers.into_iter().map(Value::String).collect()),
        );
    }
    if !excluded_types.is_empty()
        && let Some(Value::Object(at_type)) = object
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .and_then(|properties| properties.get_mut("@type"))
    {
        let matches: Vec<Value> = excluded_types
            .iter()
            .flat_map(|curie| {
                [
                    json!({ "const": curie }),
                    json!({ "type": "array", "contains": { "const": curie } }),
                ]
            })
            .collect();
        crate::json_model::insert_sorted(at_type, "not", json!({ "anyOf": matches }));
    }
    disjunctions.extend(
        class.disjunction_owners.iter().map(
            |owner| json!({ "$ref": format!("#/$defs/{}", fragment_key(ctx.ns, owner, None)) }),
        ),
    );
    if !disjunctions.is_empty() {
        let mut all_of = object
            .get("allOf")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        all_of.extend(disjunctions);
        crate::json_model::insert_sorted(object, "allOf", Value::Array(all_of));
    }
    if !class.unrepresented.is_empty() {
        let note = format!(
            "OWL class axioms not represented: {}",
            class.unrepresented.join("; ")
        );
        let comment = match object.get("$comment").and_then(Value::as_str) {
            Some(existing) => format!("{existing}; {note}"),
            None => note,
        };
        crate::json_model::insert_sorted(object, "$comment", Value::String(comment));
    }
    body
}

fn open_surface_class_schema(class: &SurfaceClass, class_iri: &str, ctx: &mut Ctx<'_>) -> Value {
    let body = json!({
        "type": "object",
        "properties": {
            "@id": { "type": "string" },
            "@type": {
                "anyOf": [
                    { "type": "string" },
                    { "type": "array", "items": { "type": "string" } }
                ]
            },
            "@annotation": { "$ref": "#/$defs/Annotation" }
        }
    });
    augment_object_schema(body, Some(class), class_iri, ctx)
}

/// One ontology property's schema on one class, and whether the class
/// requires it. An unrestricted property is optional; the OWL restrictions the
/// class inherits on it narrow its values and bound its cardinality.
fn ontology_property_schema(
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> (Value, bool) {
    if property.restriction_owners.is_empty() {
        debug_assert!(
            property.restrictions.is_empty(),
            "an inherited restriction has an owner"
        );
        let note = if property.functional {
            "Optional OWL/RDFS-derived property; owl:FunctionalProperty is represented as a scalar approximation."
        } else {
            "Optional OWL/RDFS-derived property; multiple values remain permitted."
        };
        return (SharedFields::schema(property, class_iri, ctx, note), false);
    }
    // Restricted: the unrestricted schema, and a reference to each nearest
    // owner's restriction fragment, which in turn references its own nearest
    // owning ancestors. The class requires the property when any restriction
    // it inherits requires a value.
    let note = if property.functional {
        "OWL/RDFS-derived property; owl:FunctionalProperty is represented as a scalar approximation; the class's OWL restrictions are referenced through allOf."
    } else {
        "OWL/RDFS-derived property; the class's OWL restrictions are referenced through allOf."
    };
    let mut conjuncts = vec![unrestricted_property_schema(property, class_iri, ctx, note)];
    conjuncts.extend(property.restriction_owners.iter().map(|owner| {
        json!({ "$ref": format!("#/$defs/{}", fragment_key(ctx.ns, owner, Some(&property.iri))) })
    }));
    let required = property
        .restrictions
        .iter()
        .any(Restriction::is_existential);
    (json!({ "allOf": conjuncts }), required)
}

/// A property's schema from its ranges and functionality alone.
fn unrestricted_property_schema(
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
    note: &str,
) -> Value {
    let mut single = if property.ranges.is_empty() {
        open_property_value_schema(ctx)
    } else {
        let mut conjuncts: Vec<Value> = Vec::with_capacity(property.ranges.len());
        for range in &property.ranges {
            conjuncts.push(filler_value_schema(range, property, class_iri, ctx));
        }
        if conjuncts.len() == 1 {
            conjuncts.pop().expect("one range expression")
        } else {
            json!({ "allOf": conjuncts })
        }
    };
    if let Value::Object(schema) = &mut single {
        crate::json_model::insert_sorted(
            schema,
            "$comment".to_owned(),
            Value::String(note.to_owned()),
        );
    }
    if property.functional {
        single
    } else {
        json!({
            "anyOf": [
                single.clone(),
                { "type": "array", "items": single }
            ]
        })
    }
}

/// The `$defs` key of one owner's restriction fragment on `property`, or of its
/// disjunction fragment when `property` is `None`.
pub(crate) fn fragment_key(ns: &Namespaces, owner: &str, property: Option<&str>) -> String {
    let owner = ns.def_key(owner);
    match property {
        Some(property) => {
            let slot: String = ns
                .compact_iri(property)
                .chars()
                .map(|character| {
                    if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                        character
                    } else {
                        '_'
                    }
                })
                .collect();
            format!("{owner}.Restriction.{slot}")
        }
        None => format!("{owner}.Disjunctions"),
    }
}

/// The schema of one fragment: what its owner owns on the slot, conjoined with
/// references to the nearest owning ancestors' fragments for the same slot.
fn fragment_schema(
    owner: &str,
    property: Option<&str>,
    fragment: &Fragment,
    templates: &BTreeMap<String, SurfaceProperty>,
    ctx: &mut Ctx<'_>,
) -> Option<Value> {
    let mut conjuncts: Vec<Value> = Vec::new();
    match property {
        Some(property) => {
            let template = templates.get(property)?;
            let mut values: Vec<Value> = Vec::new();
            for restriction in &fragment.restrictions {
                if let Restriction::AllValues(filler) = restriction {
                    let schema = filler_value_schema(filler, template, owner, ctx);
                    if !values.contains(&schema) {
                        values.push(schema);
                    }
                }
            }
            let single = match values.len() {
                0 => json!({}),
                1 => values.pop().expect("one value conjunct"),
                _ => json!({ "allOf": values }),
            };
            let (own, _) = restricted_value_schema(
                single,
                &fragment.restrictions,
                false,
                template,
                owner,
                ctx,
            );
            conjuncts.push(own);
        }
        None => {
            for disjunction in &fragment.disjunctions {
                conjuncts.push(focus_schema(disjunction, templates, owner, ctx));
            }
        }
    }
    conjuncts.extend(fragment.parents.iter().map(
        |parent| json!({ "$ref": format!("#/$defs/{}", fragment_key(ctx.ns, parent, property)) }),
    ));
    Some(if conjuncts.len() == 1 {
        conjuncts.pop().expect("one conjunct")
    } else {
        json!({ "allOf": conjuncts })
    })
}

/// The value schema of a property with no range. Under the OWL 2 RDF-Based
/// Semantics (§5.3) a property of any kind may take any node (an IRI may
/// denote a data value) or any well-typed literal.
fn open_property_value_schema(ctx: &mut Ctx<'_>) -> Value {
    json!({ "anyOf": [node_ref_schema(), any_list_schema(), checked_literal_schema(ctx)] })
}

/// The value schema of a range or a restriction filler, read by the OWL 2
/// RDF-Based Semantics (§5.3), the same for a property of every kind:
///
/// - an expression whose extension is empty by its form (`owl:Nothing`,
///   `¬owl:Thing`, the empty enumeration) admits no value: `false`;
/// - a data range admits its literals and any node, since an IRI may denote a
///   data value;
/// - a class expression admits its nodes and any well-typed literal, since a
///   class extension, `owl:Thing`'s included, may hold literals, unless no
///   literal is in it (a class disjoint with `rdfs:Literal`, `¬rdfs:Literal`).
fn filler_value_schema(
    expression: &OntologyExpression,
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    if expression.is_nothing() {
        return json!(false);
    }
    let schema = range_expression_schema(expression, property, class_iri, ctx);
    if crate::schema_surface::is_data_range(expression, &ctx.surface_datatypes) {
        json!({ "anyOf": [schema, node_ref_schema()] })
    } else if expression.excludes_literals(&ctx.literal_disjoint) {
        schema
    } else {
        json!({ "anyOf": [schema, checked_literal_schema(ctx)] })
    }
}

/// The value schema of a class expression no value schema states exactly
/// (a restriction or a complement): any node, as a class range projects; a
/// literal is admitted where the expression is a range or filler
/// ([`filler_value_schema`]).
fn open_class_value_schema() -> Value {
    json!({ "anyOf": [node_ref_schema(), any_list_schema()] })
}

/// A property's schema under OWL restrictions: `single` is one value's schema;
/// existentials (`owl:someValuesFrom`, `owl:hasValue`, qualified minimums)
/// require some values to meet their filler; cardinalities bound the count;
/// a qualified maximum bounds the count of values meeting an exactly
/// projected qualifier. Returns the schema and whether the property is
/// required.
///
/// One value is written unwrapped and several as an array (see
/// [`compile_property`]), so the schema accepts the lone form exactly when
/// one value can satisfy every restriction, and the array form exactly when
/// more than one value is permitted.
fn restricted_value_schema(
    single: Value,
    restrictions: &[Restriction],
    functional: bool,
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> (Value, bool) {
    let mut minimum = 0_u64;
    let mut maximum: Option<u64> = functional.then_some(1);
    let mut existential: Vec<(Value, u64)> = Vec::new();
    let mut bounded: Vec<(Value, u64)> = Vec::new();
    // A filler every value already meets counts all values: a minimum over it
    // is a minimum item count, a maximum over it a maximum item count.
    let mut every_value = vec![json!({}), without_comment(&single)];
    if let Some(Value::Array(conjuncts)) = every_value[1].get("allOf") {
        let conjuncts = conjuncts.clone();
        every_value.extend(conjuncts.iter().map(without_comment));
    }
    for restriction in restrictions {
        let (schema, at_least, at_most) = match restriction {
            // `owl:Nothing` has no member, so no value is permitted.
            Restriction::AllValues(filler) if filler.is_nothing() => (json!({}), None, Some(0)),
            Restriction::AllValues(_) | Restriction::HasSelf => continue,
            Restriction::SomeValues(filler) => (
                filler_value_schema(filler, property, class_iri, ctx),
                Some(1),
                None,
            ),
            Restriction::HasValue(value) => {
                if value.is_anonymous() {
                    (json!({}), Some(1), None)
                } else {
                    (
                        value_equal_schema(&value.term, property, class_iri, ctx),
                        Some(1),
                        None,
                    )
                }
            }
            Restriction::Min(count, None) => (json!({}), Some(*count), None),
            Restriction::Max(count, None) => (json!({}), None, Some(*count)),
            Restriction::Exact(count, None) => (json!({}), Some(*count), Some(*count)),
            Restriction::Min(count, Some(qualifier)) => (
                filler_value_schema(qualifier, property, class_iri, ctx),
                Some(*count),
                None,
            ),
            // No value meets an empty qualifier: no more than `count` of
            // them, or exactly none, constrains nothing, and exactly `count`
            // (at least one) leaves the class no instance.
            Restriction::Max(_, Some(qualifier)) | Restriction::Exact(0, Some(qualifier))
                if qualifier.is_nothing() =>
            {
                continue;
            }
            Restriction::Exact(count, Some(qualifier)) if qualifier.is_nothing() => {
                (json!(false), Some(*count), None)
            }
            Restriction::Max(count, Some(qualifier)) => {
                if !counts_exactly(qualifier, ctx.datatype_scope()) {
                    continue;
                }
                (
                    judged_schema(qualifier, property, class_iri, ctx),
                    None,
                    Some(*count),
                )
            }
            Restriction::Exact(count, Some(qualifier)) => {
                if counts_exactly(qualifier, ctx.datatype_scope()) {
                    // Counted from above over the literals the qualifier
                    // judges, and from below over every literal it admits, so
                    // neither bound rejects a conforming value.
                    let judged = judged_schema(qualifier, property, class_iri, ctx);
                    if every_value.contains(&without_comment(&judged)) {
                        maximum = Some(maximum.map_or(*count, |current| current.min(*count)));
                    } else {
                        bounded.push((judged, *count));
                    }
                }
                (
                    filler_value_schema(qualifier, property, class_iri, ctx),
                    Some(*count),
                    None,
                )
            }
        };
        let counts_every_value = every_value.contains(&without_comment(&schema));
        if let Some(count) = at_least.filter(|count| *count > 0) {
            minimum = minimum.max(count);
            if !counts_every_value {
                existential.push((schema.clone(), count));
            }
        }
        if let Some(count) = at_most {
            if counts_every_value {
                maximum = Some(maximum.map_or(count, |current| current.min(count)));
            } else {
                bounded.push((schema, count));
            }
        }
    }
    let required = minimum >= 1;
    if without_comment(&single) == json!({})
        && existential.is_empty()
        && bounded.is_empty()
        && minimum <= 1
        && maximum.is_none()
    {
        // Any value, any number of them: the property need only be present.
        return (single, required);
    }
    let scalar_allowed = minimum <= 1 && maximum != Some(0);
    let array_allowed = maximum.is_none_or(|count| count >= 2);

    let mut scalar_parts = vec![single.clone()];
    scalar_parts.extend(existential.iter().map(|(schema, _)| schema.clone()));
    scalar_parts.extend(
        bounded
            .iter()
            .filter(|(_, count)| *count == 0)
            .map(|(schema, _)| json!({ "not": schema })),
    );
    let scalar = if scalar_parts.len() == 1 {
        single.clone()
    } else {
        json!({ "allOf": scalar_parts })
    };

    let mut array: Map<String, Value> = Map::new();
    array.insert("type".to_owned(), json!("array"));
    array.insert("items".to_owned(), single);
    if minimum > 0 {
        array.insert("minItems".to_owned(), json!(minimum));
    }
    if let Some(count) = maximum {
        array.insert("maxItems".to_owned(), json!(count));
    }
    let mut clauses: Vec<Map<String, Value>> = Vec::new();
    for (schema, count) in &existential {
        let mut clause = Map::new();
        clause.insert("contains".to_owned(), schema.clone());
        if *count > 1 {
            clause.insert("minContains".to_owned(), json!(*count));
        }
        clauses.push(clause);
    }
    for (schema, count) in &bounded {
        let mut clause = Map::new();
        clause.insert("contains".to_owned(), schema.clone());
        clause.insert("minContains".to_owned(), json!(0));
        clause.insert("maxContains".to_owned(), json!(*count));
        clauses.push(clause);
    }
    if clauses.len() == 1 {
        array.extend(clauses.pop().expect("one clause"));
    } else if !clauses.is_empty() {
        array.insert(
            "allOf".to_owned(),
            Value::Array(clauses.into_iter().map(crate::json_model::object).collect()),
        );
    }
    let array = crate::json_model::object(array);

    let schema = match (scalar_allowed, array_allowed) {
        (true, true) => {
            // A lone value is never an array, so the lone form must reject
            // arrays, or an array would pass through it unjudged.
            let scalar = if rejects_arrays(&scalar) {
                scalar
            } else if without_comment(&scalar) == json!({}) {
                json!({ "type": ["boolean", "number", "object", "string"] })
            } else {
                json!({
                    "type": ["boolean", "number", "object", "string"],
                    "allOf": [scalar]
                })
            };
            json!({ "anyOf": [scalar, array] })
        }
        // A lone value is never an array: where only the lone form is
        // permitted, an array is refused.
        (true, false) => {
            if rejects_arrays(&scalar) {
                scalar
            } else if without_comment(&scalar) == json!({}) {
                json!({ "type": ["boolean", "number", "object", "string"] })
            } else {
                json!({
                    "type": ["boolean", "number", "object", "string"],
                    "allOf": [scalar]
                })
            }
        }
        (false, true) => array,
        (false, false) => Value::Bool(false),
    };
    (schema, required)
}

/// `schema` without its `$comment` annotation, for comparing what two schemas
/// accept.
fn without_comment(schema: &Value) -> Value {
    let mut schema = schema.clone();
    if let Value::Object(object) = &mut schema {
        object.remove("$comment");
    }
    schema
}

/// The schema of one class-level anonymous superclass expression, judged on
/// the focus node: a disjunction of restrictions over the class's own
/// properties, an enumeration of its `@id`, or the exclusion of a named
/// class from its `@type`.
fn focus_schema(
    expression: &OntologyExpression,
    properties: &BTreeMap<String, SurfaceProperty>,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    match expression {
        OntologyExpression::Restriction(on, restriction) => {
            let Some(property) = on.named().and_then(|iri| properties.get(iri)) else {
                debug_assert!(false, "a projected disjunct restricts an emitted property");
                return json!({});
            };
            let single = match restriction.as_ref() {
                Restriction::AllValues(filler) => {
                    filler_value_schema(filler, property, class_iri, ctx)
                }
                _ => json!({}),
            };
            let (schema, required) = restricted_value_schema(
                single,
                std::slice::from_ref(restriction.as_ref()),
                false,
                property,
                class_iri,
                ctx,
            );
            let key = ctx.ns.compact_iri(&property.iri);
            let mut properties = Map::new();
            properties.insert(key.clone(), schema);
            let mut fragment = Map::new();
            fragment.insert(
                "properties".to_owned(),
                crate::json_model::object(properties),
            );
            if required {
                fragment.insert("required".to_owned(), json!([key]));
            }
            crate::json_model::object(fragment)
        }
        OntologyExpression::Union(members) => {
            let alternatives: Vec<Value> = members
                .iter()
                .map(|member| focus_schema(member, properties, class_iri, ctx))
                .collect();
            json!({ "anyOf": alternatives })
        }
        OntologyExpression::Intersection(members) => {
            let conjuncts: Vec<Value> = members
                .iter()
                .map(|member| focus_schema(member, properties, class_iri, ctx))
                .collect();
            json!({ "allOf": conjuncts })
        }
        OntologyExpression::OneOf(members) => {
            let identifiers: Vec<Value> = members
                .iter()
                .filter_map(|member| match &member.term {
                    Term::NamedNode(node) => Some(Value::String(node.as_str().to_owned())),
                    _ => None,
                })
                .collect();
            json!({ "properties": { "@id": { "enum": identifiers } } })
        }
        OntologyExpression::Complement(inner) => match inner.as_ref() {
            OntologyExpression::Named(iri) => {
                json!({ "not": type_discriminator(&ctx.ns.compact_iri(iri)) })
            }
            _ => {
                debug_assert!(false, "only a named complement is projected");
                json!({})
            }
        },
        OntologyExpression::Named(_)
        | OntologyExpression::DatatypeRestriction(..)
        | OntologyExpression::DatatypeComplement(_) => {
            debug_assert!(false, "not a focus projection");
            json!({})
        }
    }
}

fn range_expression_schema(
    expression: &OntologyExpression,
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    match expression {
        OntologyExpression::Named(iri) => named_range_schema(iri, property, class_iri, ctx),
        OntologyExpression::Union(members) => {
            let alternatives: Vec<Value> = members
                .iter()
                .map(|member| range_expression_schema(member, property, class_iri, ctx))
                .collect();
            json!({ "anyOf": alternatives })
        }
        OntologyExpression::Intersection(members) => {
            let conjuncts: Vec<Value> = members
                .iter()
                .map(|member| range_expression_schema(member, property, class_iri, ctx))
                .collect();
            json!({ "allOf": conjuncts })
        }
        OntologyExpression::OneOf(members) => {
            if members.iter().any(ExpressionTerm::is_anonymous) {
                if members.iter().all(ExpressionTerm::is_literal) {
                    checked_literal_schema(ctx)
                } else {
                    open_class_value_schema()
                }
            } else if members.is_empty() {
                // The empty enumeration has no member.
                json!(false)
            } else if members.iter().all(ExpressionTerm::is_literal) {
                // A literal enumeration holds a value equal to a member, in
                // whatever literal denotes it (`"01"^^xsd:integer` for `1`).
                // The members' own projections come first, as one `enum`, so
                // a consumer that types enumerations still finds one.
                let projected: Vec<Value> = members
                    .iter()
                    .map(|member| crate::instance::project_value(&member.term, ctx.ns))
                    .collect();
                let mut alternatives = vec![json!({ "enum": projected })];
                alternatives.extend(
                    members
                        .iter()
                        .map(|member| value_equal_schema(&member.term, property, class_iri, ctx)),
                );
                json!({ "anyOf": alternatives })
            } else {
                let values: Vec<Value> = members
                    .iter()
                    .map(|member| crate::instance::project_value(&member.term, ctx.ns))
                    .collect();
                json!({ "enum": values })
            }
        }
        OntologyExpression::DatatypeRestriction(base, facets) => {
            datatype_restriction_schema(base, facets, property, class_iri, ctx)
        }
        OntologyExpression::DatatypeComplement(inner) => {
            if counts_exactly(inner, ctx.datatype_scope()) {
                // Only the literals the range judges are negated, so an
                // `owl:rational` literal is admitted rather than rejected
                // unjudged.
                let negated = judged_schema(inner, property, class_iri, ctx);
                json!({ "allOf": [checked_literal_schema(ctx), { "not": negated }] })
            } else {
                checked_literal_schema(ctx)
            }
        }
        OntologyExpression::Complement(_) | OntologyExpression::Restriction(..) => {
            open_class_value_schema()
        }
    }
}

/// An `owl:onDatatype`/`owl:withRestrictions` data range as one value's
/// schema: the base datatype and every facet the shared SHACL value-constraint
/// compiler states exactly ([`facet_supported`]), compiled by that compiler
/// so a facet means here what the equivalent SHACL constraint means. A facet it
/// cannot state exactly is left out and reported in the class-expression
/// manifest.
fn datatype_restriction_schema(
    base: &str,
    facets: &[(String, ExpressionTerm)],
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    // A defined base (OWL 2 Structural Specification §9.4) has no literals of
    // its own and is a synonym of its definition: the facets restrict the
    // datatype the definition restricts.
    let expanded = match expand_defined_base(base, facets, &ctx.datatype_definitions) {
        DefinedBase::Plain => {
            return tagged_restriction_schema(base, facets, property, class_iri, ctx);
        }
        DefinedBase::Expanded(inner, inner_facets) => {
            return range_expression_schema(
                &OntologyExpression::DatatypeRestriction(inner, inner_facets),
                property,
                class_iri,
                ctx,
            );
        }
        // Facets cannot restrict this definition, so its values are admitted
        // unrestricted, and the manifest reports the approximation.
        DefinedBase::Opaque(Some(definition)) => definition.clone(),
        DefinedBase::Opaque(None) => {
            return tagged_restriction_schema(base, facets, property, class_iri, ctx);
        }
    };
    if ctx.defining.iter().any(|defining| defining == base) {
        return tagged_restriction_schema(base, facets, property, class_iri, ctx);
    }
    ctx.defining.push(base.to_owned());
    let defined = range_expression_schema(&expanded, property, class_iri, ctx);
    ctx.defining.pop();
    defined
}

/// [`datatype_restriction_schema`] over the base as named: a literal whose
/// value lies in the base's value space and meets every facet the shared
/// compiler states exactly on it.
fn tagged_restriction_schema(
    base: &str,
    facets: &[(String, ExpressionTerm)],
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    if !facets
        .iter()
        .any(|(facet, value)| facet_supported(base, facet, &value.term))
    {
        // No facet projects, so the range is its base datatype's.
        return named_range_schema(base, property, class_iri, ctx);
    }
    let mut value_facets = Vec::new();
    let mut lexical_facets = Vec::new();
    for (facet, value) in facets {
        if !facet_supported(base, facet, &value.term) {
            continue;
        }
        let Term::Literal(literal) = &value.term else {
            continue;
        };
        match facet.as_str() {
            XSD_MIN_INCLUSIVE => value_facets.push(Constraint::MinInclusive(value.term.clone())),
            XSD_MAX_INCLUSIVE => value_facets.push(Constraint::MaxInclusive(value.term.clone())),
            XSD_MIN_EXCLUSIVE => value_facets.push(Constraint::MinExclusive(value.term.clone())),
            XSD_MAX_EXCLUSIVE => value_facets.push(Constraint::MaxExclusive(value.term.clone())),
            XSD_LENGTH | XSD_MIN_LENGTH | XSD_MAX_LENGTH => {
                let Some(length) = non_negative_integer(literal.value()) else {
                    continue;
                };
                if facet != XSD_MAX_LENGTH {
                    lexical_facets.push(Constraint::MinLength(length));
                }
                if facet != XSD_MIN_LENGTH {
                    lexical_facets.push(Constraint::MaxLength(length));
                }
            }
            XSD_PATTERN => lexical_facets.push(Constraint::Pattern {
                regex: xsd_pattern_as_xpath(literal.value()),
                flags: None,
                compiled: Arc::default(),
            }),
            _ => {}
        }
    }
    value_space_schema(
        base,
        &value_facets,
        &lexical_facets,
        property,
        class_iri,
        ctx,
    )
}

/// One value's schema for "equal to `term`" under OWL's value equality
/// (OWL 2 Structural Specification §4: a literal denotes a data value, and
/// literals are equal when their values are). A number matches every literal
/// of the map's real-number datatypes with that value (`"01"^^xsd:integer`,
/// `"1.0"^^xsd:decimal` and the bare `1` for `1`); a string every string
/// datatype's literal whose whitespace-processed value it is; a boolean `1`
/// as well as `true`. An IRI, and a literal with a language tag, match their
/// own projection. A literal of any other datatype matches any literal of
/// that datatype, since no pattern finds its equal values (a `dateTime` in
/// another time zone); the manifest reports that as an approximation.
fn value_equal_schema(
    term: &Term,
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    let class = Term::NamedNode(NamedNode::from(class_iri));
    let class_name = ShapeName {
        term: &class,
        text: class_iri,
    };
    let Term::Literal(literal) = term else {
        return json!({ "const": crate::instance::project_value(term, ctx.ns) });
    };
    if literal.language().is_some() {
        return json!({ "const": crate::instance::project_value(term, ctx.ns) });
    }
    let datatype = literal.datatype_str();
    let key = ctx.ns.compact_iri(&property.iri);
    if crate::owl_value_space::is_numeric(datatype) {
        let mut alternatives = Vec::new();
        for (local, ..) in crate::owl_value_space::numeric_datatypes() {
            let constraints = [
                Constraint::Datatype(vec![NamedNode::from(format!("{XSD_NS}{local}").as_str())]),
                Constraint::MaxCount(1),
                Constraint::MinInclusive(term.clone()),
                Constraint::MaxInclusive(term.clone()),
            ];
            alternatives.push(compile_property(&constraints, class_name, &key, "", ctx).0);
        }
        if !ctx.judged_only {
            alternatives.push(datatype_value_schema(OWL_RATIONAL, ctx.ns));
        }
        return json!({ "anyOf": alternatives });
    }
    if matches!(datatype, XSD_DOUBLE | XSD_FLOAT) {
        let constraints = [
            Constraint::Datatype(vec![NamedNode::from(datatype)]),
            Constraint::MaxCount(1),
            Constraint::MinInclusive(term.clone()),
            Constraint::MaxInclusive(term.clone()),
        ];
        return compile_property(&constraints, class_name, &key, "", ctx).0;
    }
    if datatype == XSD_BOOLEAN {
        let truth = matches!(
            literal.value().trim_matches([' ', '\t', '\n', '\r']),
            "true" | "1"
        );
        let lexical = if truth { "true|1" } else { "false|0" };
        return json!({
            "anyOf": [
                { "const": truth },
                {
                    "type": "object",
                    "properties": {
                        "@type": { "const": ctx.ns.compact_iri(XSD_BOOLEAN) },
                        "@value": {
                            "type": "string",
                            "pattern": format!("^[\\t\\n\\r ]*(?:{lexical})[\\t\\n\\r ]*$")
                        }
                    },
                    "required": ["@value", "@type"]
                }
            ]
        });
    }
    if datatype
        .strip_prefix(XSD_NS)
        .is_some_and(crate::owl_value_space::is_string_datatype)
    {
        // A string literal's value is its lexical form, whatever its string
        // datatype, so an equal value is the same lexical form under any of
        // them.
        let pattern = format!("^{}$", ecma_escape(literal.value()));
        let mut alternatives = Vec::new();
        for local in crate::owl_value_space::string_datatypes() {
            if local == "string" {
                alternatives.push(json!({ "type": "string", "pattern": pattern }));
            } else {
                alternatives.push(json!({
                    "type": "object",
                    "properties": {
                        "@type": { "const": ctx.ns.compact_iri(&format!("{XSD_NS}{local}")) },
                        "@value": { "type": "string", "pattern": pattern }
                    },
                    "required": ["@value", "@type"]
                }));
            }
        }
        return json!({ "anyOf": alternatives });
    }
    value_space_schema(datatype, &[], &[], property, class_iri, ctx)
}

/// `text` as an ECMA-262 pattern matching it literally.
fn ecma_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "^$\\.*+?()[]{}|/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// One literal's schema for an OWL datatype, read by its value space (OWL 2
/// Structural Specification §4) rather than by its tag as `sh:datatype`
/// reads it: a literal of any datatype of the map whose value lies in
/// `datatype`'s value space (`"7"^^xsd:nonNegativeInteger` and the bare
/// integer `1` for `xsd:decimal`, `"a"^^xsd:token` for `xsd:string`), meeting
/// the value facets (numeric and temporal bounds) and the lexical ones
/// (lengths, patterns), which hold of a string literal's lexical form, its
/// value. A datatype no other shares values with is its own tag. Where some
/// admitted literal's value is not judged
/// ([`owl_value_space::ValueSpace::unjudged_rationals`]), the manifest reports
/// the approximation.
fn value_space_schema(
    datatype: &str,
    value_facets: &[Constraint],
    lexical_facets: &[Constraint],
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    let class = Term::NamedNode(NamedNode::from(class_iri));
    let class_name = ShapeName {
        term: &class,
        text: class_iri,
    };
    let key = ctx.ns.compact_iri(&property.iri);
    let Some(space) = crate::owl_value_space::value_space(datatype) else {
        if value_facets.is_empty() && lexical_facets.is_empty() {
            return datatype_value_schema(datatype, ctx.ns);
        }
        let mut constraints = vec![
            Constraint::Datatype(vec![NamedNode::from(datatype)]),
            Constraint::MaxCount(1),
        ];
        constraints.extend(value_facets.iter().cloned());
        constraints.extend(lexical_facets.iter().cloned());
        return compile_property(&constraints, class_name, &key, "", ctx).0;
    };
    let mut alternatives = Vec::with_capacity(space.members.len() + 1);
    for member in &space.members {
        // Every member's value is its lexical form where a length or pattern
        // facet applies (a string datatype), so the lexical facets hold of
        // every member.
        let lexical = lexical_facets;
        if member.min.is_none()
            && member.max.is_none()
            && member.pattern.is_none()
            && value_facets.is_empty()
            && lexical.is_empty()
        {
            alternatives.push(datatype_value_schema(&member.datatype, ctx.ns));
            continue;
        }
        let mut constraints = vec![
            Constraint::Datatype(vec![NamedNode::from(member.datatype.as_str())]),
            Constraint::MaxCount(1),
        ];
        let integer = |value: i128| {
            Term::Literal(crate::term::Literal::new_typed_literal(
                value.to_string(),
                NamedNode::from(XSD_INTEGER),
            ))
        };
        if let Some(min) = member.min {
            constraints.push(Constraint::MinInclusive(integer(min)));
        }
        if let Some(max) = member.max {
            constraints.push(Constraint::MaxInclusive(integer(max)));
        }
        if let Some(pattern) = &member.pattern {
            constraints.push(Constraint::Pattern {
                regex: pattern.clone(),
                flags: None,
                compiled: Arc::default(),
            });
        }
        constraints.extend(value_facets.iter().cloned());
        constraints.extend(lexical.iter().cloned());
        alternatives.push(compile_property(&constraints, class_name, &key, "", ctx).0);
    }
    if space.unjudged_rationals && !ctx.judged_only {
        alternatives.push(datatype_value_schema(OWL_RATIONAL, ctx.ns));
    }
    if alternatives.len() == 1 {
        alternatives.pop().expect("one alternative")
    } else {
        json!({ "anyOf": alternatives })
    }
}

/// `expression`'s value schema without the `owl:rational` literals it would
/// admit unjudged: the literals whose values it judges.
fn judged_schema(
    expression: &OntologyExpression,
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    let outer = std::mem::replace(&mut ctx.judged_only, true);
    let schema = range_expression_schema(expression, property, class_iri, ctx);
    ctx.judged_only = outer;
    schema
}

fn named_range_schema(
    iri: &str,
    property: &SurfaceProperty,
    class_iri: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    if let Some(enum_key) = ctx.value_vocab_enums.get(iri) {
        return json!({ "$ref": format!("#/$defs/{enum_key}") });
    }
    // An object property ranging over a datatype is read by the OWL 2 Full
    // (RDF-Based) Semantics, §5.3: its values are that datatype's literals.
    let as_literal = property.kind != OntologyPropertyKind::Object
        || iri.starts_with(XSD_NS)
        || property.datatype_iris.contains(iri)
        || crate::schema_surface::is_builtin_datatype(iri)
        || ctx.surface_datatypes.contains(iri);
    // A defined datatype admits a literal typed with it by name, or a value
    // that meets its defining data range.
    if as_literal
        && let Some(definition) = ctx.datatype_definitions.get(iri).cloned()
        && !ctx.defining.iter().any(|defining| defining == iri)
    {
        ctx.defining.push(iri.to_owned());
        let defined = range_expression_schema(&definition, property, class_iri, ctx);
        ctx.defining.pop();
        return json!({ "anyOf": [datatype_value_schema(iri, ctx.ns), defined] });
    }
    if iri == rdfs::LITERAL {
        return checked_literal_schema(ctx);
    }
    if iri == RDF_LANG_STRING || iri == RDF_DIR_LANG_STRING {
        return datatype_value_schema(iri, ctx.ns);
    }
    if as_literal && iri == RDF_PLAIN_LITERAL {
        // OWL 2 §4.3: the strings, with or without a language tag.
        return json!({
            "anyOf": [
                datatype_value_schema(XSD_STRING, ctx.ns),
                datatype_value_schema(RDF_LANG_STRING, ctx.ns)
            ]
        });
    }
    if as_literal && (iri == OWL_REAL || iri == OWL_RATIONAL) {
        return numeric_literal_schema(iri == OWL_REAL, ctx.ns);
    }
    if property.datatype_iris.contains(iri)
        || iri.starts_with(XSD_NS)
        || (as_literal
            && (crate::schema_surface::is_builtin_datatype(iri)
                || ctx.surface_datatypes.contains(iri)))
    {
        return value_space_schema(iri, &[], &[], property, class_iri, ctx);
    }
    // A class range is an open carrier: any node, or any list (the projection
    // carries a list value, `rdf:nil` included, as its `@list`), and an
    // instance of a shaped class may be carried inline. A literal's projection
    // is no inline instance (it has `@value`), so a literal is admitted only
    // as a checked literal ([`filler_value_schema`]).
    let key = ctx.ns.def_key(iri);
    if ctx.emitted_defs.contains(&key) {
        json!({
            "anyOf": [
                node_ref_schema(),
                any_list_schema(),
                { "$ref": format!("#/$defs/{key}"), "properties": { "@value": false } }
            ]
        })
    } else {
        json!({ "anyOf": [node_ref_schema(), any_list_schema()] })
    }
}

/// The literals in the value space of `owl:real` (`real`) or `owl:rational`:
/// a bare integer, or a literal tagged with an integer-family datatype,
/// `xsd:decimal`, `owl:rational` or (for `owl:real`) `owl:real`. Lexical forms
/// are not judged, so this is an approximation the class-expression manifest
/// reports.
fn numeric_literal_schema(real: bool, ns: &Namespaces) -> Value {
    let mut types: Vec<Value> = INTEGER_DATATYPES
        .iter()
        .map(|(local, _, _)| Value::String(ns.compact_iri(&format!("{XSD_NS}{local}"))))
        .collect();
    types.push(Value::String(ns.compact_iri(XSD_DECIMAL)));
    types.push(Value::String(ns.compact_iri(OWL_RATIONAL)));
    if real {
        types.push(Value::String(ns.compact_iri(OWL_REAL)));
    }
    json!({
        "anyOf": [
            { "type": "integer" },
            {
                "type": "object",
                "properties": { "@value": { "type": "string" }, "@type": { "enum": types } },
                "required": ["@value", "@type"]
            }
        ]
    })
}

/// The XSD `collapse` whitespace a lexical pattern allows around a form.
const WS: &str = "[\\t\\n\\r ]*";

/// A reference to every well-typed literal, in its projected form (the
/// reserved `Literal` definition, [`checked_literal_def`]), as the OWL 2 RDF-Based
/// Semantics with the OWL 2 datatype map reads it: a literal is well typed
/// when its lexical form is in its datatype's lexical space, and an ill-typed
/// one (`"abc"^^xsd:integer`) makes the graph inconsistent, so no value is
/// one. A bare string, number or boolean is well typed by its projection; a
/// language-tagged string needs a well-formed tag; a typed literal of a
/// datatype the map judges by a pattern is held to it (`owl:real` has no
/// lexical form, `rdf:langString` and `rdf:dirLangString` none without a tag).
/// Every other typed literal is admitted unjudged: one typed `rdf:XMLLiteral`
/// (whose lexical space, well-balanced XML, no pattern states), and one of a
/// datatype outside the map, which constrains nothing.
fn checked_literal_schema(ctx: &mut Ctx<'_>) -> Value {
    ctx.literal_def_used = true;
    json!({ "$ref": format!("#/$defs/{LITERAL_DEF_KEY}") })
}

/// The reserved `$def` that [`checked_literal_schema`] references.
const LITERAL_DEF_KEY: &str = "Literal";

/// The body of the reserved `Literal` definition.
fn checked_literal_def(ns: &Namespaces) -> Value {
    let typed = |datatype: &str, lexical: Value| {
        json!({
            "type": "object",
            "properties": {
                "@type": { "const": ns.compact_iri(datatype) },
                "@value": lexical
            },
            "required": ["@value", "@type"]
        })
    };
    let pattern =
        |body: &str| json!({ "type": "string", "pattern": format!("^{WS}(?:{body}){WS}$") });
    let year = "-?(?:[1-9][0-9]{3,}|0[0-9]{3})";
    let month_day = "(?:(?:0[13578]|1[02])-(?:0[1-9]|[12][0-9]|3[01])|(?:0[469]|11)-(?:0[1-9]|[12][0-9]|30)|02-(?:0[1-9]|1[0-9]|2[0-9]))";
    let clock = "(?:(?:[01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](?:\\.[0-9]+)?|24:00:00(?:\\.0+)?)";
    let zone = "(?:Z|[+\\-](?:(?:0[0-9]|1[0-3]):[0-5][0-9]|14:00))";
    let mut judged: Vec<String> = Vec::new();
    let mut alternatives = vec![
        json!({ "type": "string" }),
        json!({ "type": "number" }),
        json!({ "type": "boolean" }),
        json!({
            "type": "object",
            "properties": {
                "@value": { "type": "string" },
                "@language": {
                    "type": "string",
                    "pattern": "^[a-zA-Z]{1,8}(?:-[a-zA-Z0-9]{1,8})*$"
                },
                "@direction": {
                    "enum": [RdfTextDirection::Ltr.as_str(), RdfTextDirection::Rtl.as_str()]
                }
            },
            "required": ["@value", "@language"]
        }),
    ];
    for local in ["boolean", "decimal", "double", "float"]
        .into_iter()
        .chain(INTEGER_DATATYPES.iter().map(|(local, ..)| *local))
    {
        let datatype = format!("{XSD_NS}{local}");
        // The typed form of the datatype's own value schema states its
        // lexical space.
        let schema = datatype_value_schema(&datatype, ns);
        let typed_form = schema
            .get("anyOf")
            .and_then(Value::as_array)
            .and_then(|forms| forms.last().cloned())
            .unwrap_or(schema);
        judged.push(ns.compact_iri(&datatype));
        alternatives.push(typed_form);
    }
    let mut add = |datatype: String, lexical: Option<Value>| {
        if let Some(lexical) = lexical {
            alternatives.push(typed(&datatype, lexical));
        }
        judged.push(ns.compact_iri(&datatype));
    };
    for local in crate::owl_value_space::string_datatypes() {
        let lexical = crate::owl_value_space::string_value_pattern(local).map_or_else(
            || json!({ "type": "string" }),
            |body| json!({ "type": "string", "pattern": format!("^(?:{body})$") }),
        );
        add(format!("{XSD_NS}{local}"), Some(lexical));
    }
    add(
        format!("{XSD_NS}dateTime"),
        Some(pattern(&format!("{year}-{month_day}T{clock}{zone}?"))),
    );
    add(
        format!("{XSD_NS}dateTimeStamp"),
        Some(pattern(&format!("{year}-{month_day}T{clock}{zone}"))),
    );
    add(
        format!("{XSD_NS}hexBinary"),
        Some(pattern("(?:[0-9a-fA-F]{2})*")),
    );
    add(
        format!("{XSD_NS}base64Binary"),
        Some(pattern(
            "(?:(?:[A-Za-z0-9+/] ?){4})*(?:(?:[A-Za-z0-9+/] ?){3}[A-Za-z0-9+/]|(?:[A-Za-z0-9+/] ?){2}[AEIMQUYcgkosw048] ?=|[A-Za-z0-9+/] ?[AQgw] ?= ?=)?",
        )),
    );
    add(format!("{XSD_NS}anyURI"), Some(json!({ "type": "string" })));
    add(
        OWL_RATIONAL.to_owned(),
        Some(json!({ "type": "string", "pattern": "^[+\\-]?[0-9]+/[0-9]*[1-9][0-9]*$" })),
    );
    add(OWL_REAL.to_owned(), None);
    add(
        RDF_PLAIN_LITERAL.to_owned(),
        Some(json!({
            "type": "string",
            "pattern": "@(?:[a-zA-Z]{1,8}(?:-[a-zA-Z0-9]{1,8})*)?$"
        })),
    );
    add(RDF_LANG_STRING.to_owned(), None);
    add(RDF_DIR_LANG_STRING.to_owned(), None);
    alternatives.push(json!({
        "type": "object",
        "properties": {
            "@type": { "type": "string", "not": { "enum": judged } },
            "@value": {}
        },
        "required": ["@value", "@type"]
    }));
    json!({ "anyOf": alternatives })
}

/// A single value-vocabulary member: its compacted CURIE (the `enum` value id),
/// its identifier-safe symbol name (`x-enum-varnames`), and its doc string
/// (`x-enum-descriptions`, empty when the member carries neither `rdfs:comment`
/// nor `rdfs:label`).
struct VocabMember {
    /// The member's IRI, its projected `@id`.
    iri: String,
    curie: String,
    varname: String,
    description: String,
}

type ValueVocabDefinitions = BTreeMap<String, (String, Value)>;
type ValueVocabDerivation = (ValueVocabDefinitions, Vec<LossEntry>);

/// Derive the value-vocabulary enum `$defs`: `class IRI → (enum key, $def body)`.
///
/// Enumerates value-vocabulary classes (`?V rdf:type <marker>`) and each one's
/// named individuals (`?x rdf:type V`) over the ontology graph UNIONED with the
/// shapes graph, deterministically (sorted, de-duplicated). Returns the map plus
/// any recorded losses (empty vocabulary, blank-node member). Empty when
/// `projection` is `None`.
fn value_vocab_enum_defs(
    shapes: &Shapes,
    ns: &Namespaces,
    projection: Option<&ValueVocabProjection<'_>>,
) -> Result<ValueVocabDerivation, SchemaCompileError> {
    let mut out: BTreeMap<String, (String, Value)> = BTreeMap::new();
    let mut losses: Vec<LossEntry> = Vec::new();
    let Some(proj) = projection else {
        return Ok((out, losses));
    };

    let datasets: [&RdfDataset; 2] = [proj.ontology, shapes.shapes_dataset.as_ref()];
    let type_term = Term::NamedNode(NamedNode::from(rdf::TYPE));
    let marker_term = Term::NamedNode(NamedNode::from(proj.vocab.abstract_individual_type()));

    // Value-vocabulary classes = named subjects of `?V rdf:type <marker>`,
    // de-duplicated and sorted (BTreeSet) across both datasets.
    let mut class_iris: BTreeSet<String> = BTreeSet::new();
    for ds in datasets {
        for (subject, _pred, _obj) in native_quads(
            ds,
            None,
            Some(&type_term),
            Some(&marker_term),
            GraphFilter::AnyGraph,
        ) {
            if let Term::NamedNode(n) = subject {
                class_iris.insert(n.as_str().to_owned());
            }
        }
    }

    for class_iri in &class_iris {
        if !ns.is_known(class_iri) {
            return Err(SchemaCompileError::Namespace {
                iri: class_iri.clone(),
                reason: "value-vocabulary class has no declared namespace prefix for its enum definition key"
                    .to_owned(),
            });
        }
        let key = format!("{}Enum", local_name(class_iri));
        let (members, member_losses) = members_of(&datasets, class_iri, ns);
        losses.extend(member_losses);
        if members.is_empty() {
            losses.push(loss_entry(
                "value-vocabulary",
                LossTerm::Iri(class_iri.to_owned()),
                "no named individuals; emitting an empty enum",
            ));
        }
        out.insert(class_iri.clone(), (key, build_enum_def(&members)));
    }

    Ok((out, losses))
}

/// Map each predicate whose `rdfs:range` is a value-vocabulary class to that
/// class's `{Local}Enum` `$def` key, scanning the ontology graph UNIONED with the
/// shapes graph (range axioms commonly live shapes-side). Empty when the
/// projection is inactive or there are no value-vocabulary classes.
///
/// A single `(?P, rdfs:range, ?O)` scan per dataset is performed — O(1) queries
/// in the number of vocab classes, rather than one scan per class — filtering
/// each matched object against `vocab_enums` by IRI string. Multiple ranges are
/// retained in lexical class-IRI order because RDFS range axioms are
/// conjunctive; discarding all but one would weaken the ontology.
fn value_vocab_predicate_ranges(
    shapes: &Shapes,
    projection: Option<&ValueVocabProjection<'_>>,
    vocab_enums: &BTreeMap<String, (String, Value)>,
) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let Some(proj) = projection else {
        return BTreeMap::new();
    };
    if vocab_enums.is_empty() {
        return BTreeMap::new();
    }
    let datasets: [&RdfDataset; 2] = [proj.ontology, shapes.shapes_dataset.as_ref()];
    let range_term = Term::NamedNode(NamedNode::from(rdfs::RANGE));
    for ds in datasets {
        for (subject, _pred, object) in
            native_quads(ds, None, Some(&range_term), None, GraphFilter::AnyGraph)
        {
            let Term::NamedNode(p) = subject else {
                continue;
            };
            let Term::NamedNode(o) = &object else {
                continue;
            };
            let Some((class_iri, (enum_key, _def))) = vocab_enums.get_key_value(o.as_str()) else {
                continue;
            };
            out.entry(p.as_str().to_owned())
                .or_default()
                .insert(class_iri.clone(), enum_key.clone());
        }
    }
    out.into_iter()
        .map(|(predicate, ranges)| (predicate, ranges.into_values().collect()))
        .collect()
}

/// Enumerate the named individuals of `class_iri` (`?x rdf:type class_iri`) across
/// the datasets, as sorted, de-duplicated [`VocabMember`]s. Blank-node members are
/// dropped WITH a recorded loss (never silently). Members are ordered by CURIE.
fn members_of(
    datasets: &[&RdfDataset; 2],
    class_iri: &str,
    ns: &Namespaces,
) -> (Vec<VocabMember>, Vec<LossEntry>) {
    let type_term = Term::NamedNode(NamedNode::from(rdf::TYPE));
    let class_term = Term::NamedNode(NamedNode::from(class_iri));

    // De-duplicate member IRIs (sorted) and blank-node labels (sorted) across both
    // datasets before shaping, so the output is order-independent of scan order.
    let mut member_iris: BTreeSet<String> = BTreeSet::new();
    let mut blank_labels: BTreeSet<String> = BTreeSet::new();
    for ds in datasets {
        for (subject, _pred, _obj) in native_quads(
            *ds,
            None,
            Some(&type_term),
            Some(&class_term),
            GraphFilter::AnyGraph,
        ) {
            match subject {
                Term::NamedNode(n) => {
                    member_iris.insert(n.as_str().to_owned());
                }
                Term::BlankNode(label) => {
                    blank_labels.insert(label);
                }
                Term::Literal(_) | Term::Triple(_) => {}
            }
        }
    }

    let losses: Vec<LossEntry> = blank_labels
        .into_iter()
        .map(|label| {
            let mut entry = loss_entry(
                "value-vocabulary member",
                LossTerm::Iri(class_iri.to_owned()),
                "a blank-node individual cannot be an enum member; dropped",
            );
            entry.detail.push(purrdf_core::LossDetail::term(
                "individual",
                LossTerm::Blank { label, scope: None },
            ));
            entry
        })
        .collect();

    let mut members: Vec<VocabMember> = member_iris
        .iter()
        .map(|iri| VocabMember {
            iri: iri.clone(),
            curie: ns.compact_iri(iri),
            varname: local_name(iri).to_owned(),
            description: member_description(datasets, iri),
        })
        .collect();
    // Order by the `enum` value (CURIE); dedup identical CURIEs.
    members.sort_by(|a, b| a.curie.cmp(&b.curie));
    members.dedup_by(|a, b| a.curie == b.curie);
    (members, losses)
}

/// The doc string for a value-vocabulary member: the canonically-first
/// `rdfs:comment`, falling back to the canonically-first `rdfs:label`, else empty.
///
/// "Canonically first" = sort all candidate lexical values and take the smallest,
/// so selection is independent of dataset/interner iteration order (determinism).
fn member_description(datasets: &[&RdfDataset; 2], member_iri: &str) -> String {
    first_literal(datasets, member_iri, rdfs::COMMENT)
        .or_else(|| first_literal(datasets, member_iri, rdfs::LABEL))
        .unwrap_or_default()
}

/// The canonically-first (sorted-smallest) literal object of `(subject, predicate)`
/// across the datasets, or `None` when there is no literal value.
fn first_literal(
    datasets: &[&RdfDataset; 2],
    subject_iri: &str,
    predicate: &str,
) -> Option<String> {
    let subject = Term::NamedNode(NamedNode::from(subject_iri));
    let pred = Term::NamedNode(NamedNode::from(predicate));
    let mut min: Option<String> = None;
    for ds in datasets {
        for (_subject, _pred, obj) in native_quads(
            *ds,
            Some(&subject),
            Some(&pred),
            None,
            GraphFilter::AnyGraph,
        ) {
            if let Term::Literal(lit) = obj {
                let value = lit.value();
                if min.as_deref().is_none_or(|current| value < current) {
                    min = Some(value.to_owned());
                }
            }
        }
    }
    min
}

/// Build a value-vocabulary enum `$def`. The flat `enum` keyword is ALWAYS the
/// load-bearing form (mainstream codegen turns a JSON-Schema `enum` array into a
/// native enum type); member metadata rides the parallel `x-enum-varnames` /
/// `x-enum-descriptions` arrays, aligned index-for-index to the sorted `enum`.
fn build_enum_def(members: &[VocabMember]) -> Value {
    let enum_values: Vec<Value> = members.iter().map(|m| json!({ "@id": m.iri })).collect();
    let varnames: Vec<Value> = members
        .iter()
        .map(|m| Value::String(m.varname.clone()))
        .collect();

    let mut def = Map::new();
    def.insert("enum".to_owned(), Value::Array(enum_values));
    def.insert("x-enum-varnames".to_owned(), Value::Array(varnames));
    // Only emit descriptions when at least one member carries a doc, so a
    // metadata-free vocabulary stays a bare `enum` (no empty parallel array).
    if members.iter().any(|m| !m.description.is_empty()) {
        let descriptions: Vec<Value> = members
            .iter()
            .map(|m| Value::String(m.description.clone()))
            .collect();
        def.insert("x-enum-descriptions".to_owned(), Value::Array(descriptions));
    }
    def.insert(
        "$comment".to_owned(),
        Value::String("projection of an open value vocabulary (anchor, not a fence)".to_owned()),
    );
    crate::json_model::object(def)
}

/// Enforce that the value-vocabulary enum `$def` keys are collision-free
/// (build-time, fail-closed): no two value-vocabulary classes share a
/// `{Local}Enum` key (cross-namespace local-name twins), and no enum key clashes
/// with a class `$def` key.
fn validate_value_vocab_enum_keys(
    shapes: &Shapes,
    ns: &Namespaces,
    vocab_enums: &BTreeMap<String, (String, Value)>,
) -> Result<(), SchemaCompileError> {
    // The class `$def` keys (every active target class, explicit or implicit),
    // which enum keys must not clash with.
    let class_keys = target_definition_keys(shapes, ns)?;

    let mut key_to_class: BTreeMap<String, String> = BTreeMap::new();
    for (class_iri, (key, _def)) in vocab_enums {
        if let Some(first) = class_keys.get(key) {
            return Err(SchemaCompileError::DefinitionCollision {
                key: key.clone(),
                first: first.clone(),
                second: class_iri.clone(),
            });
        }
        insert_definition_key(&mut key_to_class, key.clone(), class_iri)?;
    }
    Ok(())
}

/// The class IRI a `Target::ImplicitClass` carries. [`Shapes::parse_targets`]
/// only ever constructs this variant when the shape id is itself a
/// `NamedNode` typed `rdfs:Class`, so the wrapped term is always a
/// `NamedNode` — anything else is a parser contract violation, not a
/// reachable runtime state, hence the hard panic rather than a fallback.
fn implicit_class_iri(t: &Term) -> &str {
    match t {
        Term::NamedNode(n) => n.as_str(),
        other => unreachable!(
            "Target::ImplicitClass always wraps the shape's own NamedNode id \
             (parser invariant); got {other:?}"
        ),
    }
}

/// A `(key_iri, def_key_source)` pair over the class-shaped targets of one
/// shape — `Target::Class` (an explicit `sh:targetClass`) and
/// `Target::ImplicitClass` (the shape node is itself `rdfs:Class`) both mint a
/// `$defs` entry keyed by [`Namespaces::def_key`], so every keying / collision
/// guard must walk both the same way.
fn class_def_target_iri(target: &Target) -> Option<&str> {
    match target {
        Target::Class(c) => Some(c.as_str()),
        Target::ImplicitClass(t) => Some(implicit_class_iri(t)),
        Target::SubjectsOf(_)
        | Target::ObjectsOf(_)
        | Target::Node(_)
        | Target::Sparql { .. }
        | Target::NodeExpression(_)
        | Target::Where(_) => None,
    }
}

/// The loss note of a structured (node-expression) `sh:targetNode`.
const NODE_EXPRESSION_TARGET_NOTE: &str = "A shape targeted via a node-expression sh:targetNode \
     selects the output nodes of that expression, not a class extension; it has no closed-world \
     JSON Schema $def and its constraints are not enforced by the emitted schema.";

/// The loss note of a node-expression `sh:deactivated`.
const NODE_EXPRESSION_DEACTIVATED_NOTE: &str = "A shape whose sh:deactivated is a node expression \
     is deactivated at the focus nodes where that expression produces true; a JSON Schema cannot \
     state a condition on the focus node, so the shape is projected as active.";

/// The shapes that own `node`, when `node` is the object of an `sh:sparql` or
/// `sh:expression` statement (a constraint node); `node` itself otherwise.
///
/// A constraint node's `sh:deactivated` deactivates the constraint of the shape that
/// declares it, so the loss is recorded against that shape, as for a shape's own value
/// and a reifier's, and not against the blank constraint node.
fn owning_shapes(data: &RdfDataset, node: Term) -> Vec<Term> {
    let owners: Vec<Term> = [crate::model::sh::SPARQL, crate::model::sh::EXPRESSION]
        .into_iter()
        .flat_map(|predicate| {
            let predicate = Term::NamedNode(NamedNode::from(predicate));
            native_quads(
                data,
                None,
                Some(&predicate),
                Some(&node),
                GraphFilter::AnyGraph,
            )
        })
        .map(|(owner, _, _)| owner)
        .collect();
    if owners.is_empty() {
        vec![node]
    } else {
        owners
    }
}

/// One loss per shape of `shapes` that has a `sh:deactivated` node expression (a
/// blank node), on the shape or a constraint of it, or on a reifier of one of its
/// statements, in subject order.
///
/// Every projection below reads a shape's deactivation as the constant
/// [`Shape::deactivated`], so a shape deactivated per focus node is projected as
/// active. The shapes graph is searched rather than the shape tree because the
/// expression is a property of the shape NODE, and the nodes reached through
/// `sh:node`, `sh:and` and `sh:property` are as much shapes as the top-level ones.
fn node_expression_deactivation_losses(shapes: &Shapes) -> Vec<LossEntry> {
    let data = &shapes.shapes_dataset;
    let predicate = Term::NamedNode(NamedNode::from(crate::model::sh::DEACTIVATED));
    let mut subjects: Vec<LossTerm> =
        native_quads(data, None, Some(&predicate), None, GraphFilter::AnyGraph)
            .into_iter()
            .filter(|(_, _, object)| matches!(object, Term::BlankNode(_)))
            .flat_map(|(subject, _, _)| owning_shapes(data, subject))
            .map(|subject| subject.to_loss_term())
            .collect();
    // The same value on a reifier annotates the statement it reifies: the shape that
    // is that statement's subject is the one projected as active.
    if let Some(deactivated) = data.term_id_by_iri(crate::model::sh::DEACTIVATED) {
        let mut reified: Vec<(::purrdf_rdf::TermId, ::purrdf_rdf::TermId)> = Vec::new();
        for quad in data.annotation_quads() {
            if quad.p == deactivated
                && matches!(data.resolve(quad.o), ::purrdf_rdf::TermRef::Blank { .. })
            {
                reified.push((quad.s, quad.o));
            }
        }
        for quad in data.reifier_quads() {
            if reified.iter().any(|(reifier, _)| *reifier == quad.s)
                && let ::purrdf_rdf::TermRef::Triple { s, .. } = data.resolve(quad.o)
            {
                subjects.push(crate::term::term_id_to_native(data, s).to_loss_term());
            }
        }
    }
    subjects.sort_unstable();
    subjects.dedup();
    subjects
        .iter()
        .map(|subject| {
            loss_entry(
                "sh:deactivated",
                subject.clone(),
                NODE_EXPRESSION_DEACTIVATED_NOTE,
            )
        })
        .collect()
}

/// The loss note of a `sh:targetWhere`.
const WHERE_TARGET_NOTE: &str = "A shape targeted via sh:targetWhere selects the nodes that \
     conform to another shape, not a class extension; it has no closed-world JSON Schema $def and \
     its constraints are not enforced by the emitted schema.";

/// The purrdf-reserved JSON-Schema `$def` keys: the built-in RDF-1.2 `Annotation`
/// reification definition and the generic `Node` reference definition. A caller
/// (ontology) class whose local name equals one of these is disambiguated to its
/// CURIE form by [`Namespaces::def_key`] so it can never clobber the reserved
/// definition; the collision-seed maps below are built from this SAME set so the
/// disambiguation set and the reserved set can never drift apart.
const RESERVED_DEF_KEYS: &[&str] = &["Annotation", "Node", LITERAL_DEF_KEY];

/// The initial `key → owner` map seeded with the purrdf-reserved keys
/// ([`RESERVED_DEF_KEYS`]), each owned by the sentinel "JSON Schema reserved
/// definition" so a user class colliding with one is reported against a stable name.
fn reserved_key_seed() -> BTreeMap<String, String> {
    RESERVED_DEF_KEYS
        .iter()
        .map(|k| {
            (
                (*k).to_owned(),
                "JSON Schema reserved definition".to_owned(),
            )
        })
        .collect()
}

/// Enforce the keying precondition: every active `sh:targetClass` /
/// implicit-class target is in a DECLARED namespace (so [`Namespaces::def_key`]
/// yields a stable `$defs` key and [`node_def`] can rebuild its `@type` const)
/// and those keys are collision-free. Returns the public typed compilation
/// error so ontology-aware callers never cross a panic boundary.
fn validate_target_class_keys(shapes: &Shapes, ns: &Namespaces) -> Result<(), SchemaCompileError> {
    target_definition_keys(shapes, ns).map(drop)
}

fn target_definition_keys(
    shapes: &Shapes,
    ns: &Namespaces,
) -> Result<BTreeMap<String, String>, SchemaCompileError> {
    let mut key_to_iri = reserved_key_seed();
    for shape in &shapes.node_shapes {
        if shape.deactivated {
            continue;
        }
        for target in &shape.targets {
            if let Some(iri) = class_def_target_iri(target) {
                if !ns.is_known(iri) {
                    return Err(SchemaCompileError::Namespace {
                        iri: iri.to_owned(),
                        reason: "target class has no declared namespace prefix for its discriminator and definition key"
                            .to_owned(),
                    });
                }
                insert_definition_key(&mut key_to_iri, ns.def_key(iri), iri)?;
            }
        }
    }
    Ok(key_to_iri)
}

// ── Root envelope ────────────────────────────────────────────────────────────

/// Build the top-level JSON Schema envelope.
///
/// Every instance node — whether a `@graph` member or a bare single-node root —
/// is validated by the single `#/$defs/Node` schema, which discriminates on
/// `@type` (closed-world enforcement).
fn root_schema(ns: &Namespaces) -> Value {
    let node_ref = json!({ "$ref": "#/$defs/Node" });

    // The @graph envelope object: every member is a discriminated Node. The
    // envelope branch REQUIRES `@graph`, so a bare single-node document cannot
    // slip through this permissive branch and escape `Node` discrimination — a
    // bare node must satisfy the `node_ref` branch of the root `anyOf` instead
    // (closed-world: a bare incomplete node is rejected).
    let graph_envelope = json!({
        "type": "object",
        "required": ["@graph"],
        "properties": {
            "@context": true,
            "@graph": {
                "type": "array",
                "items": node_ref
            }
        }
    });

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": instance_schema_id(ns),
        "title": "PURRDF instance schema (SHACL-derived, closed-world)",
        "$defs": {},
        "type": "object",
        "anyOf": [graph_envelope, node_ref],
        "properties": {
            "@context": true,
            "@graph": {
                "type": "array",
                "items": node_ref
            }
        }
    })
}

/// The `@type`-discriminated match for a single class CURIE: a node whose
/// `@type` is (or contains) `curie`, either as a bare string or an array member.
///
/// This is the SOLE source of the identity model. `node_def` uses it as the
/// `if` of each positive per-class conditional, and the `sh:not` negation
/// (`compile_negand`) negates it (`{"not": type_discriminator(..)}`), so a
/// negation rejects EXACTLY the nodes the positive path would type-match — the
/// two can never drift.
fn type_discriminator(curie: &str) -> Value {
    json!({
        "required": ["@type"],
        "properties": {
            "@type": {
                "anyOf": [
                    { "const": curie },
                    { "type": "array", "contains": { "const": curie } }
                ]
            }
        }
    })
}

/// Build the `@type`-discriminated `Node` schema.
///
/// A node carries `@id`/`@type`/`@annotation` permissively, then an `allOf` of
/// per-class conditionals (sorted by class name for determinism). Each entry
/// reads: *if* `@type` includes the class CURIE — `<primary>:<Class>` for a
/// primary-namespace class, or the full `prefix:<Class>` for any other declared
/// namespace (e.g. `logic:FormalizationCandidate`) — as a bare string OR an
/// array member, *then* the node MUST satisfy that class's `#/$defs` body.
///
/// Closed-world semantics:
/// * An instance typed `<primary>:Foo` that is MISSING a required property
///   triggers Foo's `then` (`#/$defs/Foo`), fails Foo's `required`, and is
///   REJECTED.
/// * A node typed only by a class without a definition matches no `if`.
///   No conditional constraint applies to it.
fn node_def(class_names: &[String], ns: &Namespaces) -> Value {
    // class_names arrives sorted (BTree-ordered defs iter); keep it explicit so
    // the conditional list is deterministic regardless of caller.
    let mut sorted: Vec<&String> = class_names.iter().collect();
    sorted.sort();

    let conditionals: Vec<Value> = sorted
        .iter()
        .map(|name| {
            // A `$defs` key carrying a `:` is already a CURIE (a non-primary
            // class, e.g. `logic:FormalizationCandidate`); a colon-free key is a
            // bare primary local name and takes the primary prefix. Either way
            // the `@type` const matches the compact IRI an instance node carries.
            let type_const = if name.contains(':') {
                (*name).clone()
            } else {
                format!("{}:{name}", ns.primary_prefix)
            };
            json!({
                "if": type_discriminator(&type_const),
                "then": { "$ref": format!("#/$defs/{name}") }
            })
        })
        .collect();

    json!({
        "type": "object",
        "title": "A single discriminated PURRDF instance node",
        "description": format!(
            "Validated by @type: a node typed {}:Foo MUST satisfy #/$defs/Foo (closed-world). Nodes typed only by unmodeled classes are permissively allowed.",
            ns.primary_prefix
        ),
        "properties": {
            "@id": { "type": "string" },
            "@type": {
                "anyOf": [
                    { "type": "string" },
                    { "type": "array", "items": { "type": "string" } }
                ]
            },
            "@annotation": { "$ref": "#/$defs/Annotation" }
        },
        "allOf": conditionals
    })
}

/// The OpenAPI 3.1 document embedding the same `$defs` as `components/schemas`.
fn openapi_definitions(
    mut defs: Map<String, Value>,
) -> Result<Map<String, Value>, SchemaCompileError> {
    let mut resident = purrdf_lex::allocation::Resident;
    let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
    rewrite_openapi_references(defs.values_mut(), &mut memory).map_err(|error| {
        SchemaCompileError::Materialization(crate::PreparationRefusal::Storage(error).into())
    })?;
    Ok(defs)
}

fn rewrite_openapi_references<'a, S: purrdf_lex::allocation::Admission + ?Sized>(
    roots: impl IntoIterator<Item = &'a mut Value>,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<(), purrdf_lex::allocation::StorageError> {
    memory.scope(|memory| {
        let mut pending = purrdf_lex::walk::WorkList::<_, 16>::new();
        for root in roots {
            pending.try_push_admitted(root, memory)?;
        }
        while let Some(schema) = pending.pop() {
            let Value::Object(object) = schema else {
                continue;
            };
            for (keyword, value) in object.iter_mut() {
                if keyword == "$ref" {
                    if let Value::String(reference) = value
                        && let Some(suffix) = reference.strip_prefix("#/$defs/")
                    {
                        let mut replacement = memory.string("#/components/schemas/")?;
                        memory.push_str(&mut replacement, suffix)?;
                        *reference = replacement;
                    }
                } else if crate::schema_catalog::schema_map_keywords().contains(&keyword.as_str()) {
                    if let Value::Object(children) = value {
                        for child in children.values_mut() {
                            pending.try_push_admitted(child, memory)?;
                        }
                    }
                } else if crate::schema_catalog::schema_array_keywords().contains(&keyword.as_str())
                {
                    if let Value::Array(children) = value {
                        for child in children {
                            pending.try_push_admitted(child, memory)?;
                        }
                    }
                } else if crate::schema_catalog::schema_single_keywords()
                    .contains(&keyword.as_str())
                {
                    pending.try_push_admitted(value, memory)?;
                }
            }
        }
        pending.release_admitted(memory)
    })
}

fn openapi_doc(defs: Map<String, Value>) -> Result<Value, SchemaCompileError> {
    let defs = openapi_definitions(defs)?;
    let mut document = json!({
        "openapi": "3.1.0",
        "info": {
            "title": "PURRDF",
            "version": crate::VERSION
        },
        "paths": {
            "/entities/{id}": {
                "get": {
                    "summary": "Fetch a single PURRDF entity by id",
                    "parameters": [{
                        "name": "id",
                        "in": "path",
                        "required": true,
                        "schema": { "type": "string" }
                    }],
                    "responses": {
                        "200": {
                            "description": "The requested entity as a JSON-LD node.",
                            "content": {
                                "application/ld+json": {
                                    "schema": { "type": "object" }
                                }
                            }
                        }
                    }
                }
            }
        },
        "components": { "schemas": {} }
    });
    // json! borrows expression values through ToJson; install the catalog
    // directly so it is moved, rather than cloned by that conversion.
    document["components"]["schemas"] = crate::json_model::object(defs);
    Ok(document)
}

// ── The `@annotation` fragment (statement metadata) ─────────────────────

/// The shared `$defs/Annotation` object schema: free-form statement metadata.
///
/// Permissive by design: statement metadata may carry any RDF value — node refs
/// (`{"@id":..}`), scalars, or typed literals (`{"@value":..,"@type":..}`).
fn annotation_def() -> Value {
    json!({
        "type": "object",
        "title": "RDF-1.2 statement metadata (reifier annotation)",
        "description": "Free-form metadata about an asserted triple (e.g. meta:accordingTo, meta:confidence, meta:assertedAt). Permissive.",
        "additionalProperties": {
            "anyOf": [
                { "type": "string" },
                { "type": "number" },
                { "type": "boolean" },
                node_ref_schema(),
                typed_literal_schema()
            ]
        }
    })
}

/// The JSON-LD node-reference value schema: `{"@id": "<string>"}`.
fn node_ref_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "@id": { "type": "string" } },
        "required": ["@id"]
    })
}

/// The JSON-LD typed-literal value schema: `{"@value":.., "@type":..}`.
fn typed_literal_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "@value": {},
            "@type": { "type": "string" }
        },
        "required": ["@value"]
    })
}

mod shape_body;
pub(crate) use shape_body::{
    BareIntegerBounds, constraint_bare_integer_bounds, expected_typed_bound_rejections,
    is_numeric_range_bound, property_excludes_xml, range_bound_comment, range_bound_rejections,
    typed_rejection_reaches,
};
use shape_body::{
    any_list_schema, compile_member_schema, compile_member_schema_body, compile_object_schema,
    compile_property, constraint_term, datatype_value_schema, rejects_arrays, term_enum_value,
};

// ── Serialization ────────────────────────────────────────────────────────────

/// Pretty-print a JSON value with 2-space indent + a single trailing newline.
///
/// Every object is built with its members in name order
/// ([`crate::json_model`]) and arrays were sorted at build time, so the
/// output is byte-stable run-to-run. UTF-8, LF only.
fn to_pretty(value: &Value) -> String {
    let mut s = crate::json_model::write_pretty(value);
    s.push('\n');
    s
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
