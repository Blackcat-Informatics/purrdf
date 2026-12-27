// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The **homomorphism** mechanism: map the question into the closure.
//!
//! This is the one mechanism this module tree currently has, and it is the one OWL 2
//! Profiles §4.3 states the entailment procedure in terms of. Once the closure of the
//! premise has been computed, a conclusion graph is entailed exactly when there is a
//! mapping from its blank nodes to closure terms under which every conclusion triple is a
//! triple of the closure — a graph HOMOMORPHISM, which is RDF 1.2 Semantics' interpolation
//! lemma read as an algorithm.
//!
//! # Soundness, completeness, and which one this module owes
//!
//! Finding a mapping is a PROOF: the rule set is sound, so every closure triple is entailed
//! by the premise, and a conclusion all of whose triples are entailed with a consistent
//! reading of its existentials is itself entailed. That direction needs no precondition and
//! this module owes it unconditionally.
//!
//! Failing to find one is NOT a proof of non-entailment. It is a proof only when the rule
//! set is also complete for the premise at hand, which is a property of the PREMISE and not
//! of this search — so this module reports the failure as a diagnosis ([`MissReason`]) and
//! leaves the question of what that failure licenses to [`super::precondition`]. Reading a
//! [`MissReason`] as "not entailed" without that check is the overclaim the whole module
//! tree is arranged to prevent.
//!
//! # Termination
//!
//! The search is depth-first over a fixed pattern list with backtracking, so it terminates
//! on its own: each level consumes one pattern, and no level can revisit a candidate. What
//! it does not do on its own is terminate QUICKLY — the search is exponential in the number
//! of distinct blank nodes in the worst case — so it runs against [`MATCH_BUDGET`],
//! measured in candidate triples visited. Exhausting the budget is an error rather than a
//! verdict, because "I stopped looking" and "there is nothing to find" are different claims
//! and only one of them is true.
//!
//! # Why the search carries its own stack
//!
//! One level of the search is one pattern of the question, so the search is as DEEP as the
//! conclusion graph is large — a ten-thousand-triple conclusion is ten thousand levels. As
//! call frames that is a stack overflow, which is not an error a caller can catch: the
//! process aborts, nothing unwinds, and a host embedding this library dies with it. The
//! budget is no defence, because it counts candidates rather than levels and a conclusion
//! with distinct predicates costs one candidate per level.
//!
//! So the solver carries an explicit frame stack on the HEAP and the depth it can reach
//! is a function of available memory rather than of a thread's stack rlimit — which differs
//! by an order of magnitude between a native binary and `wasm32` and is not something a
//! library can either read or raise. [`MATCH_BUDGET`] stays exactly what it was: the
//! backstop against combinatorial blowup, reported as [`EntailError::MatchBudget`].
//!
//! # Determinism
//!
//! Candidate ordinals order the closure by predicate key and then frozen input order.
//! Subject and object postings retain those ordinals, so skipping candidates that cannot
//! unify does not change the order of the remaining ones. Patterns are visited in a stable
//! most-constrained-first order, and the trail undoes exactly the bindings an attempt
//! introduced. Two runs over one closure
//! and one question therefore visit the same candidates in the same order and return the
//! same binding — the FIRST one in that order, not an arbitrary one. The frame stack is
//! the call stack written down, so it visits that same order: a frame's candidates are
//! enumerated when the frame is pushed (against the bindings in force at that moment), a
//! child is explored to exhaustion before its parent advances, and the budget is spent one
//! unit per candidate in the order the candidates are reached.

use purrdf_core::{ShallowTermKey, TermBox};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{ControlFlow, Range};
use std::sync::Arc;

use purrdf_core::{TermValue, visit_nested};

use crate::EntailError;
use crate::entails::graph::Triple;
use crate::entails::pattern::{Pat, PatTriple, VarKey, var_count};

/// The match budget, in candidate triples visited.
///
/// Sized so that no typical well-formed question reaches it — the search visits one unit per
/// candidate admitted by the selected posting per backtracking branch, and a
/// conclusion graph is typically a handful of triples — while a pathological question over
/// a large closure still stops. It is a STEP count and never a clock reading, so the
/// refusal is reproducible on every target including `wasm32`, where there is no clock to
/// read.
pub const MATCH_BUDGET: u64 = 5_000_000;

/// A solution: what each variable of the question was bound to.
pub type Binding = BTreeMap<VarKey, TermValue>;

/// The index key of a term.
///
/// An IRI keys by itself. Nothing else can occupy a predicate position in RDF 1.2, so the
/// remaining arm exists only to keep the function total; keying such a term by its debug
/// rendering means both sides of a comparison compute the same key, so a generalized-RDF
/// triple that somehow reached here matches itself and nothing else.
fn index_key(term: &TermValue) -> Cow<'_, str> {
    match term {
        TermValue::Iri(iri) => Cow::Borrowed(iri),
        other => Cow::Owned(format!("{other:?}")),
    }
}

/// The closure a question is answered against: its triples, indexed for matching.
///
/// Carried as a whole rather than as a borrow of the closure dataset because an
/// [`EntailmentWarrant`](super::warrant::EntailmentWarrant) outlives the run that produced
/// it and has to be re-checkable without re-running the chase.
#[derive(Debug, Clone)]
pub(crate) struct Closure {
    store: Arc<ClosureStore>,
}

#[derive(Debug)]
struct ClosureStore {
    /// Every input triple, owned here and referred to by input position.
    triples: Vec<Triple>,
    /// One input position per distinct triple, ordered by the triple for membership tests.
    members: Vec<usize>,
    /// Input positions in witness order. An index into this vector is a witness ordinal.
    order: Vec<usize>,
    /// Contiguous witness ordinals for each predicate.
    predicates: BTreeMap<String, Range<usize>>,
    /// Witness ordinals ordered by subject, then by ordinal.
    subjects: Vec<usize>,
    /// Witness ordinals ordered by object, then by ordinal.
    objects: Vec<usize>,
}

impl Closure {
    /// Index `triples`.
    pub(crate) fn of(triples: Vec<Triple>) -> Self {
        let mut members: Vec<_> = (0..triples.len()).collect();
        members.sort_unstable_by(|&a, &b| triples[a].cmp(&triples[b]));
        members.dedup_by(|a, b| triples[*a] == triples[*b]);

        let mut order: Vec<_> = (0..triples.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            index_key(&triples[a][1])
                .cmp(&index_key(&triples[b][1]))
                .then(a.cmp(&b))
        });
        let mut start = 0;
        let predicates = order
            .chunk_by(|&a, &b| index_key(&triples[a][1]) == index_key(&triples[b][1]))
            .map(|bucket| {
                let end = start + bucket.len();
                let key = index_key(&triples[bucket[0]][1]).into_owned();
                let span = start..end;
                start = end;
                (key, span)
            })
            .collect();

        let posting = |position| {
            let mut ordinals: Vec<_> = (0..order.len()).collect();
            ordinals.sort_unstable_by(|&a, &b| {
                (&triples[order[a]][position], a).cmp(&(&triples[order[b]][position], b))
            });
            ordinals
        };
        let (subjects, objects) = (posting(0), posting(2));
        Self {
            store: Arc::new(ClosureStore {
                triples,
                members,
                order,
                predicates,
                subjects,
                objects,
            }),
        }
    }

    /// Whether the closure holds `triple`.
    pub(crate) fn contains(&self, triple: &Triple) -> bool {
        self.store
            .members
            .binary_search_by(|&index| self.store.triples[index].cmp(triple))
            .is_ok()
    }

    /// How many distinct triples the closure holds.
    pub(crate) fn len(&self) -> usize {
        self.store.members.len()
    }

    /// Every triple whose predicate is `iri` and subject is `subject`, in witness order.
    pub(crate) fn with_subject_predicate(
        &self,
        subject: &TermValue,
        iri: &str,
    ) -> impl Iterator<Item = &Triple> {
        let span = self.predicate_span(iri);
        self.endpoint_span(&self.store.subjects, 0, |term| term.cmp(subject), &span)
            .iter()
            .map(|&ordinal| self.at(ordinal))
    }

    /// Find the witness range for the predicate key.
    fn predicate_span(&self, key: &str) -> Range<usize> {
        self.store.predicates.get(key).cloned().unwrap_or_default()
    }

    /// Resolve a witness ordinal to the only owned triple.
    fn at(&self, ordinal: usize) -> &Triple {
        &self.store.triples[self.store.order[ordinal]]
    }

    /// Restrict an endpoint posting by both exact term and predicate ordinal range.
    fn endpoint_span<'a>(
        &self,
        posting: &'a [usize],
        position: usize,
        compare: impl Fn(&TermValue) -> Ordering,
        span: &Range<usize>,
    ) -> &'a [usize] {
        let before = |ordinal, boundary: usize| {
            compare(&self.at(ordinal)[position])
                .then_with(|| ordinal.cmp(&boundary))
                .is_lt()
        };
        let start = posting.partition_point(|&ordinal| before(ordinal, span.start));
        let rest = &posting[start..];
        let end = rest.partition_point(|&ordinal| before(ordinal, span.end));
        &rest[..end]
    }

    /// This closure plus `extra`, as a new closure.
    ///
    /// The original is left alone because a warrant carries it: [`comprehension`] mints
    /// licensed triples on top of the premise's closure and has to be able to report the two
    /// apart, since only one of them is a conclusion of the chase.
    ///
    /// [`comprehension`]: super::comprehension
    pub(crate) fn extended_with(&self, extra: Vec<Triple>) -> Self {
        let mut triples: Vec<_> = self
            .store
            .members
            .iter()
            .map(|&index| self.store.triples[index].clone())
            .collect();
        triples.extend(extra);
        Self::of(triples)
    }
}

/// Whether `pat` unifies with `ground`, binding variables as it goes.
///
/// Every key this newly binds is recorded on `trail`, so a caller whose later patterns fail
/// can undo exactly the bindings this attempt introduced — and not the ones an earlier
/// attempt is still relying on.
///
/// The pair is unified in [`visit_nested`]'s pre-order — a triple term's subject pair fully
/// before its predicate pair, before its object pair — and the first mismatch ends it.
fn try_unify(pat: &Pat, ground: &TermValue, bound: &mut Binding, trail: &mut Vec<VarKey>) -> bool {
    visit_nested((pat, ground), |(pat, ground)| {
        let unified = match pat {
            Pat::Var(key) => {
                if let Some(previous) = bound.get(key) {
                    previous == ground
                } else {
                    bound.insert(key.clone(), ground.clone());
                    trail.push(key.clone());
                    true
                }
            }
            Pat::Triple(inner) => match ground {
                TermValue::Triple { s, p, o } => {
                    return ControlFlow::Continue(Some([
                        (&inner[0], &**s),
                        (&inner[1], &**p),
                        (&inner[2], &**o),
                    ]));
                }
                _ => false,
            },
            Pat::Ground(term) => term == ground,
        };
        if unified {
            ControlFlow::Continue(None)
        } else {
            ControlFlow::Break(())
        }
    })
    .is_continue()
}

/// Two borrowed ways to select a subsequence of the witness order.
enum CandidateView<'a> {
    /// A predicate's contiguous ordinal range, or the whole closure.
    Range(Range<usize>),
    /// Ordinals within a subject or object posting.
    Posting(std::slice::Iter<'a, usize>),
}

/// A candidate cursor borrowing the immutable closure.
struct Candidates<'a> {
    closure: &'a Closure,
    view: CandidateView<'a>,
}

impl<'a> Iterator for Candidates<'a> {
    type Item = &'a Triple;

    fn next(&mut self) -> Option<Self::Item> {
        let ordinal = match &mut self.view {
            CandidateView::Range(range) => range.next(),
            CandidateView::Posting(posting) => posting.next().copied(),
        }?;
        Some(self.closure.at(ordinal))
    }
}

/// An exact endpoint key, borrowing both the query and any bound values.
enum EndpointKey<'a> {
    Value(&'a TermValue),
    /// Every variable in this pattern has a binding.
    Pattern(&'a Pat, &'a Binding),
}

impl<'a> EndpointKey<'a> {
    fn resolve(pat: &'a Pat, bound: &'a Binding) -> Option<Self> {
        match pat {
            Pat::Ground(term) => Some(Self::Value(term)),
            Pat::Var(var) => bound.get(var).map(Self::Value),
            Pat::Triple(_) => pat
                .visit(|part| {
                    if matches!(part, Pat::Var(var) if !bound.contains_key(var)) {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                })
                .is_continue()
                .then_some(Self::Pattern(pat, bound)),
        }
    }

    /// Compare the stored value to this key, using the native term order.
    /// A compound key walks borrowed positions instead of constructing a term.
    fn compare(&self, value: &TermValue) -> Ordering {
        let (pat, bound) = match *self {
            Self::Value(term) => return value.cmp(term),
            Self::Pattern(pat, bound) => (pat, bound),
        };
        match visit_nested((pat, value), |(part, stored)| {
            let order = match part {
                Pat::Ground(term) => stored.cmp(term),
                Pat::Var(var) => stored.cmp(&bound[var]),
                Pat::Triple(inner) => match stored {
                    TermValue::Triple { s, p, o } => {
                        return ControlFlow::Continue(Some([
                            (&inner[0], &**s),
                            (&inner[1], &**p),
                            (&inner[2], &**o),
                        ]));
                    }
                    _ => ShallowTermKey::from(stored).cmp(&ShallowTermKey::Triple {}),
                },
            };
            if order.is_eq() {
                ControlFlow::Continue(None)
            } else {
                ControlFlow::Break(order)
            }
        }) {
            ControlFlow::Continue(()) => Ordering::Equal,
            ControlFlow::Break(order) => order,
        }
    }
}

/// Choose the shortest applicable posting. Every posting is ordered by
/// the same witness ordinal once constrained by its key, so selectivity
/// never reorders candidates that can unify.
fn candidates<'a>(pat: &PatTriple, closure: &'a Closure, bound: &Binding) -> Candidates<'a> {
    let span = match &pat[1] {
        Pat::Ground(term) => closure.predicate_span(index_key(term).as_ref()),
        Pat::Var(var) => bound.get(var).map_or(0..closure.store.order.len(), |term| {
            closure.predicate_span(index_key(term).as_ref())
        }),
        // RDF predicates cannot be triple terms.
        Pat::Triple(_) => 0..0,
    };
    let mut len = span.len();
    let mut view = CandidateView::Range(span.clone());
    for (position, posting) in [(0, &closure.store.subjects), (2, &closure.store.objects)] {
        if len <= 1 {
            break;
        }
        if let Some(key) = EndpointKey::resolve(&pat[position], bound) {
            let selection =
                closure.endpoint_span(posting, position, |term| key.compare(term), &span);
            if selection.len() < len {
                len = selection.len();
                view = CandidateView::Posting(selection.iter());
            }
        }
    }
    Candidates { closure, view }
}

/// What a solver does with a solution it reached.
enum Collect<'a> {
    /// Stop at the first solution — the boolean question.
    First,
    /// Record the projection of every solution — the enumerating question.
    All {
        /// The projected variables, in the order a row lists them.
        vars: &'a [VarKey],
        /// The rows found so far, deduplicated and ordered by the row itself.
        rows: &'a mut BTreeSet<Vec<TermValue>>,
    },
}

/// Record the solution `bound` reached, if the caller asked to see it.
///
/// Every variable of the question is bound at a complete solution, so the row is total; a
/// projected variable that no pattern mentions cannot exist, because `projected_vars` reads
/// the names out of the patterns themselves.
fn record(collect: &mut Collect<'_>, bound: &Binding) {
    if let Collect::All { vars, rows } = collect {
        let row = vars
            .iter()
            .map(|var| {
                bound.get(var).cloned().expect(
                    "a projected variable is read out of the patterns themselves, and every \
                     pattern is unified at a complete solution",
                )
            })
            .collect();
        rows.insert(row);
    }
}

/// One level of the search: one pattern, and where its enumeration has got to.
///
/// This is the state a call frame of the recursive form held implicitly — the candidate
/// iterator, the trail of the attempt in flight, and whether anything below has succeeded —
/// written down so the stack it lives on is the heap.
struct Frame<'a> {
    /// The pattern this level consumes, as an index into the solver's pattern list.
    pattern: usize,
    /// The remaining candidates, selected when the frame was pushed.
    candidates: Candidates<'a>,
    /// The bindings the attempt in flight introduced, to be undone when it is abandoned.
    ///
    /// Reused across this frame's attempts rather than reallocated per candidate, which is
    /// what a `Vec` local to the loop body was.
    trail: Vec<VarKey>,
    /// Whether any attempt at this level has reached a complete solution.
    found: bool,
}

impl<'a> Frame<'a> {
    /// A frame for `pattern`, drawing from the selected candidates.
    fn new(pattern: usize, candidates: Candidates<'a>) -> Self {
        Self {
            pattern,
            candidates,
            trail: Vec::new(),
            found: false,
        }
    }
}

/// What the solver's loop does next, decided while the top frame is borrowed and acted on
/// after that borrow ends — because acting on it may push a frame onto the same stack.
enum Step<'a> {
    /// Try this candidate against the top frame's pattern.
    Try(&'a Triple),
    /// The top frame has no candidates left; it reports this answer to its parent.
    Exhausted(bool),
}

/// Solve `pats` against `closure`, backtracking over variable bindings.
///
/// Returns whether at least one solution was reached. Under [`Collect::All`] the search
/// continues past the first, so the answer is "the row set is now complete" rather than
/// "stop".
///
/// The search is depth-first with an explicit frame stack, in exactly the shape and order
/// the recursive form had — see this module's *Why the search carries its own stack*.
///
/// # Errors
///
/// [`EntailError::MatchBudget`] when `budget` runs out before the search finishes.
fn solve(
    pats: &[PatTriple],
    closure: &Closure,
    bound: &mut Binding,
    budget: &mut u64,
    collect: &mut Collect<'_>,
) -> Result<bool, EntailError> {
    // The empty question is satisfied by the empty mapping: there is nothing to place.
    let Some(first) = pats.first() else {
        record(collect, bound);
        return Ok(true);
    };
    let mut stack = vec![Frame::new(0, candidates(first, closure, bound))];
    // The answer a just-finished level reported, waiting to be folded into its parent — the
    // value the recursive form read straight out of its `solve(…)?` call.
    let mut reported: Option<bool> = None;
    loop {
        let step = {
            let frame = stack
                .last_mut()
                .expect("the loop returns as soon as the stack empties");
            if let Some(below) = reported.take() {
                if below {
                    frame.found = true;
                    if matches!(collect, Collect::First) {
                        // The bindings of the winning attempt are the answer, so they are
                        // deliberately left in place rather than undone.
                        return Ok(true);
                    }
                }
                for undo in frame.trail.drain(..) {
                    bound.remove(&undo);
                }
            }
            match frame.candidates.next() {
                Some(candidate) => Step::Try(candidate),
                None => Step::Exhausted(frame.found),
            }
        };
        let candidate = match step {
            Step::Exhausted(found) => {
                stack.pop();
                if stack.is_empty() {
                    return Ok(found);
                }
                reported = Some(found);
                continue;
            }
            Step::Try(candidate) => candidate,
        };
        *budget = budget.checked_sub(1).ok_or(EntailError::MatchBudget)?;
        let (pattern, matched) = {
            let frame = stack
                .last_mut()
                .expect("the top frame is the one that produced this candidate");
            let pat = &pats[frame.pattern];
            frame.trail.clear();
            let matched = try_unify(&pat[0], &candidate[0], bound, &mut frame.trail)
                && try_unify(&pat[1], &candidate[1], bound, &mut frame.trail)
                && try_unify(&pat[2], &candidate[2], bound, &mut frame.trail);
            (frame.pattern, matched)
        };
        if !matched {
            let frame = stack
                .last_mut()
                .expect("the top frame is the one that produced this candidate");
            for undo in frame.trail.drain(..) {
                bound.remove(&undo);
            }
            continue;
        }
        // Descend, or — with no pattern left to place — report the complete solution back
        // into the frame that just made it complete.
        match pats.get(pattern + 1) {
            Some(next) => stack.push(Frame::new(pattern + 1, candidates(next, closure, bound))),
            None => {
                record(collect, bound);
                reported = Some(true);
            }
        }
    }
}

/// Why a question did not map into a closure.
///
/// The distinction is what a reader needs to act: a pattern with no candidate at all names
/// a conclusion the chase never produced, whereas patterns that are each individually
/// satisfiable but not jointly satisfiable name a blank-node IDENTITY the chase did not
/// establish. The first is a missing rule or a missing premise; the second is an equality
/// the closure does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissReason {
    /// These question triples have no candidate in the closure at all, rendered for a
    /// human.
    NoCandidate(Vec<String>),
    /// Every question triple has a candidate, but no single variable mapping satisfies them
    /// all at once.
    NoConsistentMapping,
}

impl MissReason {
    /// A one-line summary for a log or a report.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::NoCandidate(triples) => format!("closure lacks {}", triples.join(" ; ")),
            Self::NoConsistentMapping => {
                "every target triple is present but no consistent blank-node mapping exists"
                    .to_owned()
            }
        }
    }
}

impl std::fmt::Display for MissReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary())
    }
}

/// Order patterns most-constrained-first.
///
/// A stable sort by variable count, so a fully ground pattern is tried before one with two
/// open positions: the ground one either fails immediately (ending the search without
/// branching) or fixes nothing, and either way the branching factor at every later level is
/// smaller. Stability keeps the visit order — and therefore the binding returned — a
/// function of the question's own triple order.
fn most_constrained_first(mut pats: Vec<PatTriple>) -> Vec<PatTriple> {
    pats.sort_by_key(|triple| triple.iter().map(var_count).sum::<usize>());
    pats
}

/// Find ONE mapping of `pats` into `closure`, or diagnose why there is none.
///
/// # Errors
///
/// [`EntailError::MatchBudget`] when the search visits [`MATCH_BUDGET`] candidates without
/// finishing — which is neither a mapping nor the absence of one, and is reported as
/// neither.
pub(crate) fn find_one(
    pats: Vec<PatTriple>,
    closure: &Closure,
) -> Result<Result<Binding, MissReason>, EntailError> {
    let pats = most_constrained_first(pats);
    let mut bound = Binding::new();
    let mut budget = MATCH_BUDGET;
    if solve(&pats, closure, &mut bound, &mut budget, &mut Collect::First)? {
        return Ok(Ok(bound));
    }
    // Diagnose. A pattern that cannot be satisfied even on its own names a conclusion the
    // closure simply does not hold; if every pattern is individually satisfiable then the
    // failure is joint, and naming any one of them would be misleading.
    let mut orphans = Vec::new();
    for pat in &pats {
        let mut solo_bound = Binding::new();
        let mut solo_budget = MATCH_BUDGET;
        if !solve(
            std::slice::from_ref(pat),
            closure,
            &mut solo_bound,
            &mut solo_budget,
            &mut Collect::First,
        )? {
            orphans.push(show_pattern(pat));
        }
    }
    Ok(Err(if orphans.is_empty() {
        MissReason::NoConsistentMapping
    } else {
        MissReason::NoCandidate(orphans)
    }))
}

/// Enumerate the projections of EVERY mapping of `pats` into `closure`.
///
/// The rows are a `BTreeSet`, so they are deduplicated (two mappings that agree on the
/// projected variables are one answer) and ordered by the row itself rather than by the
/// order the search happened to reach them.
///
/// # Errors
///
/// [`EntailError::MatchBudget`], as [`find_one`].
pub(crate) fn find_all(
    pats: Vec<PatTriple>,
    closure: &Closure,
    vars: &[VarKey],
) -> Result<BTreeSet<Vec<TermValue>>, EntailError> {
    let pats = most_constrained_first(pats);
    let mut bound = Binding::new();
    let mut budget = MATCH_BUDGET;
    let mut rows = BTreeSet::new();
    solve(
        &pats,
        closure,
        &mut bound,
        &mut budget,
        &mut Collect::All {
            vars,
            rows: &mut rows,
        },
    )?;
    Ok(rows)
}

/// Substitute `bound` into `pat`, or `None` if a position is still open.
///
/// The `None` case is what makes a warrant CHECKABLE rather than merely readable: a mapping
/// that leaves a conclusion variable unbound produces no triple to look for, and
/// [`verify`](super::verify) rejects it instead of quietly treating the pattern as
/// satisfied.
///
/// A triple term is assembled bottom-up over [`Pat::try_fold`]'s work list, and the first
/// open position ends it.
pub(crate) fn substitute(pat: &Pat, bound: &Binding) -> Option<TermValue> {
    pat.try_fold(
        |pat| match pat {
            Pat::Ground(term) => Ok(term.clone()),
            Pat::Var(key) => bound.get(key).cloned().ok_or(()),
            Pat::Triple(_) => unreachable!("a triple term is folded from its parts"),
        },
        |s, p, o| {
            Ok(TermValue::Triple {
                s: TermBox::new(s),
                p: TermBox::new(p),
                o: TermBox::new(o),
            })
        },
    )
    .ok()
}

/// Render a pattern triple the way a diagnostic prints it.
pub(crate) fn show_pattern(pat: &PatTriple) -> String {
    let render = |position: &Pat| -> String {
        match position {
            Pat::Ground(term) => crate::entails::graph::show(term),
            Pat::Var(VarKey::Blank { label, scope }) => {
                // Diagnostics-only rendering, never RDF document egress — label
                // syntax is not enforced here.
                format!("_:{label}#{}", scope.ordinal())
            }
            Pat::Var(VarKey::Projected(name)) => format!("?{name}"),
            Pat::Triple(_) => "<<…>>".to_owned(),
        }
    };
    format!(
        "{} {} {}",
        render(&pat[0]),
        render(&pat[1]),
        render(&pat[2])
    )
}

#[cfg(test)]
mod tests {
    use purrdf_core::BlankScope;

    use super::{Binding, Closure, Collect, MissReason, TermBox, find_all, find_one, solve};
    use crate::entails::pattern::{Pat, PatTriple, VarKey};
    use purrdf_core::TermValue;

    fn iri(value: &str) -> TermValue {
        TermValue::Iri(value.to_owned())
    }

    fn ground(value: &str) -> Pat {
        Pat::Ground(iri(value))
    }

    fn blank(label: &str) -> Pat {
        Pat::Var(VarKey::Blank {
            label: label.to_owned(),
            scope: BlankScope::DEFAULT,
        })
    }

    fn projected(name: &str) -> Pat {
        Pat::Var(VarKey::Projected(name.to_owned()))
    }

    fn closure_of(triples: &[[&str; 3]]) -> Closure {
        Closure::of(
            triples
                .iter()
                .map(|[s, p, o]| [iri(s), iri(p), iri(o)])
                .collect(),
        )
    }

    fn matches(closure: &Closure, target: Vec<PatTriple>) -> bool {
        find_one(target, closure).expect("within budget").is_ok()
    }

    /// A fully ground question is present or it is not — the base case the whole search
    /// degenerates to when nothing is existential.
    #[test]
    fn ground_target_must_be_present() {
        let closure = closure_of(&[["s", "p", "o"]]);
        assert!(matches(
            &closure,
            vec![[ground("s"), ground("p"), ground("o")]]
        ));
        assert!(!matches(
            &closure,
            vec![[ground("s"), ground("p"), ground("x")]]
        ));
    }

    /// A blank node of the question is an EXISTENTIAL: it may map to anything.
    #[test]
    fn blank_nodes_are_existentials() {
        let closure = closure_of(&[["s", "p", "o"]]);
        assert!(matches(
            &closure,
            vec![[blank("b"), ground("p"), ground("o")]]
        ));
        assert!(matches(
            &closure,
            vec![[blank("b"), ground("p"), blank("c")]]
        ));
    }

    /// …but ONE existential is one node, not one per occurrence.
    #[test]
    fn a_repeated_blank_must_map_consistently() {
        // `_:b p o1 . _:b p o2` needs ONE node with both edges; a closure that gives two
        // different nodes with one edge each must NOT match.
        let closure = closure_of(&[["s1", "p", "o1"], ["s2", "p", "o2"]]);
        let target = || {
            vec![
                [blank("b"), ground("p"), ground("o1")],
                [blank("b"), ground("p"), ground("o2")],
            ]
        };
        assert!(!matches(&closure, target()));
        let wider = closure_of(&[["s1", "p", "o1"], ["s2", "p", "o2"], ["s1", "p", "o2"]]);
        assert!(matches(&wider, target()));
    }

    /// A bad first choice is UNDONE, not lived with.
    #[test]
    fn matching_backtracks_over_a_bad_first_choice() {
        // The first candidate for `_:b p ?` is `s1`, which cannot satisfy the second
        // pattern; the search must undo it and try `s2`.
        let closure = closure_of(&[["s1", "p", "o1"], ["s2", "p", "o1"], ["s2", "q", "o2"]]);
        assert!(matches(
            &closure,
            vec![
                [blank("b"), ground("p"), ground("o1")],
                [blank("b"), ground("q"), ground("o2")],
            ]
        ));
    }

    /// Two literals with the same lexical form and different datatypes are different terms.
    #[test]
    fn literals_compare_on_datatype_too() {
        let literal = |lexical: &str, datatype: &str| TermValue::Literal {
            lexical_form: lexical.to_owned(),
            datatype: datatype.to_owned(),
            language: None,
            direction: None,
        };
        let closure = Closure::of(vec![[iri("s"), iri("p"), literal("1", "xsd:integer")]]);
        assert!(matches(
            &closure,
            vec![[
                ground("s"),
                ground("p"),
                Pat::Ground(literal("1", "xsd:integer"))
            ]]
        ));
        assert!(!matches(
            &closure,
            vec![[
                ground("s"),
                ground("p"),
                Pat::Ground(literal("1", "xsd:string"))
            ]]
        ));
    }

    /// A predicate the closure never uses ends the search at the index lookup.
    #[test]
    fn an_absent_predicate_short_circuits() {
        let closure = closure_of(&[["s", "p", "o"]]);
        assert!(!matches(
            &closure,
            vec![[blank("b"), ground("absent"), blank("c")]]
        ));
    }

    /// A miss says WHICH kind of miss it is, and the two are distinguishable.
    #[test]
    fn a_miss_names_the_orphan_or_the_joint_failure() {
        let closure = closure_of(&[["s1", "p", "o1"], ["s2", "p", "o2"]]);
        let Err(MissReason::NoCandidate(orphans)) = find_one(
            vec![[ground("s1"), ground("absent"), ground("o1")]],
            &closure,
        )
        .expect("within budget") else {
            panic!("a pattern with no candidate at all is NoCandidate");
        };
        assert_eq!(orphans.len(), 1);
        let Err(reason) = find_one(
            vec![
                [blank("b"), ground("p"), ground("o1")],
                [blank("b"), ground("p"), ground("o2")],
            ],
            &closure,
        )
        .expect("within budget") else {
            panic!("two nodes cannot satisfy one existential");
        };
        assert_eq!(reason, MissReason::NoConsistentMapping);
    }

    /// A PROJECTED variable enumerates, and it enumerates every distinct binding once.
    #[test]
    fn a_projected_variable_enumerates_its_bindings() {
        let closure = closure_of(&[["s1", "p", "o"], ["s2", "p", "o"], ["s1", "q", "o"]]);
        let rows = find_all(
            vec![[projected("x"), ground("p"), ground("o")]],
            &closure,
            &[VarKey::Projected("x".to_owned())],
        )
        .expect("within budget");
        assert_eq!(
            rows.into_iter().collect::<Vec<_>>(),
            vec![vec![iri("s1")], vec![iri("s2")]]
        );
    }

    /// An open predicate ranges over every bucket. Resolving an embedded
    /// endpoint must still preserve the first witness and deduplicate rows.
    #[test]
    fn a_resolved_triple_endpoint_preserves_predicate_and_witness_order() {
        let embedded_at = |object| TermValue::Triple {
            s: TermBox::new(iri("nested-subject")),
            p: TermBox::new(iri("nested-predicate")),
            o: TermBox::new(iri(object)),
        };
        let embedded = embedded_at("nested-object");
        let closure = Closure::of(vec![
            [iri("q-subject"), iri("q"), embedded.clone()],
            [iri("noise"), iri("a"), iri("other-object")],
            [iri("noise"), iri("p"), embedded_at("another-object")],
            [iri("first"), iri("p"), embedded.clone()],
            [iri("first"), iri("p"), embedded.clone()],
            [iri("last"), iri("p"), embedded],
        ]);
        let question = [
            projected("s"),
            projected("r"),
            Pat::Triple(Box::new([
                ground("nested-subject"),
                ground("nested-predicate"),
                projected("inner"),
            ])),
        ];
        let mut bound = Binding::new();
        bound.insert(VarKey::Projected("inner".to_owned()), iri("nested-object"));
        // The unrelated earlier predicate would exhaust this budget if visited.
        assert!(
            solve(
                std::slice::from_ref(&question),
                &closure,
                &mut bound,
                &mut 1,
                &mut Collect::First,
            )
            .expect("one visit suffices")
        );
        assert_eq!(bound[&VarKey::Projected("s".to_owned())], iri("first"));
        assert_eq!(bound[&VarKey::Projected("r".to_owned())], iri("p"));
        let rows = find_all(
            vec![question],
            &closure,
            &[VarKey::Projected("r".to_owned())],
        )
        .expect("within budget");
        assert_eq!(
            rows.into_iter().collect::<Vec<_>>(),
            vec![vec![iri("p")], vec![iri("q")]]
        );
    }

    /// Neither an open nor a resolved compound endpoint copies its ground
    /// prefix when candidate selection reaches it on each join branch.
    #[test]
    fn compound_endpoints_do_not_copy_their_ground_prefixes() {
        let closure = closure_of(&[
            ["s1", "p", "a1"],
            ["s1", "p", "a2"],
            ["s2", "p", "b1"],
            ["s2", "p", "b2"],
            ["s1", "q", "marker"],
            ["s2", "q", "marker"],
        ]);
        let vars = [VarKey::Projected("s".to_owned())];
        let query_bytes = |prefix_length, open| {
            let patterns = vec![
                [projected("s"), ground("q"), ground("marker")],
                [
                    projected("s"),
                    ground("p"),
                    Pat::Triple(Box::new([
                        ground(&"i".repeat(prefix_length)),
                        ground("p"),
                        if open {
                            projected("open")
                        } else {
                            ground("resolved")
                        },
                    ])),
                ],
            ];
            let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
            let rows = find_all(patterns, &closure, &vars).expect("within budget");
            let measured = window.close();
            assert!(rows.is_empty());
            measured.requested_bytes
        };
        for open in [true, false] {
            assert_eq!(query_bytes(64, open), query_bytes(64 * 1024, open));
        }
    }

    /// How many levels the depth tests below drive the search to.
    ///
    /// One level is one pattern, so this is a question of 25 000 triples. It is far past
    /// the depth call frames could reach on any stack this library runs on — roughly seven
    /// thousand on a native thread's 8 MiB, about eight times fewer on a `wasm32` module's
    /// 1 MiB, and fewer again on the thread the test harness spawns — so a search that went
    /// back to recursing would abort the process here rather than fail an assertion.
    const DEPTH: usize = 25_000;

    /// A closure of [`DEPTH`] triples, one per predicate `p0…`, all sharing `s` and `o`.
    ///
    /// Distinct predicates are the point: each index bucket holds exactly one candidate, so
    /// the search spends one budget unit per level and `MATCH_BUDGET` — five million — is
    /// nowhere near reached. The budget cannot stand in for a depth bound on this shape.
    fn deep_closure() -> Closure {
        Closure::of(
            (0..DEPTH)
                .map(|level| [iri("s"), iri(&format!("p{level}")), iri("o")])
                .collect(),
        )
    }

    /// [`DEPTH`] patterns matching [`deep_closure`], with `subject` in subject position.
    fn deep_patterns(subject: &Pat) -> Vec<PatTriple> {
        (0..DEPTH)
            .map(|level| {
                [
                    subject.clone(),
                    Pat::Ground(iri(&format!("p{level}"))),
                    ground("o"),
                ]
            })
            .collect()
    }

    /// A question is answered at a depth the call stack could not have held — CORRECTLY,
    /// and in each of the three directions an answer can go.
    ///
    /// One level of the search is one triple of the question, so a large conclusion is a
    /// deep search. Depth held in call frames is not an error a caller can catch: the
    /// process aborts, nothing unwinds, and a host embedding this library dies with it.
    #[test]
    fn a_deep_question_is_answered_rather_than_overflowing_the_stack() {
        let closure = deep_closure();

        // Ground: every level is present, so the question maps.
        assert!(matches(&closure, deep_patterns(&ground("s"))));

        // Existential: ONE node has to carry all 25 000 edges, so the binding made at the
        // first level must survive to the last — the mapping is not merely level-local.
        let binding = find_one(deep_patterns(&blank("b")), &closure)
            .expect("within budget")
            .expect("one node carries every edge");
        assert_eq!(
            binding.get(&VarKey::Blank {
                label: "b".to_owned(),
                scope: BlankScope::DEFAULT,
            }),
            Some(&iri("s")),
        );

        // A miss at the deepest level is diagnosed, not lost: the diagnosis re-runs the
        // search once per pattern, so it is 25 000 more searches.
        let mut missing = deep_patterns(&ground("s"));
        missing.push([ground("s"), ground("absent"), ground("o")]);
        let Err(MissReason::NoCandidate(orphans)) =
            find_one(missing, &closure).expect("within budget")
        else {
            panic!("the closure has no `absent` bucket at all");
        };
        assert_eq!(orphans, vec!["<s> <absent> <o>".to_owned()]);

        // And enumeration reaches the same depth: one mapping, so one row.
        let rows = find_all(
            deep_patterns(&projected("x")),
            &closure,
            &[VarKey::Projected("x".to_owned())],
        )
        .expect("within budget");
        assert_eq!(rows.into_iter().collect::<Vec<_>>(), vec![vec![iri("s")]]);
    }

    /// The budget is still the backstop against combinatorial blowup, and still an ERROR.
    ///
    /// Moving depth onto the heap removed a limit that was never a limit; it did not remove
    /// the one that is. A question whose branching factor is large exhausts the budget and
    /// says so, rather than returning "no" — "I stopped looking" is not "there is nothing".
    #[test]
    fn an_exploding_search_still_refuses_by_budget() {
        // 60 subjects each carrying `p`, and a question of 60 patterns whose subjects are
        // all distinct existentials over `p`: 60^60 mappings, none of which satisfies the
        // final pattern, so the search cannot stop early. The final pattern carries a
        // variable of its own so that `most_constrained_first` cannot hoist it to the front
        // and end the search before it branches.
        let closure = Closure::of(
            (0..60)
                .map(|node| [iri(&format!("s{node}")), iri("p"), iri("o")])
                .collect(),
        );
        let mut pats: Vec<PatTriple> = (0..60)
            .map(|slot| [blank(&format!("b{slot}")), ground("p"), ground("o")])
            .collect();
        pats.push([blank("last"), ground("absent"), ground("o")]);
        let refused = find_one(pats, &closure).expect_err("the budget stops it");
        assert!(
            matches!(refused, crate::EntailError::MatchBudget),
            "{refused}"
        );
    }

    /// The closure's membership test and its candidate index agree about what it holds.
    #[test]
    fn the_closure_holds_exactly_what_it_was_given() {
        let closure = closure_of(&[["s", "p", "o"], ["s", "p", "o"], ["s", "q", "o"]]);
        assert_eq!(closure.len(), 2, "a duplicate triple is one triple");
        assert!(closure.contains(&[iri("s"), iri("p"), iri("o")]));
        assert!(!closure.contains(&[iri("s"), iri("p"), iri("x")]));
    }
}

#[cfg(test)]
mod term_walk_tests {
    //! Unification and substitution against their recursive references, and at a
    //! hundred thousand levels on a 128 KiB thread.

    use core::convert::Infallible;
    use core::ops::ControlFlow;

    use purrdf_core::{TermBox, TermValue};

    use super::{Binding, substitute, try_unify};
    use crate::entails::pattern::term_walk_tests::{dismantle, generated_pat, pattern_chain};
    use crate::entails::pattern::{Pat, VarKey};

    fn reference_unify(
        pat: &Pat,
        ground: &TermValue,
        bound: &mut Binding,
        trail: &mut Vec<VarKey>,
    ) -> bool {
        match pat {
            Pat::Var(key) => {
                if let Some(previous) = bound.get(key) {
                    return previous == ground;
                }
                bound.insert(key.clone(), ground.clone());
                trail.push(key.clone());
                true
            }
            Pat::Triple(inner) => match ground {
                TermValue::Triple { s, p, o } => {
                    reference_unify(&inner[0], s, bound, trail)
                        && reference_unify(&inner[1], p, bound, trail)
                        && reference_unify(&inner[2], o, bound, trail)
                }
                _ => false,
            },
            Pat::Ground(term) => term == ground,
        }
    }

    fn reference_substitute(pat: &Pat, bound: &Binding) -> Option<TermValue> {
        match pat {
            Pat::Ground(term) => Some(term.clone()),
            Pat::Var(key) => bound.get(key).cloned(),
            Pat::Triple(inner) => Some(TermValue::Triple {
                s: TermBox::new(reference_substitute(&inner[0], bound)?),
                p: TermBox::new(reference_substitute(&inner[1], bound)?),
                o: TermBox::new(reference_substitute(&inner[2], bound)?),
            }),
        }
    }

    /// A binding of some of `pat`'s variables to small generated terms.
    fn partial_binding(pat: &Pat, seed: u64) -> Binding {
        let mut bound = Binding::new();
        let mut state = seed;
        let ControlFlow::Continue(()) = pat.visit(|pat| -> ControlFlow<Infallible> {
            if let Pat::Var(key) = pat
                && !purrdf_testkit::rng::splitmix64_next(&mut state).is_multiple_of(4)
            {
                let mut budget = 1;
                let value = purrdf_core::term_fixture::term_value(
                    &mut state,
                    purrdf_testkit::rng::splitmix64_next,
                    &mut budget,
                    purrdf_core::term_fixture::TermShape::Any,
                );
                bound.entry(key.clone()).or_insert(value);
            }
            ControlFlow::Continue(())
        });
        bound
    }

    /// Unification of every generated pattern against a generated ground term, and
    /// against the ground term its own substitution names, binds, trails and answers
    /// exactly as the recursive reference does; substitution answers what the reference
    /// does, an open position included.
    #[test]
    fn unification_and_substitution_agree_with_their_recursive_references() {
        let (mut unified, mut open) = (0, 0);
        for seed in 0..400_u64 {
            let pat = generated_pat(seed);
            let partial = partial_binding(&pat, seed);
            let substituted = substitute(&pat, &partial);
            assert_eq!(
                substituted,
                reference_substitute(&pat, &partial),
                "seed {seed}"
            );
            open += usize::from(substituted.is_none());
            let mut state = seed + 1_000;
            let mut budget = 8;
            let unrelated = purrdf_core::term_fixture::term_value(
                &mut state,
                purrdf_testkit::rng::splitmix64_next,
                &mut budget,
                purrdf_core::term_fixture::TermShape::Any,
            );
            for ground in substituted.iter().chain([&unrelated]) {
                let (mut bound, mut trail) = (Binding::new(), Vec::new());
                let (mut expected_bound, mut expected_trail) = (Binding::new(), Vec::new());
                let found = try_unify(&pat, ground, &mut bound, &mut trail);
                let expected =
                    reference_unify(&pat, ground, &mut expected_bound, &mut expected_trail);
                assert_eq!(found, expected, "seed {seed}");
                assert_eq!(bound, expected_bound, "seed {seed}");
                assert_eq!(trail, expected_trail, "seed {seed}");
                unified += usize::from(found);
            }
        }
        assert!(unified > 0, "some generated pair unifies");
        assert!(open > 0, "some substitution leaves a position open");
    }

    /// A pattern a hundred thousand levels deep is substituted, and unified with the
    /// term its substitution names, on a thread whose whole stack is 128 KiB.
    #[test]
    fn a_hundred_thousand_level_pattern_unifies_on_a_128_kib_thread() {
        const LEVELS: usize = 100_000;
        purrdf_stack::on_stack(128 * 1024, || {
            let pat = pattern_chain(LEVELS);
            let mut bound = Binding::new();
            bound.insert(
                VarKey::Projected("x".to_owned()),
                TermValue::iri("http://example.org/s"),
            );
            bound.insert(
                VarKey::Blank {
                    label: "b".to_owned(),
                    scope: purrdf_core::BlankScope::DEFAULT,
                },
                TermValue::iri("http://example.org/o"),
            );
            let ground = substitute(&pat, &bound).expect("every variable is bound");
            assert_eq!(ground, purrdf_core::term_fixture::triple_chain(LEVELS));
            let (mut fresh, mut trail) = (Binding::new(), Vec::new());
            assert!(try_unify(&pat, &ground, &mut fresh, &mut trail));
            assert_eq!(fresh, bound);
            assert_eq!(trail.len(), 2);
            dismantle(pat);
        })
        .expect("the thread starts");
    }
}
