// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_core::TrippedGovernor;
use purrdf_core::ir::{QuadIds, RdfDataset, TermId};
use purrdf_lex::allocation::{Ceiling, Memory};

use crate::import::{Import, Row, add};
use crate::{
    Error, GraphItem, GraphKind, GraphRows, Limits, Page, PageBound, PageCompletion, PagePayload,
    Position,
};

/// An owned result page. Its local term IDs remain valid after the wire
/// message dies and have no meaning in the term store of another page.
#[derive(Debug)]
pub struct OwnedPage {
    ordinal: u64,
    terms: RdfDataset,
    payload: OwnedPagePayload,
    completion: OwnedCompletion,
}

impl OwnedPage {
    /// The transport sequence coordinate.
    #[must_use]
    pub const fn ordinal(&self) -> u64 {
        self.ordinal
    }

    /// Native term storage. Graph records and cells refer into this owner.
    #[must_use]
    pub const fn terms(&self) -> &RdfDataset {
        &self.terms
    }

    /// The independently retained result.
    #[must_use]
    pub const fn payload(&self) -> &OwnedPagePayload {
        &self.payload
    }

    /// The retained source completion, independent of the page's row count.
    #[must_use]
    pub fn completion(&self) -> PageCompletion<'_> {
        match &self.completion {
            OwnedCompletion::Fixed(value) => *value,
            OwnedCompletion::Withheld { tripped, operator } => PageCompletion::Truncated {
                tripped: *tripped,
                bound: PageBound::Withheld(operator),
            },
        }
    }
}

/// Result records using the owning page's local native term IDs.
#[derive(Debug)]
pub enum OwnedPagePayload {
    /// SELECT columns, ordered bindings and auxiliary graph.
    Select(OwnedSolutions),
    /// The available ASK answer, if any.
    Ask(Option<bool>),
    /// Graph records with membership and layer.
    Graph(Vec<GraphItem<TermId>>),
}

/// Owned SELECT records, without duplicated native term trees.
#[derive(Debug)]
pub struct OwnedSolutions {
    variables: Vec<String>,
    auxiliary: Vec<GraphItem<TermId>>,
    row_count: usize,
    columns: usize,
    cells: Vec<Option<TermId>>,
}

impl OwnedSolutions {
    /// Column names in projection order.
    #[must_use]
    pub fn variables(&self) -> &[String] {
        &self.variables
    }

    /// Supplemental records supplied as part of the result.
    #[must_use]
    pub fn auxiliary(&self) -> &[GraphItem<TermId>] {
        &self.auxiliary
    }

    /// Iterate ordered bindings. Duplicate solutions and unbound cells retain
    /// their original positions.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &[Option<TermId>]> {
        (0..self.row_count).map(|index| {
            let first = index * self.columns;
            &self.cells[first..first + self.columns]
        })
    }
}

#[derive(Debug)]
enum OwnedCompletion {
    Fixed(PageCompletion<'static>),
    Withheld {
        tripped: TrippedGovernor,
        operator: String,
    },
}

fn own_completion(
    status: PageCompletion<'_>,
    import: &mut Import,
    memory: &mut Memory<'_, Ceiling>,
) -> Result<OwnedCompletion, Error> {
    Ok(match status {
        PageCompletion::Continued => OwnedCompletion::Fixed(PageCompletion::Continued),
        PageCompletion::Complete => OwnedCompletion::Fixed(PageCompletion::Complete),
        PageCompletion::ConsumerStopped => OwnedCompletion::Fixed(PageCompletion::ConsumerStopped),
        PageCompletion::Truncated { tripped, bound } => match bound {
            PageBound::Withheld(operator) => {
                import.result_bytes(operator.len())?;
                OwnedCompletion::Withheld {
                    tripped,
                    operator: memory.string(operator)?,
                }
            }
            PageBound::Certain(prefix) => OwnedCompletion::Fixed(PageCompletion::Truncated {
                tripped,
                bound: PageBound::Certain(prefix),
            }),
            PageBound::AtMost(prefix) => OwnedCompletion::Fixed(PageCompletion::Truncated {
                tripped,
                bound: PageBound::AtMost(prefix),
            }),
        },
    })
}

fn own_record(
    row: GraphItem<crate::WireRef>,
    terms: &[Row],
    import: &mut Import,
) -> Result<GraphItem<TermId>, Error> {
    let mut at = |id, role| import.result_term(terms, id, role);
    let kind = match row.kind {
        GraphKind::NamedGraph(id) => GraphKind::NamedGraph(at(id, Position::Graph)?),
        GraphKind::Asserted(statement) | GraphKind::Annotation(statement) => {
            let held = QuadIds {
                s: at(statement.s, Position::Subject)?,
                p: at(statement.p, Position::Predicate)?,
                o: at(statement.o, Position::Object)?,
                g: statement.g.map(|id| at(id, Position::Graph)).transpose()?,
            };
            if matches!(row.kind, GraphKind::Asserted(_)) {
                GraphKind::Asserted(held)
            } else {
                GraphKind::Annotation(held)
            }
        }
        GraphKind::Reifier {
            resource,
            target,
            graph,
        } => GraphKind::Reifier {
            resource: at(resource, Position::Reifier)?,
            target: at(target, Position::Target)?,
            graph: graph.map(|id| at(id, Position::Graph)).transpose()?,
        },
    };

    Ok(GraphItem {
        membership: row.membership,
        kind,
    })
}

fn own_graph(
    rows: GraphRows<'_>,
    terms: &[Row],
    import: &mut Import,
    memory: &mut Memory<'_, Ceiling>,
) -> Result<Vec<GraphItem<TermId>>, Error> {
    let mut out = Vec::new();
    for row in rows.iter() {
        memory.push(&mut out, own_record(row?, terms, import)?)?;
    }
    Ok(out)
}

impl Page<'_> {
    /// Import a complete, single primary graph page as a queryable dataset.
    /// Rebind scoped blanks within the message and preserve each RDF graph layer.
    ///
    /// # Errors
    /// Refuses a nonzero page ordinal, nonterminal or incomplete result,
    /// auxiliary membership, another result form, invalid RDF or exhausted budget.
    pub fn import_graph(self, limits: Limits) -> Result<RdfDataset, Error> {
        let PagePayload::Graph(rows) = self.payload() else {
            return Err(Error::Missing("graph page"));
        };
        if self.ordinal() != 0 || self.completion() != PageCompletion::Complete {
            return Err(Error::ResultShape("expected one complete graph page"));
        }
        let mut ceiling = Ceiling(limits.working_bytes);
        let mut memory = Memory::new(&mut ceiling);
        let mut import = Import::new(limits);
        import.charge_rows(self.terms().len() as usize)?;
        import.charge_rows(rows.len() as usize)?;
        let terms = import.table(self.terms(), &mut memory)?;
        for row in rows.iter() {
            let row = row?;
            if row.membership != crate::Membership::Primary {
                return Err(Error::ResultShape("auxiliary record in a primary graph"));
            }
            let item = own_record(row, &terms, &mut import)?;
            let builder = &mut import.builder;
            match item.kind {
                GraphKind::NamedGraph(id) => {
                    builder.declare_named_graph_with_memory(id, &mut memory)?;
                }
                GraphKind::Asserted(q) => {
                    builder.push_quad_with_memory(q.s, q.p, q.o, q.g, &mut memory)?;
                }
                GraphKind::Reifier {
                    resource,
                    target,
                    graph,
                } => builder.push_reifier_in_graph_with_memory(
                    resource,
                    target,
                    graph,
                    &mut memory,
                )?,
                GraphKind::Annotation(q) => {
                    builder.push_annotation_in_graph_with_memory(
                        q.s,
                        q.p,
                        q.o,
                        q.g,
                        &mut memory,
                    )?;
                }
            }
        }
        memory.release_vec(terms)?;
        Ok(import.builder.freeze_with_memory(&mut memory)?)
    }

    /// Detach this page from its original message into native shared term
    /// storage and native row coordinates. Every repeated term reference
    /// charges its expanded work before publication.
    ///
    /// # Errors
    /// Returns the first source, RDF position, validation or admission
    /// failure. A partial native result is never returned.
    pub fn materialize(self, limits: Limits) -> Result<OwnedPage, Error> {
        let mut ceiling = Ceiling(limits.working_bytes);
        let mut memory = Memory::new(&mut ceiling);
        let mut import = Import::new(limits);
        let payload = self.payload();
        import.charge_rows(self.terms().len() as usize)?;
        match payload {
            PagePayload::Ask(_) => import.charge_rows(1)?,
            PagePayload::Graph(graph) => import.charge_rows(graph.len() as usize)?,
            PagePayload::Select(solutions) => {
                let cols = solutions.columns() as usize;
                let rows = solutions.len() as usize;
                let refs = crate::error::product(cols, rows)?;
                let records = add(
                    add(cols, rows)?,
                    add(refs, solutions.auxiliary().len() as usize)?,
                )?;
                import.charge_rows(records)?;
            }
        }
        let completion = own_completion(self.completion(), &mut import, &mut memory)?;
        let terms = import.table(self.terms(), &mut memory)?;
        let payload = match payload {
            PagePayload::Ask(value) => OwnedPagePayload::Ask(value),
            PagePayload::Graph(graph) => {
                OwnedPagePayload::Graph(own_graph(graph, &terms, &mut import, &mut memory)?)
            }
            PagePayload::Select(solutions) => {
                let mut variables = Vec::new();
                for name in solutions.variables() {
                    let name = name?;
                    import.result_bytes(name.len())?;
                    let name = memory.string(name)?;
                    memory.push(&mut variables, name)?;
                }
                let mut cells = Vec::new();
                for row in solutions.rows() {
                    for cell in row?.cells() {
                        let id = cell?
                            .map(|id| import.result_term(&terms, id, Position::Root))
                            .transpose()?;
                        memory.push(&mut cells, id)?;
                    }
                }
                OwnedPagePayload::Select(OwnedSolutions {
                    variables,
                    auxiliary: own_graph(solutions.auxiliary(), &terms, &mut import, &mut memory)?,
                    row_count: solutions.len() as usize,
                    columns: solutions.columns() as usize,
                    cells,
                })
            }
        };
        memory.release_vec(terms)?;
        let terms = import.builder.freeze_with_memory(&mut memory)?;
        Ok(OwnedPage {
            ordinal: self.ordinal(),
            terms,
            payload,
            completion,
        })
    }
}
