// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The W3C entailment suites over closures that EntailKit computes.
//!
//! EntailKit materializes a graph. It does not decide a conclusion, so this module grades
//! what a closure holds and nothing else: an OWL 2 RL target is matched by
//! [`purrdf_entail::entails()`] under simple entailment, for which the closure is its own
//! closure, and a SPARQL case is evaluated under simple entailment over the closure, with
//! the regimes' restriction on what a variable binds to ([`crate::scoping`]). No PurRDF
//! rule runs on the EntailKit side.
//!
//! PurRDF's own closure is graded the same way beside it. A case both closures miss needs
//! a step beyond materialization; a case one of them misses is a difference between them.
//!
//! A SPARQL case that declares no regime EntailKit offers has no EntailKit closure. PurRDF's
//! side of such a case is the conformance caller's native OWL-Direct or RIF route.

use std::collections::BTreeSet;
use std::sync::Arc;

use ::entailkit::entailment::{Direction, Literal, Profile, Term, Triple};
use ::entailkit::{
    Cancellation, Engine, Evaluation, HostGrant, Input, Regime, ResourceEnvelope, ScopeGrant,
};
use purrdf_core::{
    BlankScope, CanonicalizationControl, RdfDataset, RdfDatasetBuilder, RdfTextDirection,
    TermFactory, TermValue,
};
use purrdf_entail::{
    EntailError, EntailmentOutcome, EntailmentWarrant, FrozenInstance, ImportMap, Materialization,
    Refutation, RuleId, explain_conclusion,
};

use crate::manifest::{SparqlTestCase, TestKind};
use crate::owl2_rl::{self, RlCase};
use crate::{compare, run, scoping};

/// The ceilings of every EntailKit run.
pub const CEILINGS: ResourceEnvelope = ResourceEnvelope {
    steps: 1 << 30,
    expanded_occurrences: 1 << 26,
    source_units: 1 << 24,
    ..ResourceEnvelope::UNBOUNDED
};

/// Why a closure, or a comparison against one, does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoClosure {
    /// The engine proved the graph inconsistent and returned no triples.
    Clash(String),
    /// The engine refused the graph or the ceilings.
    Refused(String),
    /// The run stopped at a ceiling.
    Stopped(String),
    /// The case has a form this comparison does not cover.
    Unsupported(String),
}

/// What one closure says about one case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Graded {
    /// The published result holds over the closure.
    Agrees,
    /// The published result does not hold over the closure.
    Differs(String),
    /// There was nothing to grade.
    NoClosure(NoClosure),
}

/// One case under both closures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The case name.
    pub name: String,
    /// The regime both closures were computed under, or `None` if EntailKit offers none
    /// of the regimes the case declares, so that no two closures are compared.
    pub regime: Option<Profile>,
    /// The case over the EntailKit closure.
    pub entailkit: Graded,
    /// The same grades, EntailKit first, where a variable may also bind to a node that a
    /// rule created. `None` where there are no two closures of a SPARQL case.
    pub unrestricted: Option<[Graded; 2]>,
    /// The case over PurRDF's closure. Where `regime` is `None`, this is the case over
    /// the augmentation of the native route that `native_step` names.
    pub purrdf: Graded,
    /// What PurRDF's full service answers the case with, beyond or beside its closure.
    pub native_step: String,
}

/// `premise` closed by EntailKit under `profile`.
///
/// # Errors
///
/// [`NoClosure`] when there is no checked closure to return.
pub fn close(premise: &RdfDataset, profile: Profile) -> Result<Arc<RdfDataset>, NoClosure> {
    let unsupported = |what: &str| Err(NoClosure::Unsupported(what.to_owned()));
    if premise.quads().any(|quad| quad.g.is_some()) {
        return unsupported("the premise has a named graph");
    }
    if premise.reifiers().next().is_some() || premise.annotations().next().is_some() {
        return unsupported("the premise has a reifier or an annotation");
    }
    close_triples(&statements(premise), profile)
}

/// The triples of `graph` in its own order.
fn statements(graph: &RdfDataset) -> Vec<[TermValue; 3]> {
    graph
        .quads()
        .map(|quad| [quad.s, quad.p, quad.o].map(|id| graph.term_value(id)))
        .collect()
}

/// `triples`, as one graph, closed by EntailKit under `profile`.
fn close_triples(
    triples: &[[TermValue; 3]],
    profile: Profile,
) -> Result<Arc<RdfDataset>, NoClosure> {
    let unsupported = |what: &str| Err(NoClosure::Unsupported(what.to_owned()));
    let owned: Vec<[TermValue; 3]> = triples
        .iter()
        .map(|triple| triple.clone().map(scoped))
        .collect();
    let mut graph = Vec::with_capacity(owned.len());
    for [s, p, o] in &owned {
        let (Some(subject), Some(predicate), Some(object)) = (borrow(s), p.as_iri(), borrow(o))
        else {
            return unsupported("the premise has a triple term");
        };
        graph.push(Triple {
            subject,
            predicate,
            object,
        });
    }

    let engine = Engine::new(HostGrant {
        resource: CEILINGS,
        scopes: ScopeGrant::Any,
    });
    let regime = Regime {
        profile,
        resource: CEILINGS,
    };
    let done = engine.materialize(&graph, &regime, &Cancellation::new());
    if let Input::Invalid(rejection) = &done.report.input {
        return Err(NoClosure::Refused(rejection.to_string()));
    }
    if done.report.evaluation != Evaluation::Completed {
        return Err(NoClosure::Stopped(format!(
            "{:?}: {:?}",
            done.report.evaluation, done.report.unfinished
        )));
    }
    let certificate = done
        .certificate
        .as_ref()
        .ok_or_else(|| NoClosure::Refused("a completed run has no certificate".to_owned()))?;
    engine
        .verify_closure(certificate)
        .map_err(|error| NoClosure::Refused(format!("the certificate fails: {error:?}")))?;
    if let Some(clash) = &done.report.clash {
        return Err(NoClosure::Clash(format!("{:?}", clash.rule)));
    }
    let triples = done
        .triples
        .as_ref()
        .ok_or_else(|| NoClosure::Refused("a completed run has no triples".to_owned()))?;
    rebuild(triples.iter()).map_err(NoClosure::Refused)
}

/// `value` with its blank-node scope written into the label, so two nodes that differ only
/// in scope stay two nodes in an engine that has labels alone.
#[must_use]
pub fn scoped(value: TermValue) -> TermValue {
    match value {
        TermValue::Blank { label, scope } => TermValue::Blank {
            label: format!("s{}_{label}", scope.ordinal()),
            scope: BlankScope::DEFAULT,
        },
        other => other,
    }
}

fn borrow(value: &TermValue) -> Option<Term<'_>> {
    Some(match value {
        TermValue::Iri(iri) => Term::Iri(iri),
        TermValue::Blank { label, .. } => Term::Blank(label),
        TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        } => Term::Literal(Literal {
            lexical: lexical_form,
            datatype,
            language: language.as_deref(),
            direction: direction.map(|direction| match direction {
                RdfTextDirection::Ltr => Direction::LeftToRight,
                RdfTextDirection::Rtl => Direction::RightToLeft,
            }),
        }),
        TermValue::Triple { .. } => return None,
    })
}

fn rebuild<'a>(triples: impl Iterator<Item = Triple<'a>>) -> Result<Arc<RdfDataset>, String> {
    let mut b = RdfDatasetBuilder::new();
    let intern = |b: &mut RdfDatasetBuilder, term: Term<'_>| {
        let value = match term {
            Term::Iri(iri) => TermValue::iri(iri),
            Term::Blank(label) => TermValue::blank(label),
            Term::Literal(literal) => TermValue::Literal {
                lexical_form: literal.lexical.to_owned(),
                datatype: literal.datatype.to_owned(),
                language: literal.language.map(str::to_ascii_lowercase),
                direction: literal.direction.map(|direction| match direction {
                    Direction::LeftToRight => RdfTextDirection::Ltr,
                    Direction::RightToLeft => RdfTextDirection::Rtl,
                }),
            },
            Term::Triple(_) | Term::Built(_) => {
                return Err("the closure has a triple term".to_owned());
            }
        };
        b.intern_value(&value).map_err(|error| error.to_string())
    };
    for triple in triples {
        let s = intern(&mut b, triple.subject)?;
        let p = intern(&mut b, Term::Iri(triple.predicate))?;
        let o = intern(&mut b, triple.object)?;
        b.push_quad(s, p, o, None)
            .map_err(|error| error.to_string())?;
    }
    b.freeze().map_err(|error| error.to_string())
}

/// PurRDF's closure of `premise` under the regime `profile` names.
fn close_natively(premise: &RdfDataset, profile: Profile) -> Result<Arc<RdfDataset>, NoClosure> {
    let plan = match profile {
        Profile::Simple => Materialization::Simple,
        Profile::Rdf => Materialization::Rdf,
        Profile::Rdfs => Materialization::Rdfs,
        Profile::D => Materialization::D,
        Profile::OwlRl => Materialization::OwlRl,
        other => {
            return Err(NoClosure::Unsupported(format!(
                "{other:?} has no twin here"
            )));
        }
    };
    match purrdf_entail::materialize(premise, plan) {
        Ok((closure, _)) => Ok(closure),
        Err(EntailError::Inconsistent(run)) => Err(NoClosure::Clash(format!("{run:?}"))),
        Err(error) => Err(NoClosure::Refused(error.to_string())),
    }
}

/// Why `target` does not map into `closure`, or `None` where it does.
///
/// Simple entailment runs no rule and none of the further steps of
/// [`purrdf_entail::entails()`], so the one inference is the choice of a term for each blank
/// node of the target. The premise's imports are merged before it is closed, so their
/// `owl:imports` triples are left out here, where they would be resolved a second time.
///
/// # Errors
///
/// [`NoClosure::Unsupported`] where the target has a form this match does not read, and
/// [`NoClosure::Stopped`] where the search did not finish.
fn missing(target: &RdfDataset, closure: &RdfDataset) -> Result<Option<String>, NoClosure> {
    let unsupported = |what: &str| Err(NoClosure::Unsupported(what.to_owned()));
    if target.quads().any(|quad| quad.g.is_some()) {
        return unsupported("the target has a named graph");
    }
    if target.reifiers().next().is_some() || target.annotations().next().is_some() {
        return unsupported("the target has a reifier or an annotation");
    }
    let imports = TermValue::iri(purrdf_iri::vocab::owl::IMPORTS);
    if statements(target).iter().any(|[_, p, _]| *p == imports) {
        return unsupported("the target states an import");
    }
    let mut closure = statements(closure);
    closure.retain(|[_, p, _]| *p != imports);
    let closure = graph_of(&closure).map_err(NoClosure::Refused)?;
    let simple = purrdf_entail::Regime::Simple;
    match purrdf_entail::entails(&closure, target, simple, &ImportMap::default()) {
        Ok(found) => match found.outcome() {
            EntailmentOutcome::Entailed(_) => Ok(None),
            EntailmentOutcome::NotEntailed(miss) => Ok(Some(miss.summary())),
            EntailmentOutcome::Undecided(why) => Err(NoClosure::Stopped(format!("{why:?}"))),
        },
        Err(error) => Err(NoClosure::Stopped(error.to_string())),
    }
}

/// Grade an OWL 2 RL case under both closures of its premise.
///
/// The premise is merged with its imports once, and both engines close that one graph. A
/// positive case agrees when the target maps into the closure, a negative one when an
/// exhaustive search finds no mapping.
///
/// # Errors
///
/// Returns a message if a document does not parse or an import does not resolve.
pub fn grade_owl_rl(case: &RlCase, imports: &ImportMap) -> Result<Row, String> {
    let (premise, target, own) = owl2_rl::documents(case, imports)?;
    let merged = purrdf_entail::resolve_imports(&premise, &own).map_err(|e| e.to_string())?;
    let premise = merged.unwrap_or(premise);
    let grade = |closure: Result<Arc<RdfDataset>, NoClosure>| {
        let closure = match closure {
            Ok(closure) => closure,
            Err(why) => return Graded::NoClosure(why),
        };
        match (missing(&target, &closure), case.direction.expects_match()) {
            (Ok(None), true) | (Ok(Some(_)), false) => Graded::Agrees,
            (Ok(Some(miss)), true) => Graded::Differs(miss),
            (Ok(None), false) => {
                Graded::Differs("the closure holds a published non-conclusion".to_owned())
            }
            (Err(why), _) => Graded::NoClosure(why),
        }
    };
    let native_step = match owl2_rl::certify(case, imports) {
        Ok(certificate) => certificate.mechanism().as_str().to_owned(),
        Err(why) => format!("refused: {why}"),
    };
    Ok(Row {
        name: case.name.clone(),
        native_step,
        regime: Some(Profile::OwlRl),
        unrestricted: None,
        entailkit: grade(close(&premise, Profile::OwlRl)),
        purrdf: grade(close_natively(&premise, Profile::OwlRl)),
    })
}

/// An assumption added to a premise, and what EntailKit concludes from the two together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assumed {
    /// The triples added to the premise.
    pub added: Vec<[TermValue; 3]>,
    /// Whether the run establishes the step.
    pub established: bool,
    /// How many controls missed. Each removes one axiom or body atom the step depends on,
    /// closes what is left and finds the step not established.
    pub controls: usize,
    /// How many controls EntailKit refused as input. They say nothing about the step.
    pub refused: usize,
}

/// The steps beyond materialization that decide one positive OWL 2 RL case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Beyond {
    /// One refutation for each negative fact the target states.
    pub refuted: Vec<Assumed>,
    /// One frozen instance for each implication of each axiom the target states.
    pub frozen: Vec<Assumed>,
}

/// Decide a positive case that neither closure holds, by refutation or by generalization
/// on constants, with EntailKit running every closure.
///
/// PurRDF reads the target: its warrant names each negative fact and its negation, or each
/// axiom with its frozen body and head, and [`purrdf_entail::verify`] checks that they cover
/// the target. Those are the obligations and nothing more. EntailKit then has to discharge
/// each one: the premise alone must close without a clash, the premise with a negation must
/// clash, and the premise with a frozen body must hold the head. Every other triple of the
/// target must be in EntailKit's closure of the premise.
///
/// # Errors
///
/// Returns a message where an obligation is missing or EntailKit does not discharge it.
pub fn grade_beyond_closure(case: &RlCase, imports: &ImportMap) -> Result<Beyond, String> {
    let (premise, target, own) = owl2_rl::documents(case, imports)?;
    let certificate = purrdf_entail::entails(&premise, &target, purrdf_entail::Regime::OwlRl, &own)
        .map_err(|error| error.to_string())?;
    let warrant = certificate
        .warrant()
        .ok_or_else(|| "the target is not established".to_owned())?;
    let merged = purrdf_entail::resolve_imports(&premise, &own).map_err(|e| e.to_string())?;
    let premise = merged.unwrap_or(premise);
    if !purrdf_entail::verify(warrant, &premise, &target) {
        return Err("the warrant does not cover the target".to_owned());
    }
    let asserted = statements(&premise);
    let closure = close(&premise, Profile::OwlRl)
        .map_err(|why| format!("the premise alone does not close: {why:?}"))?;
    let held: BTreeSet<[TermValue; 3]> = statements(&closure).into_iter().collect();
    let holds = |triple: &[TermValue; 3]| held.contains(&triple.clone().map(scoped));

    let mut found = Beyond {
        refuted: Vec::new(),
        frozen: Vec::new(),
    };
    match warrant {
        EntailmentWarrant::Refutation(warrant) => {
            let rest = warrant
                .residual_witnesses(&target)
                .ok_or_else(|| "the warrant does not cover the target".to_owned())?;
            if let Some(missing) = rest.iter().find(|triple| !holds(triple)) {
                return Err(format!("the closure does not hold {missing:?}"));
            }
            for refutation in warrant.refutations() {
                found.refuted.push(refute(&asserted, refutation)?);
            }
        }
        EntailmentWarrant::Freeze(warrant) => {
            let axioms: Vec<_> = warrant
                .generalizations()
                .iter()
                .map(|general| general.axiom().clone())
                .collect();
            let rest = statements(&target)
                .into_iter()
                .filter(|triple| !axioms.contains(triple))
                .find(|triple| !holds(triple));
            if let Some(missing) = rest {
                return Err(format!("the closure does not hold {missing:?}"));
            }
            for general in warrant.generalizations() {
                if let Some(missing) = general.typings().iter().find(|triple| !holds(triple)) {
                    return Err(format!("the closure does not hold {missing:?}"));
                }
                for instance in general.instances() {
                    found.frozen.push(freeze(&asserted, instance)?);
                }
            }
        }
        other => {
            return Err(format!(
                "{} is neither a refutation nor a generalization",
                other.mechanism().as_str()
            ));
        }
    }
    Ok(found)
}

/// `base` without its triple at `index`, and with `added`.
fn with_assumption(
    base: &[[TermValue; 3]],
    without: Option<usize>,
    added: &[[TermValue; 3]],
) -> Vec<[TermValue; 3]> {
    base.iter()
        .enumerate()
        .filter(|(index, _)| Some(*index) != without)
        .map(|(_, triple)| triple.clone())
        .chain(added.iter().cloned())
        .collect()
}

/// One axiom, and the premise triples that are left without it.
type Removal = ([TermValue; 3], Vec<[TermValue; 3]>);

/// Each axiom of `triples`, and what is left without it.
///
/// An axiom is a triple that no other triple reaches through a blank node. It takes with it
/// the blank-node description that only it reaches: a restriction without one of its triples
/// is no other axiom, and a triple such as its `rdf:type` can be there without any rule
/// reading it. This is the unit in which [`Refutation::premises`] is irreducible.
fn without_each_axiom(triples: &[[TermValue; 3]]) -> Result<Vec<Removal>, String> {
    let blank = |term: &TermValue| matches!(term, TermValue::Blank { .. });
    let described: BTreeSet<&TermValue> = triples
        .iter()
        .filter(|[s, _, o]| blank(o) && s != o)
        .map(|[_, _, o]| o)
        .collect();
    let (scaffolding, axioms): (Vec<_>, Vec<_>) = triples
        .iter()
        .partition(|[subject, _, _]| described.contains(subject));
    let carried = |axioms: &[&[TermValue; 3]]| {
        let mut kept: Vec<[TermValue; 3]> = axioms.iter().copied().cloned().collect();
        let mut next = 0;
        while next < kept.len() {
            let object = kept[next][2].clone();
            next += 1;
            for triple in &scaffolding {
                if triple[0] == object && !kept.contains(triple) {
                    kept.push((*triple).clone());
                }
            }
        }
        kept
    };
    if carried(&axioms).len() != triples.len() {
        return Err("a blank-node description belongs to no axiom".to_owned());
    }
    Ok((0..axioms.len())
        .map(|index| {
            let mut rest = axioms.clone();
            let axiom = rest.remove(index);
            (axiom.clone(), carried(&rest))
        })
        .collect())
}

/// Run `refutation` in EntailKit over the whole premise. The controls remove, one at a time,
/// each premise axiom PurRDF found the clash to need, from that needed set alone.
fn refute(asserted: &[[TermValue; 3]], refutation: &Refutation) -> Result<Assumed, String> {
    let added = refutation.fact().negation();
    let clashes = |triples: &[[TermValue; 3]]| match close_triples(triples, Profile::OwlRl) {
        Err(NoClosure::Clash(_)) => Ok(true),
        Ok(_) => Ok(false),
        Err(other) => Err(other),
    };
    let failed = |why: NoClosure| format!("{why:?}");
    let established = clashes(&with_assumption(asserted, None, &added)).map_err(failed)?;
    if !refutation.is_irreducible() {
        return Err("PurRDF did not finish reducing the cited premises".to_owned());
    }
    let needed = statements(refutation.premises());
    if !clashes(&with_assumption(&needed, None, &added)).map_err(failed)? {
        return Err(format!("the cited premises do not clash with {added:?}"));
    }
    let (mut controls, mut refused) = (0, 0);
    for (axiom, rest) in &without_each_axiom(&needed)? {
        match clashes(&with_assumption(rest, None, &added)) {
            Ok(false) => controls += 1,
            Ok(true) => return Err(format!("the clash does not need {axiom:?}")),
            // A list with a cell removed is no input, so this removal was not tested.
            Err(NoClosure::Refused(_)) => refused += 1,
            Err(other) => return Err(failed(other)),
        }
    }
    Ok(Assumed {
        added,
        established,
        controls,
        refused,
    })
}

/// Run one frozen instance in EntailKit. The constants must be distinct and absent from the
/// premise, or the head would say something of particular nodes and generalize to nothing.
/// The controls remove each atom of the body.
fn freeze(asserted: &[[TermValue; 3]], instance: &FrozenInstance) -> Result<Assumed, String> {
    let constants: BTreeSet<TermValue> = instance.constants().iter().cloned().map(scoped).collect();
    let known: BTreeSet<TermValue> = asserted.iter().flatten().cloned().map(scoped).collect();
    if constants.len() != instance.constants().len() || !constants.is_disjoint(&known) {
        return Err("a frozen constant is repeated or occurs in the premise".to_owned());
    }
    let head = instance.head().clone().map(scoped);
    let derives = |body: &[[TermValue; 3]]| {
        close_triples(&with_assumption(asserted, None, body), Profile::OwlRl)
            .map(|closure| statements(&closure).contains(&head))
            .map_err(|why| format!("{why:?}"))
    };
    let body = instance.body();
    for index in 0..body.len() {
        if derives(&with_assumption(body, Some(index), &[]))? {
            return Err(format!("the head does not need {:?}", body[index]));
        }
    }
    Ok(Assumed {
        added: body.to_vec(),
        established: derives(body)?,
        controls: body.len(),
        refused: 0,
    })
}

/// The regime a SPARQL case is compared under: the first regime in the order RDFS, OWL 2 RL,
/// RDF, D, Simple that the case declares and EntailKit offers.
///
/// The conformance caller prefers OWL-Direct where a case declares it, which is no
/// materialization and so has no closure to compare. Such a case is compared under another
/// regime it declares. OWL 2 RL is a partial rule table for the RDF-Based semantics, so a
/// published answer that needs more than the table is a miss of both closures.
#[must_use]
pub fn offered(case: &SparqlTestCase) -> Option<Profile> {
    use purrdf_entail::Regime as Declared;
    [
        (Declared::Rdfs, Profile::Rdfs),
        (Declared::OwlRl, Profile::OwlRl),
        (Declared::Rdf, Profile::Rdf),
        (Declared::D, Profile::D),
        (Declared::Simple, Profile::Simple),
    ]
    .into_iter()
    .find_map(|(declared, profile)| case.declared_regimes.contains(&declared).then_some(profile))
}

/// Grade a SPARQL entailment case over both closures of its data.
///
/// A case that declares no regime EntailKit offers has [`NoClosure`] on the EntailKit side.
/// PurRDF's side is graded through [`run::run`], which takes the case's OWL-Direct or RIF
/// route; a refusal by that route is [`Graded::Differs`] with its message.
///
/// # Errors
///
/// Returns a message if the case is no query evaluation or a fixture does not load.
pub fn grade_sparql(
    case: &SparqlTestCase,
    control: &mut CanonicalizationControl<'_>,
) -> Result<Row, String> {
    if case.kind != TestKind::QueryEval {
        return Err(format!("{} is no query evaluation", case.iri));
    }
    let row = |regime, entailkit, purrdf| Row {
        name: case.name.clone(),
        regime,
        entailkit,
        unrestricted: None,
        purrdf,
        native_step: match case.regime {
            Some(purrdf_entail::Regime::OwlDirect) => "materialize_dl_reported".to_owned(),
            Some(purrdf_entail::Regime::Rif) => "materialize_rif".to_owned(),
            Some(regime) => format!("materialize {}", regime.name()),
            None => "none".to_owned(),
        },
    };
    let Some(profile) = offered(case) else {
        let why = NoClosure::Unsupported(format!("declares only {:?}", case.declared_regimes));
        let none = Graded::NoClosure(why);
        let native = match case.regime {
            Some(purrdf_entail::Regime::OwlDirect | purrdf_entail::Regime::Rif) => {
                grade_run(case, run::run(case, None), control)?
            }
            _ => none.clone(),
        };
        return Ok(row(None, none, native));
    };
    let sides = answer_both(case, profile)?;
    let mut grade = |outcome: Answered| match outcome {
        Ok(outcome) => grade_outcome(case, outcome, control),
        Err(why) => Graded::NoClosure(why),
    };
    let [entailkit, purrdf] = sides.map(|side| (grade(side.restricted), grade(side.unrestricted)));
    let mut graded = row(Some(profile), entailkit.0, purrdf.0);
    graded.unrestricted = Some([entailkit.1, purrdf.1]);
    Ok(graded)
}

/// What a query answers over a closure, or why there is no closure.
type Answered = Result<Result<run::RunOutcome, run::RunFailure>, NoClosure>;

/// One case's answers over one closure.
#[derive(Debug)]
pub struct Answers {
    /// With each variable held to the terms of the data and the vocabulary.
    pub restricted: Answered,
    /// With every term of the closure open to a variable.
    pub unrestricted: Answered,
}

/// The answers of `case` over EntailKit's closure and over PurRDF's, in that order.
///
/// # Errors
///
/// Returns a message if a fixture does not load.
pub fn answer_both(case: &SparqlTestCase, profile: Profile) -> Result<[Answers; 2], String> {
    let text = std::fs::read_to_string(&case.query).map_err(|e| e.to_string())?;
    let mut asserted = case.clone();
    asserted.regime = None;
    let data = run::query_eval_dataset(&asserted, &text).map_err(|e| e.message)?;
    let native = scoping::blank_nodes(&data);
    // EntailKit has labels alone, so its closure holds each node under its scoped label.
    let labelled = native.iter().cloned().map(scoped).collect();
    let answer = |closure: Result<Arc<RdfDataset>, NoClosure>, scope: BTreeSet<TermValue>| {
        let scope = Arc::new(scope);
        Answers {
            restricted: closure
                .clone()
                .map(|closure| scoping::evaluate_in_scope(case, &text, &closure, &scope)),
            unrestricted: closure.map(|closure| run::evaluate_query(case, &text, &closure, None)),
        }
    };
    Ok([
        answer(close(&data, profile), labelled),
        answer(close_natively(&data, profile), native),
    ])
}

/// Grade a SPARQL entailment case through the conformance caller itself: [`run::run`]
/// builds the dataset the caller evaluates, and [`compare::compare`] grades the outcome.
///
/// This runs no closure of its own, so it is the reference for the closure columns of
/// [`grade_sparql`].
pub fn grade_caller(case: &SparqlTestCase, control: &mut CanonicalizationControl<'_>) -> Graded {
    grade_outcome(case, run::run(case, None), control)
}

/// What `outcome` says about `case`.
fn grade_outcome(
    case: &SparqlTestCase,
    outcome: Result<run::RunOutcome, run::RunFailure>,
    control: &mut CanonicalizationControl<'_>,
) -> Graded {
    match outcome {
        Err(failure) => Graded::Differs(failure.message),
        Ok(outcome) => match compare::compare(case, &outcome, control) {
            Ok(()) => Graded::Agrees,
            Err(error) => Graded::Differs(error.to_string()),
        },
    }
}

/// [`grade_outcome`] for a run that reads its own fixtures: one it cannot read is an error
/// and no grade.
fn grade_run(
    case: &SparqlTestCase,
    outcome: Result<run::RunOutcome, run::RunFailure>,
    control: &mut CanonicalizationControl<'_>,
) -> Result<Graded, String> {
    match outcome {
        Err(failure) if failure.stage == run::RunStage::Setup => Err(failure.message),
        outcome => Ok(grade_outcome(case, outcome, control)),
    }
}

/// A case established by the closure of its premise and one checked step beyond it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Supported {
    /// What established the case: the mechanism of a public warrant, or the extension rule.
    pub mechanism: String,
    /// The closure triples the step reads, each one held by EntailKit's closure.
    pub support: Vec<[TermValue; 3]>,
    /// The triples the step adds to that closure.
    pub added: Vec<[TermValue; 3]>,
    /// How many premise axioms the step misses without, when one of them is removed.
    pub controls: usize,
    /// How many removals left a premise the step could not be run on. They say nothing
    /// about it.
    pub refused: usize,
}

/// A graph of `triples`.
fn graph_of(triples: &[[TermValue; 3]]) -> Result<Arc<RdfDataset>, String> {
    let mut b = RdfDatasetBuilder::new();
    for triple in triples {
        let mut ids = Vec::with_capacity(3);
        for term in triple {
            ids.push(b.intern_value(term).map_err(|error| error.to_string())?);
        }
        b.push_quad(ids[0], ids[1], ids[2], None)
            .map_err(|error| error.to_string())?;
    }
    b.freeze().map_err(|error| error.to_string())
}

/// Why a step beyond the closure gives no result.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Decline {
    /// The step ran, and what it needs is not there.
    Missed(String),
    /// The step could not be run or checked, so it says nothing about the case.
    Failed(String),
}

impl Decline {
    fn into_message(self) -> String {
        match self {
            Self::Missed(why) | Self::Failed(why) => why,
        }
    }
}

/// EntailKit's OWL 2 RL closure of `asserted`, as triples.
fn closed(asserted: &[[TermValue; 3]]) -> Result<Vec<[TermValue; 3]>, Decline> {
    close_triples(asserted, Profile::OwlRl)
        .map(|closure| statements(&closure))
        .map_err(|why| Decline::Failed(format!("the premise does not close: {why:?}")))
}

/// Refuse unless `closure` holds every triple of `support`, and `target` without `settled`
/// maps into `closure` with `added`.
fn conclude(
    target: &RdfDataset,
    settled: &[[TermValue; 3]],
    mut closure: Vec<[TermValue; 3]>,
    support: &[[TermValue; 3]],
    added: &[[TermValue; 3]],
) -> Result<(), Decline> {
    let scoped_triple = |triple: &[TermValue; 3]| triple.clone().map(scoped);
    let held: BTreeSet<&[TermValue; 3]> = closure.iter().collect();
    if let Some(absent) = support.iter().find(|t| !held.contains(&scoped_triple(t))) {
        return Err(Decline::Missed(format!(
            "the closure does not hold {absent:?}"
        )));
    }
    closure.extend(added.iter().map(scoped_triple));
    let mut rest = statements(target);
    rest.retain(|triple| !settled.contains(triple));
    let graph = |triples: &[_]| graph_of(triples).map_err(Decline::Failed);
    match missing(&*graph(&rest)?, &*graph(&closure)?) {
        Ok(None) => Ok(()),
        Ok(Some(miss)) => Err(Decline::Missed(miss)),
        Err(why) => Err(Decline::Failed(format!("{why:?}"))),
    }
}

/// A step beyond the closure of `asserted` that establishes `target`, with no controls run.
type Step = fn(&[[TermValue; 3]], &RdfDataset) -> Result<Supported, Decline>;

/// Run `step` over the premise of `case`, then again without each premise axiom. Every
/// support triple must be lost, and the step must miss, for some removed axiom. A removal
/// that leaves a premise the step cannot run on is counted apart and settles nothing.
fn with_controls(case: &RlCase, imports: &ImportMap, step: Step) -> Result<Supported, String> {
    let (premise, target, own) = owl2_rl::documents(case, imports)?;
    let merged = purrdf_entail::resolve_imports(&premise, &own).map_err(|e| e.to_string())?;
    let asserted = statements(&merged.unwrap_or(premise));
    let mut found = step(&asserted, &target).map_err(Decline::into_message)?;
    let mut lost = BTreeSet::new();
    for (_, rest) in without_each_axiom(&asserted)? {
        match step(&rest, &target) {
            Ok(_) => continue,
            Err(Decline::Missed(_)) => found.controls += 1,
            Err(Decline::Failed(_)) => {
                found.refused += 1;
                continue;
            }
        }
        let held: BTreeSet<_> = closed(&rest)
            .map_err(Decline::into_message)?
            .into_iter()
            .collect();
        lost.extend(
            (0..found.support.len())
                .filter(|&index| !held.contains(&found.support[index].clone().map(scoped))),
        );
    }
    if found.support.is_empty() || lost.len() != found.support.len() {
        return Err(format!(
            "removing a premise axiom loses {} of {} support triples",
            lost.len(),
            found.support.len()
        ));
    }
    Ok(found)
}

/// Establish a case by a reflexivity, comprehension or data-range warrant of the public
/// entailment call.
///
/// The public verifier has to accept the warrant. EntailKit's closure of the premise has to
/// hold every triple the warrant cites, and the whole target has to map into that closure
/// with the triples the warrant licenses. A data-range warrant licenses the range axioms it
/// names and adds nothing.
///
/// # Errors
///
/// Returns a message where a check fails, where the warrant is another mechanism, or where
/// the support does not depend on the premise.
pub fn grade_by_public_operations(case: &RlCase, imports: &ImportMap) -> Result<Supported, String> {
    with_controls(case, imports, |asserted, target| {
        let failed = |why: String| Decline::Failed(why);
        let premise = graph_of(asserted).map_err(failed)?;
        let certificate = purrdf_entail::entails(
            &premise,
            target,
            purrdf_entail::Regime::OwlRl,
            &ImportMap::default(),
        )
        .map_err(|error| failed(error.to_string()))?;
        let warrant = certificate
            .warrant()
            .ok_or_else(|| Decline::Missed("the target is not established".to_owned()))?;
        if !purrdf_entail::verify(warrant, &premise, target) {
            return Err(failed("the warrant does not verify".to_owned()));
        }
        let (support, added, settled) = match warrant {
            EntailmentWarrant::Reflexivity(w) => {
                (w.licences().to_vec(), w.minted().to_vec(), Vec::new())
            }
            EntailmentWarrant::Comprehension(w) => {
                (w.licences().to_vec(), w.minted().to_vec(), Vec::new())
            }
            EntailmentWarrant::DataRange(w) => (
                w.containments()
                    .iter()
                    .flat_map(|containment| containment.declarations().iter().cloned())
                    .collect(),
                Vec::new(),
                w.containments()
                    .iter()
                    .map(|containment| containment.axiom().clone())
                    .collect(),
            ),
            other => {
                return Err(failed(format!(
                    "{} is not covered",
                    other.mechanism().as_str()
                )));
            }
        };
        conclude(target, &settled, closed(asserted)?, &support, &added)?;
        Ok(Supported {
            mechanism: warrant.mechanism().as_str().to_owned(),
            support,
            added,
            controls: 0,
            refused: 0,
        })
    })
}

/// Establish a case by PurRDF's extension rule `ext-eq-diff-sym`, which is in no OWL 2 RL
/// table.
///
/// Each `owl:differentFrom` triple that the target states and EntailKit's closure lacks is
/// derived from its reverse alone. The derivation has to check, and to cite that rule and no
/// other. EntailKit's closure has to hold the reverse, and the whole target has to map into
/// that closure with the derived triples.
///
/// # Errors
///
/// Returns a message where a check fails, or where the support does not depend on the premise.
pub fn grade_by_extension(case: &RlCase, imports: &ImportMap) -> Result<Supported, String> {
    with_controls(case, imports, |asserted, target| {
        let failed = |why: String| Decline::Failed(why);
        let closure = closed(asserted)?;
        let different = TermValue::iri(purrdf_iri::vocab::owl::DIFFERENT_FROM);
        let (mut support, mut added) = (Vec::new(), Vec::new());
        for triple in statements(target) {
            let [s, p, o] = &triple;
            if *p != different || closure.contains(&triple.clone().map(scoped)) {
                continue;
            }
            let reverse = [o.clone(), p.clone(), s.clone()];
            let proof = explain_conclusion(
                &*graph_of(std::slice::from_ref(&reverse)).map_err(failed)?,
                purrdf_entail::Regime::OwlRl,
                None,
                s,
                p,
                o,
            )
            .map_err(|error| failed(error.to_string()))?;
            proof.check().map_err(|error| failed(error.to_string()))?;
            if proof.is_asserted() || proof.rules() != [RuleId::ExtEqDiffSym] {
                return Err(failed(format!("the derivation cites {:?}", proof.rules())));
            }
            support.push(reverse);
            added.push(triple);
        }
        if added.is_empty() {
            return Err(failed(
                "the target states no owl:differentFrom the closure lacks".to_owned(),
            ));
        }
        conclude(target, &[], closure, &support, &added)?;
        Ok(Supported {
            mechanism: RuleId::ExtEqDiffSym.as_str().to_owned(),
            support,
            added,
            controls: 0,
            refused: 0,
        })
    })
}

#[cfg(test)]
mod rebuild_tests {
    use ::entailkit::entailment::{Built, Term, Triple};

    use super::rebuild;

    /// A triple whose object is a term of the given form, with a fixed subject and predicate.
    fn with_object(object: Term<'_>) -> Triple<'_> {
        Triple {
            subject: Term::Iri("http://example.org/s"),
            predicate: "http://example.org/p",
            object,
        }
    }

    #[test]
    fn a_built_term_is_refused_and_an_ordinary_object_rebuilds() {
        let inner = with_object(Term::Iri("http://example.org/o"));
        let built = with_object(Term::Built(Built {
            within: &inner,
            depth: 0,
            node: "b",
        }));
        assert_eq!(
            rebuild(std::iter::once(built)).err().as_deref(),
            Some("the closure has a triple term"),
        );
        let ordinary = with_object(Term::Iri("http://example.org/o"));
        assert!(rebuild(std::iter::once(ordinary)).is_ok());
    }
}
