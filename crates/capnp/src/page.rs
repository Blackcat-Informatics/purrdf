// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_core::ir::QuadIds;

use crate::import::add;
use crate::page_completion::read_completion;
use crate::read::{reference, text};
use crate::{Dimension, Error, Flat, Limits, PageCompletion, Position, WireRef, bounded};
use crate::{VERSION, rdf_capnp, results_capnp as wire};

/// Which logical graph owns a result record. This is independent of its
/// default or named RDF graph and independent of its physical record kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Membership {
    /// Part of the query's ordinary graph result.
    Primary,
    /// Auxiliary graph data supplied by the source.
    Auxiliary,
}

/// One graph record in a single source's term namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphKind<Id> {
    /// Asserted statement.
    Asserted(QuadIds<Id>),
    /// A resource reifies a triple term without asserting its components.
    Reifier {
        /// Resource naming the reifier.
        resource: Id,
        /// Reified triple term.
        target: Id,
        /// Named graph, or the default graph when absent.
        graph: Option<Id>,
    },
    /// Annotation statement, distinct from an ordinary assertion.
    Annotation(QuadIds<Id>),
    /// Declaration of a named graph, including an empty one.
    NamedGraph(Id),
}

/// The membership and RDF layer of a graph record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphItem<Id> {
    /// Logical result membership.
    pub membership: Membership,
    /// Physical graph record kind.
    pub kind: GraphKind<Id>,
}

/// A borrowed typed result, still backed by the caller's message.
#[derive(Clone, Copy, Debug)]
pub enum PagePayload<'message> {
    /// Projected columns and ordered solution rows.
    Select(Solutions<'message>),
    /// An ASK answer, including false, or no answer when the producer has none.
    Ask(Option<bool>),
    /// The ordered graph records in this page.
    Graph(GraphRows<'message>),
}

/// A result page that owns no terms or rows beyond the message's lifetime.
#[derive(Clone, Copy, Debug)]
pub struct Page<'message> {
    ordinal: u64,
    terms: Flat<'message>,
    completion: PageCompletion<'message>,
    payload: PagePayload<'message>,
}

impl<'message> Page<'message> {
    /// Borrow a generated result reader. Apply the transport options before
    /// obtaining the reader. This checks shape and aggregate record bounds.
    ///
    /// # Errors
    /// Refuses unrecognized versions, missing page fields, malformed pointers,
    /// wrong solution widths and excess records or header bytes. Individual
    /// term and record references are checked when accessed.
    pub fn from_reader(
        reader: wire::page::Reader<'message>,
        limits: Limits,
    ) -> Result<Self, Error> {
        let version = reader.get_version();
        if version != VERSION {
            return Err(Error::Version(version));
        }
        let terms = Flat {
            terms: reader.get_terms()?,
            limits,
        };
        let completion = read_completion(reader.get_completion()?, limits)?;
        let count = terms.len() as usize;
        bounded(Dimension::Nodes, count, limits.nodes)?;
        if completion.withheld() && count != 0 {
            return Err(Error::ResultShape("withheld result contains terms"));
        }
        let payload = match reader.which()? {
            wire::page::Which::Unset(()) => return Err(Error::Missing("result payload")),
            wire::page::Which::Select(select) => PagePayload::Select(Solutions::open(
                select?,
                terms.len(),
                count,
                completion,
                limits,
            )?),
            wire::page::Which::Ask(ask) => {
                bounded(Dimension::Nodes, 1, limits.nodes)?;
                if count != 0 {
                    return Err(Error::ResultShape("ASK contains term rows"));
                }
                let value = match ask?.which()? {
                    wire::ask::Which::Unset(()) => {
                        return Err(Error::Missing("ASK value presence"));
                    }
                    wire::ask::Which::Value(value) => Some(value),
                    wire::ask::Which::Absent(()) => None,
                };
                validate_ask(value, completion)?;
                PagePayload::Ask(value)
            }
            wire::page::Which::Graph(graph) => {
                let rows = GraphRows {
                    rows: graph?,
                    terms: terms.len(),
                    auxiliary_only: false,
                };
                bounded(
                    Dimension::Nodes,
                    add(count, rows.len() as usize)?,
                    limits.nodes,
                )?;
                if completion.withheld() && !rows.is_empty() {
                    return Err(Error::ResultShape("withheld graph has records"));
                }
                PagePayload::Graph(rows)
            }
        };
        Ok(Self {
            ordinal: reader.get_ordinal(),
            terms,
            completion,
            payload,
        })
    }

    /// The caller's transport ordering coordinate, not a source certificate.
    #[must_use]
    pub const fn ordinal(self) -> u64 {
        self.ordinal
    }

    /// The source's completion evidence for the sequence at this page.
    #[must_use]
    pub const fn completion(self) -> PageCompletion<'message> {
        self.completion
    }

    /// Borrow the term namespace common to this page's records.
    #[must_use]
    pub const fn terms(self) -> Flat<'message> {
        self.terms
    }

    /// The result form and its borrowed payload.
    #[must_use]
    pub const fn payload(self) -> PagePayload<'message> {
        self.payload
    }
}

/// A borrowed SELECT sequence. Its projected names and rows retain their order.
#[derive(Clone, Copy, Debug)]
pub struct Solutions<'message> {
    variables: capnp::text_list::Reader<'message>,
    rows: capnp::struct_list::Reader<'message, wire::solution::Owned>,
    auxiliary: GraphRows<'message>,
    limits: Limits,
}

impl<'message> Solutions<'message> {
    fn open(
        reader: wire::solutions::Reader<'message>,
        terms: u32,
        base: usize,
        completion: PageCompletion<'message>,
        limits: Limits,
    ) -> Result<Self, Error> {
        let variables = reader.get_variables()?;
        let rows = reader.get_rows()?;
        let auxiliary = GraphRows {
            rows: reader.get_auxiliary()?,
            terms,
            auxiliary_only: true,
        };
        if completion.withheld() && (!rows.is_empty() || !auxiliary.is_empty()) {
            return Err(Error::ResultShape("withheld SELECT has records"));
        }
        let cells = (variables.len() as usize)
            .checked_mul(rows.len() as usize)
            .ok_or(Error::Overflow)?;
        let structural = add(
            add(rows.len() as usize, variables.len() as usize)?,
            auxiliary.len() as usize,
        )?;
        bounded(
            Dimension::Nodes,
            add(add(base, structural)?, cells)?,
            limits.nodes,
        )?;
        let mut lexical = match completion {
            PageCompletion::Truncated {
                bound: crate::PageBound::Withheld(operator),
                ..
            } => operator.len(),
            _ => 0,
        };
        for name in variables {
            crate::charge_bytes(&mut lexical, text(name?, limits)?.len(), limits.bytes)?;
        }
        for row in rows {
            let cells = row.get_cells()?;
            require_width(variables.len() as usize, cells.len() as usize)?;
        }
        Ok(Self {
            variables,
            rows,
            auxiliary,
            limits,
        })
    }

    /// Projected column names in source order.
    pub fn variables(self) -> impl Iterator<Item = Result<&'message str, Error>> {
        self.variables
            .into_iter()
            .map(move |name| text(name?, self.limits))
    }

    /// Number of rows in this page, with repetitions counted.
    #[must_use]
    pub fn len(self) -> u32 {
        self.rows.len()
    }

    /// The number of projected columns.
    #[must_use]
    pub fn columns(self) -> u32 {
        self.variables.len()
    }

    /// Whether the page carries no rows.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Solution rows, in source order and with duplicate solutions present.
    pub fn rows(self) -> impl Iterator<Item = Result<Solution<'message>, Error>> {
        self.rows.into_iter().map(move |row| {
            Ok(Solution {
                cells: row.get_cells()?,
                terms: self.auxiliary.terms,
            })
        })
    }

    /// Returned auxiliary data, such as list cells constructed in SELECT.
    #[must_use]
    pub const fn auxiliary(self) -> GraphRows<'message> {
        self.auxiliary
    }
}

/// One borrowed SELECT row.
#[derive(Clone, Copy, Debug)]
pub struct Solution<'message> {
    cells: capnp::primitive_list::Reader<'message, u32>,
    terms: u32,
}

impl<'message> Solution<'message> {
    /// Bindings in projection order. Unbound cells return `None`.
    pub fn cells(self) -> impl Iterator<Item = Result<Option<WireRef>, Error>> + 'message {
        self.cells
            .into_iter()
            .map(move |raw| optional_reference(raw, self.terms, Position::Root))
    }
}

/// An ordered stream of borrowed graph records from a single page.
#[derive(Clone, Copy, Debug)]
pub struct GraphRows<'message> {
    rows: capnp::struct_list::Reader<'message, wire::graph_item::Owned>,
    terms: u32,
    auxiliary_only: bool,
}

impl<'message> GraphRows<'message> {
    /// Number of physical graph records in the page.
    #[must_use]
    pub fn len(self) -> u32 {
        self.rows.len()
    }

    /// Whether no graph records are present.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Iterate in source order. Each record retains membership and physical kind.
    pub fn iter(self) -> impl Iterator<Item = Result<GraphItem<WireRef>, Error>> + 'message {
        self.rows
            .into_iter()
            .map(move |row| read_graph_item(row, self.terms, self.auxiliary_only))
    }
}

pub(crate) fn require_width<E>(expected: usize, actual: usize) -> Result<(), Error<E>> {
    if actual != expected {
        return Err(Error::RowWidth { expected, actual });
    }
    Ok(())
}

pub(crate) fn validate_ask(
    answer: Option<bool>,
    completion: PageCompletion<'_>,
) -> Result<(), Error> {
    if answer.is_none() && completion == PageCompletion::Complete {
        return Err(Error::Missing("complete ASK answer"));
    }
    if answer.is_some() && completion.withheld() {
        return Err(Error::ResultShape("withheld ASK has an answer"));
    }
    Ok(())
}

fn read_graph_item(
    row: wire::graph_item::Reader<'_>,
    terms: u32,
    auxiliary_only: bool,
) -> Result<GraphItem<WireRef>, Error> {
    use wire::graph_item::Which;
    let membership = match row.get_membership()? {
        wire::Membership::Primary if auxiliary_only => {
            return Err(Error::ResultShape(
                "primary record in SELECT auxiliary graph",
            ));
        }
        wire::Membership::Primary => Membership::Primary,
        wire::Membership::Auxiliary => Membership::Auxiliary,
    };
    let kind = match row.which()? {
        Which::Unset(()) => return Err(Error::Missing("result graph record")),
        Which::Asserted(statement) => GraphKind::Asserted(read_statement(statement?, terms)?),
        Which::Annotation(statement) => GraphKind::Annotation(read_statement(statement?, terms)?),
        Which::Reifier(reifier) => {
            let reifier = reifier?;
            GraphKind::Reifier {
                resource: reference(reifier.get_reifier(), terms, Position::Reifier)?,
                target: reference(reifier.get_target(), terms, Position::Target)?,
                graph: optional_reference(reifier.get_graph(), terms, Position::Graph)?,
            }
        }
        Which::NamedGraph(graph) => {
            GraphKind::NamedGraph(reference(graph, terms, Position::Graph)?)
        }
    };
    Ok(GraphItem { membership, kind })
}

fn read_statement(
    statement: rdf_capnp::statement::Reader<'_>,
    terms: u32,
) -> Result<QuadIds<WireRef>, Error> {
    Ok(QuadIds {
        s: reference(statement.get_subject(), terms, Position::Subject)?,
        p: reference(statement.get_predicate(), terms, Position::Predicate)?,
        o: reference(statement.get_object(), terms, Position::Object)?,
        g: optional_reference(statement.get_graph(), terms, Position::Graph)?,
    })
}

fn optional_reference(raw: u32, terms: u32, position: Position) -> Result<Option<WireRef>, Error> {
    if raw == 0 {
        Ok(None)
    } else {
        reference(raw, terms, position).map(Some)
    }
}
