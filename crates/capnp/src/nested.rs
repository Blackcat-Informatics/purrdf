// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_core::ir::{Nested, TermValue, try_fold_nested_with_memory};
use purrdf_lex::allocation::{Ceiling, Memory};

use crate::import::{add, validate_term_rows, value_from_dataset};
use crate::{
    Dimension, Error, Limits, Position, Term, WireRef, WriteError, WriteReceipt, bounded,
    charge_bytes,
};

/// A caller's nested term reader, borrowing its original lexical payload.
pub trait TermSource<'message> {
    /// A borrowed handle into the particular source message or value.
    type Node: Copy;

    /// Read one node, leaving its triple children separately addressable.
    ///
    /// # Errors
    /// Refuse any unexpected discriminator, pointer, encoding or layout
    /// without fabricating an RDF value.
    fn term(&self, node: Self::Node) -> Result<Term<'message, Self::Node>, Error>;
}

/// A source over borrowed, standalone native term values.
#[derive(Clone, Copy, Debug, Default)]
pub struct TermValueSource;

impl<'message> TermSource<'message> for TermValueSource {
    type Node = &'message TermValue;

    fn term(&self, node: Self::Node) -> Result<Term<'message, Self::Node>, Error> {
        Ok(match node {
            TermValue::Iri(iri) => Term::Iri(iri),
            TermValue::Blank { label, scope } => Term::Blank {
                label,
                scope: scope.ordinal(),
            },
            TermValue::Literal {
                lexical_form,
                datatype,
                language,
                direction,
            } => Term::Literal {
                lexical: lexical_form,
                datatype,
                language: language.as_deref(),
                direction: *direction,
            },
            TermValue::Triple { s, p, o } => Term::Triple([s, p, o]),
        })
    }
}

/// A caller-controlled builder with an application-specific nested layout.
pub trait TermTarget {
    /// Assign one node at its path, with the root at the empty path.
    /// Parents are visited before their children; a triple callback initializes
    /// or makes its child positions available, but does not need their values.
    ///
    /// # Errors
    /// On failure the target can retain partial writes. Discard the target
    /// unless the enclosing operation returns a complete receipt.
    fn put(&mut self, path: &[Position], node: Term<'_, ()>) -> Result<(), Error>;
}

#[derive(Clone, Copy)]
struct Entry<N> {
    node: N,
    depth: usize,
}

struct Plan<'source, 'message, S> {
    source: &'source S,
    rows: Vec<Term<'message>>,
    visits: usize,
    bytes: usize,
    depth: usize,
    routes: usize,
    limits: Limits,
}

impl<'source, 'message, S: TermSource<'message>> Plan<'source, 'message, S> {
    fn open(
        source: &'source S,
        root: S::Node,
        limits: Limits,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<(Self, WireRef), Error> {
        let mut plan = Self {
            source,
            rows: Vec::new(),
            visits: 0,
            bytes: 0,
            depth: 0,
            routes: 0,
            limits,
        };
        let root = try_fold_nested_with_memory(
            Entry {
                node: root,
                depth: 1,
            },
            &mut plan,
            Self::enter,
            Self::triple,
            |_, _, _| {},
            |error, _| Error::Storage(error),
            memory,
        )?;
        Ok((plan, root))
    }

    fn push(
        &mut self,
        term: Term<'message>,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<WireRef, Error> {
        let count = add(self.rows.len(), 1)?;
        bounded(Dimension::Nodes, count, self.limits.nodes)?;
        let reference = u32::try_from(count)
            .ok()
            .and_then(WireRef::new)
            .ok_or(Error::Overflow)?;
        memory.push(&mut self.rows, term)?;
        Ok(reference)
    }

    fn enter(
        &mut self,
        entry: Entry<S::Node>,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<Nested<Entry<S::Node>, WireRef>, Error> {
        self.visits = add(self.visits, 1)?;
        self.routes = add(self.routes, entry.depth - 1)?;
        self.depth = self.depth.max(entry.depth);
        bounded(
            Dimension::ExpandedNodes,
            self.visits,
            self.limits.expanded_nodes,
        )?;
        bounded(
            Dimension::Depth,
            self.depth,
            self.limits.term_depth as usize,
        )?;
        let term = match self.source.term(entry.node)? {
            Term::Triple(children) => {
                let depth = add(entry.depth, 1)?;
                let [s, p, o] = children.map(|node| Entry { node, depth });
                return Ok(Nested::Triple(s, p, o));
            }
            Term::Iri(iri) => {
                charge_bytes(&mut self.bytes, iri.len(), self.limits.bytes)?;
                Term::Iri(iri)
            }
            Term::Blank { label, scope } => {
                charge_bytes(&mut self.bytes, label.len(), self.limits.bytes)?;
                Term::Blank { label, scope }
            }
            Term::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                self.visits = add(self.visits, 1)?;
                bounded(
                    Dimension::ExpandedNodes,
                    self.visits,
                    self.limits.expanded_nodes,
                )?;
                let bytes = add(
                    add(lexical.len(), datatype.len())?,
                    language.map_or(0, str::len),
                )?;
                charge_bytes(&mut self.bytes, bytes, self.limits.bytes)?;
                Term::Literal {
                    lexical,
                    datatype,
                    language,
                    direction,
                }
            }
        };
        Ok(Nested::Leaf(self.push(term, memory)?))
    }

    fn triple(
        &mut self,
        _: Entry<S::Node>,
        s: WireRef,
        p: WireRef,
        o: WireRef,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<WireRef, Error> {
        self.push(Term::Triple([s, p, o]), memory)
    }
}

/// Materialize a nested application term into a validated, owned native term.
///
/// # Errors
/// Refuses unrepresentable work and any error from the source or the native
/// dataset builder. It never returns an incomplete owned value.
pub fn import_nested<'message, S: TermSource<'message>>(
    source: &S,
    root: S::Node,
    limits: Limits,
) -> Result<TermValue, Error> {
    let mut ceiling = Ceiling(limits.working_bytes);
    let mut memory = Memory::new(&mut ceiling);
    let (plan, root) = Plan::open(source, root, limits, &mut memory)?;
    let (dataset, id) = validate_term_rows(&plan.rows, root, limits, &mut memory)?;
    memory.release_vec(plan.rows)?;
    value_from_dataset(&dataset, id, &mut memory)
}

/// Write a borrowed term into a caller's nested representation, with no
/// owned term tree in the output path.
///
/// The shared fold stages borrowed leaves, and the native dataset builder
/// validates the term before any target callback. The expanded budget for
/// emission also counts path coordinates handed to the target.
///
/// # Errors
/// A preflight refusal leaves the target unchanged. A refusal from a target
/// callback can leave partial writes and never returns a receipt.
pub fn write_nested<'message, S: TermSource<'message>>(
    source: &S,
    root: S::Node,
    target: &mut impl TermTarget,
    limits: Limits,
) -> Result<WriteReceipt, WriteError> {
    let mut ceiling = Ceiling(limits.working_bytes);
    let mut memory = Memory::new(&mut ceiling);
    let (plan, root) =
        Plan::open(source, root, limits, &mut memory).map_err(WriteError::Preflight)?;
    let demand = add(plan.visits, plan.routes).map_err(WriteError::Preflight)?;
    bounded(Dimension::ExpandedNodes, demand, limits.expanded_nodes)
        .map_err(WriteError::Preflight)?;
    let before = memory.admitted_bytes();
    let (dataset, _) =
        validate_term_rows(&plan.rows, root, limits, &mut memory).map_err(WriteError::Preflight)?;
    drop(dataset);
    let released = memory.admitted_bytes() - before;
    memory
        .release_bytes(released)
        .map_err(|error| WriteError::Preflight(error.into()))?;
    let mut open = Vec::new();
    let mut path = Vec::new();
    memory
        .reserve(&mut open, plan.depth)
        .map_err(|error| WriteError::Preflight(error.into()))?;
    memory
        .reserve(&mut path, plan.depth)
        .map_err(|error| WriteError::Preflight(error.into()))?;
    emit(&plan.rows, root, target, &mut open, &mut path).map_err(WriteError::Emission)?;
    Ok(WriteReceipt {
        terms: plan.rows.len(),
        records: 0,
    })
}

struct Frame {
    term: WireRef,
    step: usize,
}

fn emit(
    rows: &[Term<'_>],
    root: WireRef,
    target: &mut impl TermTarget,
    open: &mut Vec<Frame>,
    path: &mut Vec<Position>,
) -> Result<(), Error> {
    const ROLES: [Position; 3] = [Position::Subject, Position::Predicate, Position::Object];
    open.push(Frame {
        term: root,
        step: 0,
    });
    while let Some(frame) = open.last_mut() {
        let term = rows[frame.term.index()];
        if frame.step == 0 {
            target.put(path, erase_children(term))?;
        }
        if let Term::Triple(children) = term
            && let Some((&child, &position)) = children.get(frame.step).zip(ROLES.get(frame.step))
        {
            frame.step += 1;
            path.push(position);
            open.push(Frame {
                term: child,
                step: 0,
            });
        } else {
            open.pop();
            path.pop();
        }
    }
    Ok(())
}

fn erase_children(term: Term<'_>) -> Term<'_, ()> {
    match term {
        Term::Iri(iri) => Term::Iri(iri),
        Term::Blank { label, scope } => Term::Blank { label, scope },
        Term::Literal {
            lexical,
            datatype,
            language,
            direction,
        } => Term::Literal {
            lexical,
            datatype,
            language,
            direction,
        },
        Term::Triple(_) => Term::Triple([(); 3]),
    }
}
