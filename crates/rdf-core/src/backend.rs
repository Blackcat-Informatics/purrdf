// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Narrow purrdf backend traits (P2d).
//!
//! These are the dependency-inversion seams that remain after `DatasetView`
//! and `DatasetMut`: term
//! interning, parser ingress, SPARQL execution, and serializer egress. They live in
//! `purrdf-core` so consumers can depend on the contract without depending on
//! an engine. Concrete adapters live in the sibling `purrdf` crate.

use std::io::Write;
use std::sync::Arc;

use purrdf_events::RdfEventSink;

use crate::{
    BlankScope, RdfDataset, RdfDatasetBuilder, RdfDiagnostic, RdfLiteral, TermId, TermValue,
};
use purrdf_lex::allocation::{Memory, Resident, StorageError};

/// Term interning seam: dataset-independent values enter a concrete term table.
///
/// `TermId` remains local to the implementer's dataset/builder (C0.8). Callers
/// that cross dataset boundaries must carry [`TermValue`]s and re-intern them
/// here, rather than persisting ids.
pub trait TermFactory {
    /// Intern a complete dataset-independent term value.
    /// # Errors
    /// Returns the original term-table capacity or physical storage refusal.
    fn intern_value(&mut self, value: &TermValue) -> Result<TermId, StorageError>;

    /// Intern an IRI term.
    /// # Errors
    /// Returns the original term-table capacity or physical storage refusal.
    fn intern_iri_value(&mut self, iri: &str) -> Result<TermId, StorageError>;

    /// Intern a blank node identified by `(label, scope)`.
    /// # Errors
    /// Returns the original term-table capacity or physical storage refusal.
    fn intern_blank_value(
        &mut self,
        label: &str,
        scope: BlankScope,
    ) -> Result<TermId, StorageError>;

    /// Intern a literal term.
    /// # Errors
    /// Returns the original term-table capacity or physical storage refusal.
    fn intern_literal_value(&mut self, literal: RdfLiteral) -> Result<TermId, StorageError>;

    /// Intern an RDF 1.2 quoted-triple term from already-interned component ids.
    /// # Errors
    /// Returns the original term-table capacity or physical storage refusal.
    fn intern_triple_value(
        &mut self,
        s: TermId,
        p: TermId,
        o: TermId,
    ) -> Result<TermId, StorageError>;
}

impl TermFactory for RdfDatasetBuilder {
    fn intern_value(&mut self, value: &TermValue) -> Result<TermId, StorageError> {
        let mut resident = Resident;
        let bytes = self.interner_buffer_bytes()?;
        self.intern_value_with_memory(value, &mut Memory::resume(&mut resident, bytes))
    }

    fn intern_iri_value(&mut self, iri: &str) -> Result<TermId, StorageError> {
        self.intern_iri(iri)
    }

    fn intern_blank_value(
        &mut self,
        label: &str,
        scope: BlankScope,
    ) -> Result<TermId, StorageError> {
        self.intern_blank(label, scope)
    }

    fn intern_literal_value(&mut self, literal: RdfLiteral) -> Result<TermId, StorageError> {
        self.intern_literal(literal)
    }

    fn intern_triple_value(
        &mut self,
        s: TermId,
        p: TermId,
        o: TermId,
    ) -> Result<TermId, StorageError> {
        self.intern_triple(s, p, o)
    }
}

/// RDF parser request. Formats are named by media type or local format id at the
/// contract boundary so the core trait does not leak an engine-specific enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RdfParseRequest<'a> {
    /// The raw RDF bytes to parse.
    pub bytes: &'a [u8],
    /// The format's media type (or local format id).
    pub media_type: &'a str,
    /// The base IRI for resolving relative IRIs, when any.
    pub base_iri: Option<&'a str>,
    /// A display name for the source (e.g. a file path) used in diagnostics.
    pub source_name: Option<&'a str>,
}

/// Parser ingress seam: drive RDF bytes into any event sink.
pub trait RdfParserBackend {
    /// Parses the request's bytes and delivers the resulting events into
    /// `sink`.
    ///
    /// # Errors
    ///
    /// Returns the first fatal parse diagnostic; events delivered before the
    /// failure may already have reached the sink.
    fn parse_into<S: RdfEventSink + ?Sized>(
        &self,
        request: RdfParseRequest<'_>,
        sink: &mut S,
    ) -> Result<(), RdfDiagnostic>;
}

/// SPARQL operation request.
///
/// `substitutions` carries variable **pre-bindings**:
/// each `(name, value)` pre-binds the query variable `name` to `value` before
/// evaluation, as if the `WHERE` had been joined with a single-row
/// `VALUES { ?name value }`. It is used by SHACL-AF to inject the focus
/// node as `$this`. A slice (rather than a `Vec`) keeps the request `Copy` and
/// borrow-only; the empty slice (`&[]`) is "no pre-binding". `value` is a
/// [`TermValue`], so a blank-node focus node is representable (unlike a `VALUES`
/// cell), and the substitution propagates into `OPTIONAL`/`MINUS`/`EXISTS`/
/// sub-queries while keeping the variable projectable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SparqlRequest<'a> {
    /// The SPARQL query or update text.
    pub query: &'a str,
    /// The base IRI for resolving relative IRIs in the query, when any.
    pub base_iri: Option<&'a str>,
    /// Variable pre-bindings (`(name, value)` pairs); `&[]` means none.
    pub substitutions: &'a [(String, TermValue)],
}

/// One solution of a [`SparqlResult::Solutions`] sequence: the binding for each
/// projected variable, in projection order (`None` = unbound).
pub type SolutionRow = Vec<Option<TermValue>>;

/// Immutable frozen dataset ownership shared by resident and native results.
/// A native dataset retains its original storage admission through every clone;
/// borrowed access never exposes a lease-free shared pointer.
#[derive(Debug, Clone)]
pub struct DatasetHandle(DatasetHandleStorage);

#[derive(Debug, Clone)]
enum DatasetHandleStorage {
    Caller(Arc<RdfDataset>),
    Native(purrdf_lex::allocation::SharedOwned<RdfDataset>),
}

impl From<Arc<RdfDataset>> for DatasetHandle {
    fn from(value: Arc<RdfDataset>) -> Self {
        Self(DatasetHandleStorage::Caller(value))
    }
}

impl DatasetHandle {
    /// Exact native control layout for the original admission owner.
    #[must_use]
    pub const fn allocation_layout<O>() -> std::alloc::Layout {
        purrdf_lex::allocation::SharedOwned::<RdfDataset>::allocation_layout::<O>()
    }

    /// Publish a frozen dataset and its already admitted original storage owner.
    ///
    /// # Errors
    /// Returns actual allocator refusal, destroying dataset before its owner.
    pub fn try_from_admitted<O: Send + Sync + 'static>(
        value: RdfDataset,
        owner: O,
    ) -> Result<Self, purrdf_lex::allocation::SharedAllocError> {
        purrdf_lex::allocation::SharedOwned::try_from_admitted(value, owner)
            .map(|value| Self(DatasetHandleStorage::Native(value)))
    }

    /// Whether this allocation already retains its original native admission.
    #[must_use]
    pub const fn retains_admission(&self) -> bool {
        matches!(self.0, DatasetHandleStorage::Native(_))
    }
}

impl std::ops::Deref for DatasetHandle {
    type Target = RdfDataset;
    fn deref(&self) -> &Self::Target {
        match &self.0 {
            DatasetHandleStorage::Caller(value) => value,
            DatasetHandleStorage::Native(value) => value,
        }
    }
}
impl AsRef<RdfDataset> for DatasetHandle {
    fn as_ref(&self) -> &RdfDataset {
        self
    }
}

/// Materialized SPARQL result model independent of any concrete query engine.
#[derive(Debug, Clone)]
pub enum SparqlResult {
    /// A SELECT solution sequence.
    Solutions {
        /// The projected variable names, in projection order.
        variables: Vec<String>,
        /// One row per solution; each cell is the binding for the variable at
        /// the same position in `variables` (`None` = unbound).
        rows: Vec<Vec<Option<TermValue>>>,
        /// Auxiliary quads invented during evaluation by value-constructing builtins
        /// (`purrdf:listSlice`/`purrdf:listConcat` mint fresh `rdf:List` cells). Empty for
        /// an ordinary SELECT. Carried so an in-process consumer can dereference a list
        /// head returned in a solution cell; W3C tabular result formats ignore it.
        aux: DatasetHandle,
    },
    /// A CONSTRUCT/DESCRIBE result, materialized as a frozen dataset.
    Graph(DatasetHandle),
    /// An ASK result.
    Boolean(bool),
}

impl purrdf_hash::error::StructuredError for SparqlResult {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        use purrdf_hash::error::{ErrorValue, visit_list};
        match self {
            Self::Solutions {
                variables,
                rows,
                aux,
            } => {
                visitor.variant("sparql-solutions");
                visit_list(
                    visitor,
                    Some("variables"),
                    variables.iter().map(|name| ErrorValue::Text(name)),
                );
                visitor.begin_list(Some("rows"), rows.len());
                for row in rows {
                    visit_list(
                        visitor,
                        None,
                        row.iter().map(|cell| {
                            cell.as_ref()
                                .map_or(ErrorValue::Absent, |value| ErrorValue::Term(value))
                        }),
                    );
                }
                visitor.end_list();
                visitor.value(Some("aux"), ErrorValue::Record(aux.as_ref()));
            }
            Self::Graph(graph) => {
                visitor.variant("sparql-graph");
                visitor.value(Some("graph"), ErrorValue::Record(graph.as_ref()));
            }
            Self::Boolean(value) => {
                visitor.variant("sparql-boolean");
                visitor.value(Some("value"), ErrorValue::Boolean(*value));
            }
        }
    }
}

impl SparqlResult {
    /// The query form this result answers, as the lowercase SPARQL keyword the result
    /// formats record it under: `select` for a solution sequence, `ask` for a boolean,
    /// `construct` for a graph (a DESCRIBE graph included, since it has the same shape).
    ///
    /// The one mapping from a result's shape to its query form: the SPARQL Results
    /// serializers' `queryForm` discriminator and every diagnostic that names a result's
    /// kind read it here.
    #[must_use]
    pub const fn query_form(&self) -> &'static str {
        match self {
            Self::Solutions { .. } => "select",
            Self::Boolean(_) => "ask",
            Self::Graph(_) => "construct",
        }
    }

    /// The projected variables and the rows of a solution sequence, or `None` for a
    /// graph or boolean result.
    #[must_use]
    pub fn solutions(&self) -> Option<(&[String], &[SolutionRow])> {
        match self {
            Self::Solutions {
                variables, rows, ..
            } => Some((variables, rows)),
            Self::Graph(_) | Self::Boolean(_) => None,
        }
    }

    /// The projected variables and the rows of a solution sequence, taken out of the
    /// result; any other result is handed back unchanged.
    ///
    /// # Errors
    ///
    /// Returns `self` when it is a graph or boolean result.
    pub fn into_solutions(self) -> Result<(Vec<String>, Vec<SolutionRow>), Self> {
        match self {
            Self::Solutions {
                variables, rows, ..
            } => Ok((variables, rows)),
            other @ (Self::Graph(_) | Self::Boolean(_)) => Err(other),
        }
    }
}

/// SPARQL query/update seam. The dataset type is associated so a store-backed
/// engine can operate on its store while a future native engine can operate on the
/// IR/native query store.
pub trait SparqlEngine {
    /// The dataset representation this engine evaluates against.
    type Dataset;

    /// Evaluates a SPARQL query against the dataset.
    ///
    /// # Errors
    ///
    /// Returns a diagnostic when the query fails to parse or evaluate.
    fn query(
        &self,
        dataset: &Self::Dataset,
        request: SparqlRequest<'_>,
    ) -> Result<SparqlResult, RdfDiagnostic>;

    /// Applies a SPARQL update to the dataset in place.
    ///
    /// # Errors
    ///
    /// Returns a diagnostic when the update fails to parse or apply.
    fn update(
        &self,
        dataset: &mut Self::Dataset,
        request: SparqlRequest<'_>,
    ) -> Result<(), RdfDiagnostic>;
}

/// Which graph(s) a serializer should emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerializeGraph<'a> {
    /// The whole dataset (default graph plus every named graph).
    Dataset,
    /// The default graph only.
    DefaultGraph,
    /// One named graph, by its graph-name term value.
    Named(&'a TermValue),
}

/// RDF serializer request. Formats are media types/local ids for the same reason
/// as [`RdfParseRequest`]: the core trait must not expose an engine-specific enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RdfSerializeRequest<'a> {
    /// The output format's media type (or local format id).
    pub media_type: &'a str,
    /// Which graph(s) to emit.
    pub graph: SerializeGraph<'a>,
    /// The base IRI the serializer may abbreviate against, when any.
    pub base_iri: Option<&'a str>,
}

/// Serializer egress seam over the frozen IR.
pub trait RdfSerializer {
    /// Serializes the requested graph(s) of a frozen dataset to `output`.
    ///
    /// # Errors
    ///
    /// Returns a diagnostic when the format is unsupported, the dataset cannot
    /// be represented in it, or writing to `output` fails.
    fn serialize<W: Write>(
        &self,
        dataset: &RdfDataset,
        request: RdfSerializeRequest<'_>,
        output: W,
    ) -> Result<(), RdfDiagnostic>;
}

impl purrdf_hash::error::StructuredError for DatasetHandle {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        use purrdf_hash::error::ErrorValue;
        visitor.variant("dataset-handle");
        visitor.value(
            Some("ownership"),
            ErrorValue::Code(match &self.0 {
                DatasetHandleStorage::Caller(_) => "caller",
                DatasetHandleStorage::Native(_) => "native",
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RdfTextDirection;
    use crate::TermBox;

    fn iri(value: &str) -> TermValue {
        TermValue::Iri(value.to_owned())
    }

    #[test]
    fn each_result_shape_names_its_query_form() {
        let empty = || RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let solutions = SparqlResult::Solutions {
            variables: Vec::new(),
            rows: Vec::new(),
            aux: empty().into(),
        };
        assert_eq!(solutions.query_form(), "select");
        assert_eq!(SparqlResult::Boolean(true).query_form(), "ask");
        assert_eq!(
            SparqlResult::Graph(empty().into()).query_form(),
            "construct"
        );
    }

    #[test]
    fn term_factory_interns_all_value_variants() {
        let s = iri("https://example.org/s");
        let p = iri("https://example.org/p");
        let o = iri("https://example.org/o");
        let blank = TermValue::Blank {
            label: "b0".to_owned(),
            scope: BlankScope(7),
        };
        let typed = TermValue::Literal {
            lexical_form: "1".to_owned(),
            datatype: "http://www.w3.org/2001/XMLSchema#integer".to_owned(),
            language: None,
            direction: None,
        };
        let directional = TermValue::Literal {
            lexical_form: "مرحبا".to_owned(),
            datatype: "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString".to_owned(),
            language: Some("ar".to_owned()),
            direction: Some(RdfTextDirection::Rtl),
        };
        let triple = TermValue::Triple {
            s: TermBox::new(s.clone()),
            p: TermBox::new(p.clone()),
            o: TermBox::new(o),
        };

        let mut builder = RdfDatasetBuilder::new();
        let s_id = builder.intern_value(&s).unwrap();
        let p_id = builder.intern_value(&p).unwrap();
        let triple_id = builder.intern_value(&triple).unwrap();
        let blank_id = builder.intern_value(&blank).unwrap();
        let typed_id = builder.intern_value(&typed).unwrap();
        let directional_id = builder.intern_value(&directional).unwrap();
        builder
            .push_quad(s_id, p_id, triple_id, Some(blank_id))
            .unwrap();
        builder.push_quad(s_id, p_id, typed_id, None).unwrap();
        builder.push_quad(s_id, p_id, directional_id, None).unwrap();

        let dataset = builder.freeze().expect("term factory output is valid");
        assert_eq!(dataset.term_id_by_value(&s), Some(s_id));
        assert_eq!(dataset.term_id_by_value(&p), Some(p_id));
        assert_eq!(dataset.term_id_by_value(&triple), Some(triple_id));
        assert_eq!(dataset.term_id_by_value(&blank), Some(blank_id));
        assert_eq!(dataset.term_id_by_value(&typed), Some(typed_id));
        assert_eq!(dataset.term_id_by_value(&directional), Some(directional_id));
    }
}

#[cfg(test)]
mod term_walk_tests {
    //! The value-interning seam against its recursive reference, and at a hundred
    //! thousand levels on a 128 KiB thread.

    use super::TermFactory;
    use crate::term_fixture::TermShape;
    use crate::{RdfDatasetBuilder, TermId, TermValue};

    fn reference(builder: &mut RdfDatasetBuilder, value: &TermValue) -> TermId {
        match value {
            TermValue::Triple { s, p, o } => {
                let s = reference(builder, s);
                let p = reference(builder, p);
                let o = reference(builder, o);
                builder.intern_triple_value(s, p, o).unwrap()
            }
            leaf => builder.intern_value(leaf).unwrap(),
        }
    }

    /// Every generated value interns into a fresh builder as the recursive reference
    /// interns it: the same id, and the same next id after it.
    #[test]
    fn interning_agrees_with_its_recursive_reference_on_generated_values() {
        for seed in 0..400_u64 {
            let mut state = seed;
            let mut budget = 8;
            let value = crate::term_fixture::term_value(
                &mut state,
                purrdf_testkit::rng::splitmix64_next,
                &mut budget,
                TermShape::Any,
            );
            let (mut found, mut expected) = (RdfDatasetBuilder::new(), RdfDatasetBuilder::new());
            assert_eq!(
                found.intern_value(&value).unwrap(),
                reference(&mut expected, &value),
                "seed {seed}"
            );
            let sentinel = "http://example.org/sentinel";
            assert_eq!(
                found.intern_iri(sentinel).unwrap(),
                expected.intern_iri(sentinel).unwrap(),
                "seed {seed}"
            );
        }
    }

    /// A value a hundred thousand triple terms deep interns on a thread whose whole stack
    /// is 128 KiB.
    #[test]
    fn a_hundred_thousand_level_value_interns_on_a_128_kib_thread() {
        const LEVELS: usize = 100_000;
        purrdf_stack::on_stack(128 * 1024, || {
            let value = crate::term_fixture::triple_chain(LEVELS);
            let mut builder = RdfDatasetBuilder::new();
            assert_eq!(builder.intern_value(&value).unwrap().index(), LEVELS + 2);
        })
        .expect("the thread starts");
    }
}
