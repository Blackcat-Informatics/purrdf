// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The VM against the recursive tree walk it replaces, and the VM at depths the walk
//! could not reach.
//!
//! [`Walker`] is the tree walk, kept here as the reference: one recursive call per
//! node, evaluating operands in the order the operator's semantics names, over the same
//! operator helpers the VM calls. The differential tests run both over every expression
//! attached to a node of every query the repository's SPARQL suites parse, and over
//! generated expressions, on twin contexts, and require the same value or the same
//! error for every row, the same scratch bytes minted, the same charge calls in the
//! same order, and the same random and blank-node state afterwards.

use std::sync::Arc;

use purrdf_core::{BlankScope, DatasetView, RdfDataset, RdfDatasetBuilder, RdfLiteral, TermValue};
use purrdf_sparql_algebra::{
    ArithmeticOperator, Child, Expression, Function, GraphPattern, Literal, NamedNode,
    NamedNodePattern, NonEmpty, TermPattern, TriplePattern, Variable,
};
use purrdf_testkit::rng::{LCG64_MMIX_INCREMENT, lcg64_next};

use super::compile::is_triple_constructor;
use super::{ExprProgram, Linked};
use crate::DetHashMap;
use crate::error::EvalError;
use crate::eval::EvalCtx;
use crate::expr as helpers;
use crate::scratch::SolutionTerm;
use crate::solution::VarSchema;

use purrdf_iri::vocab::rdf::LANG_STRING as RDF_LANG_STRING;
use purrdf_xsd::datatype::XSD_NS as XSD;
use purrdf_xsd::datatype::XSD_STRING;
const EX: &str = "http://example.org/";

type Ctx<'d> = EvalCtx<'d, Arc<RdfDataset>>;
type Term = SolutionTerm<<Arc<RdfDataset> as DatasetView>::Id>;

/// The recursive tree walk: the reference the VM is checked against.
#[derive(Default)]
struct Walker {
    /// The walk's constant memo: one intern per constant node, keyed by its address.
    consts: DetHashMap<usize, Option<Term>>,
}

impl Walker {
    fn term(
        &mut self,
        expr: &Expression,
        row: &[Option<Term>],
        schema: &VarSchema,
        ctx: &mut Ctx<'_>,
    ) -> Result<Option<Term>, EvalError> {
        use crate::cdt_fn::CdtRelation;
        use std::cmp::Ordering;
        match expr {
            Expression::NamedNode(n) => {
                Ok(self.constant(ctx, expr, || TermValue::Iri(n.as_str().to_owned())))
            }
            Expression::Literal(l) => {
                Ok(self.constant(ctx, expr, || crate::convert::literal_to_value(l)))
            }
            Expression::Variable(v) => Ok(schema.index_of(v).and_then(|c| row[c])),
            Expression::Bound(v) => {
                let bound = schema.index_of(v).and_then(|c| row[c]).is_some();
                Ok(Some(helpers::intern_boolean(ctx, bound).unwrap()))
            }
            Expression::Or(operands) => {
                let mut value = Some(false);
                for operand in operands {
                    value = helpers::kleene_or(value, self.ebv(operand, row, schema, ctx)?);
                }
                Ok(value.map(|b| helpers::intern_boolean(ctx, b).unwrap()))
            }
            Expression::And(operands) => {
                let mut value = Some(true);
                for operand in operands {
                    value = helpers::kleene_and(value, self.ebv(operand, row, schema, ctx)?);
                }
                Ok(value.map(|b| helpers::intern_boolean(ctx, b).unwrap()))
            }
            Expression::Not(a) => {
                let v = self.ebv(a, row, schema, ctx)?;
                Ok(v.map(|b| helpers::intern_boolean(ctx, !b).unwrap()))
            }
            Expression::Equal(a, b) => {
                let ta = self.term(a, row, schema, ctx)?;
                let tb = self.term(b, row, schema, ctx)?;
                Ok(helpers::equal_terms(ctx, ta, tb).unwrap())
            }
            Expression::Greater(a, b)
            | Expression::GreaterOrEqual(a, b)
            | Expression::Less(a, b)
            | Expression::LessOrEqual(a, b) => {
                let ta = self.term(a, row, schema, ctx)?;
                let tb = self.term(b, row, schema, ctx)?;
                Ok(match expr {
                    Expression::Greater(..) => {
                        helpers::compare_terms(ctx, ta, tb, CdtRelation::Greater, |c| {
                            c == Ordering::Greater
                        })
                        .unwrap()
                    }
                    Expression::GreaterOrEqual(..) => {
                        helpers::compare_terms(ctx, ta, tb, CdtRelation::GreaterOrEqual, |c| {
                            c != Ordering::Less
                        })
                        .unwrap()
                    }
                    Expression::Less(..) => {
                        helpers::compare_terms(ctx, ta, tb, CdtRelation::Less, |c| {
                            c == Ordering::Less
                        })
                        .unwrap()
                    }
                    _ => helpers::compare_terms(ctx, ta, tb, CdtRelation::LessOrEqual, |c| {
                        c != Ordering::Greater
                    })
                    .unwrap(),
                })
            }
            Expression::SameTerm(a, b) => {
                let ta = self.term(a, row, schema, ctx)?;
                let tb = self.term(b, row, schema, ctx)?;
                Ok(match (ta, tb) {
                    (Some(x), Some(y)) => Some(helpers::intern_boolean(ctx, x == y).unwrap()),
                    _ => None,
                })
            }
            Expression::If(c, t, e) => match self.ebv(c, row, schema, ctx)? {
                Some(true) => self.term(t, row, schema, ctx),
                Some(false) => self.term(e, row, schema, ctx),
                None => Ok(None),
            },
            Expression::Coalesce(items) => {
                for item in items {
                    if let Some(term) = self.term(item, row, schema, ctx)? {
                        return Ok(Some(term));
                    }
                }
                Ok(None)
            }
            Expression::In(needle, haystack) => {
                let Some(target) = self.term(needle, row, schema, ctx)? else {
                    return Ok(None);
                };
                let tv = helpers::value_of(ctx, target).unwrap();
                let mut saw_error = false;
                for item in haystack {
                    match self.term(item, row, schema, ctx)? {
                        Some(candidate) => {
                            match helpers::in_candidate(ctx, target, &tv, candidate).unwrap() {
                                Some(true) => {
                                    return Ok(Some(helpers::intern_boolean(ctx, true).unwrap()));
                                }
                                Some(false) => {}
                                None => saw_error = true,
                            }
                        }
                        None => saw_error = true,
                    }
                }
                Ok(if saw_error {
                    None
                } else {
                    Some(helpers::intern_boolean(ctx, false).unwrap())
                })
            }
            Expression::Exists(pattern) => {
                let found = helpers::exists(pattern, row, schema, ctx)?;
                Ok(Some(helpers::intern_boolean(ctx, found).unwrap()))
            }
            Expression::Arithmetic(first, steps) => {
                let mut value = self.term(first, row, schema, ctx)?;
                for (op, operand) in steps {
                    let right = self.term(operand, row, schema, ctx)?;
                    value = match (value, right) {
                        (Some(ta), Some(tb)) => helpers::arithmetic_step(ctx, *op, ta, tb).unwrap(),
                        _ => None,
                    };
                }
                Ok(value)
            }
            Expression::UnaryPlus(a) => {
                let ta = self.term(a, row, schema, ctx)?;
                Ok(helpers::unary_numeric_term(
                    ctx,
                    ta,
                    purrdf_xsd::numeric::NumericUnaryOperator::Plus,
                )
                .unwrap())
            }
            Expression::UnaryMinus(a) => {
                let ta = self.term(a, row, schema, ctx)?;
                Ok(helpers::unary_numeric_term(
                    ctx,
                    ta,
                    purrdf_xsd::numeric::NumericUnaryOperator::Minus,
                )
                .unwrap())
            }
            Expression::FunctionCall(function, args) => {
                self.function(function, args, row, schema, ctx)
            }
        }
    }

    fn ebv(
        &mut self,
        expr: &Expression,
        row: &[Option<Term>],
        schema: &VarSchema,
        ctx: &mut Ctx<'_>,
    ) -> Result<Option<bool>, EvalError> {
        match self.term(expr, row, schema, ctx)? {
            Some(term) => Ok(helpers::ebv_term(ctx, term).unwrap()),
            None => Ok(None),
        }
    }

    fn constant(
        &mut self,
        ctx: &mut Ctx<'_>,
        expr: &Expression,
        build: impl FnOnce() -> TermValue,
    ) -> Option<Term> {
        if ctx.in_substituted_exists {
            return helpers::intern_leaf(ctx, build()).unwrap();
        }
        let key = std::ptr::from_ref::<Expression>(expr) as usize;
        if let Some(term) = self.consts.get(&key) {
            return *term;
        }
        let term = helpers::intern_leaf(ctx, build()).unwrap();
        self.consts.insert(key, term);
        term
    }

    fn function(
        &mut self,
        function: &Function,
        args: &[Expression],
        row: &[Option<Term>],
        schema: &VarSchema,
        ctx: &mut Ctx<'_>,
    ) -> Result<Option<Term>, EvalError> {
        match function {
            Function::Contains | Function::StrStarts | Function::StrEnds => {
                let (Some((h, h_lang, h_dir)), Some((n, n_lang, n_dir))) = (
                    self.string_arg(args.first(), row, schema, ctx)?,
                    self.string_arg(args.get(1), row, schema, ctx)?,
                ) else {
                    return Ok(None);
                };
                if !helpers::args_compatible(h_lang.as_deref(), h_dir, n_lang.as_deref(), n_dir) {
                    return Ok(None);
                }
                let holds = match function {
                    Function::Contains => h.contains(n.as_str()),
                    Function::StrStarts => h.starts_with(n.as_str()),
                    _ => h.ends_with(n.as_str()),
                };
                return Ok(Some(helpers::intern_boolean(ctx, holds).unwrap()));
            }
            Function::Regex => {
                let text = self.string_arg(args.first(), row, schema, ctx)?;
                let pattern = self.string_arg(args.get(1), row, schema, ctx)?;
                let flags = match args.get(2) {
                    None => Some(String::new()),
                    Some(flags) => self
                        .string_arg(Some(flags), row, schema, ctx)?
                        .and_then(|(f, lang, _)| lang.is_none().then_some(f)),
                };
                let (Some((text, ..)), Some((pattern, None, _)), Some(flags)) =
                    (text, pattern, flags)
                else {
                    return Ok(None);
                };
                return Ok(helpers::build_regex(&pattern, &flags).map(|re| {
                    helpers::intern_boolean(ctx, re.as_regex().is_match(&text)).unwrap()
                }));
            }
            Function::LangMatches => {
                let (Some((tag, None, _)), Some((range, None, _))) = (
                    self.string_arg(args.first(), row, schema, ctx)?,
                    self.string_arg(args.get(1), row, schema, ctx)?,
                ) else {
                    return Ok(None);
                };
                return Ok(Some(
                    helpers::intern_boolean(ctx, helpers::lang_matches(&tag, &range)).unwrap(),
                ));
            }
            Function::Triple if args.len() == 3 && is_triple_constructor(&args[2]) => {
                let value = self.triple_value(args, row, schema, ctx)?;
                return Ok(value.and_then(|value| helpers::intern(ctx, value).unwrap()));
            }
            _ => {}
        }
        let mut vals: Vec<Option<TermValue>> = Vec::with_capacity(args.len());
        for a in args {
            vals.push(
                self.term(a, row, schema, ctx)?
                    .map(|t| helpers::value_of(ctx, t).unwrap()),
            );
        }
        helpers::apply_function(function, &vals, ctx, None)
    }

    /// The triple term a constructor over `args` builds, uninterned, its object built
    /// the same way when it is a constructor too.
    fn triple_value(
        &mut self,
        args: &[Expression],
        row: &[Option<Term>],
        schema: &VarSchema,
        ctx: &mut Ctx<'_>,
    ) -> Result<Option<TermValue>, EvalError> {
        let subject = self
            .term(&args[0], row, schema, ctx)?
            .map(|t| helpers::value_of(ctx, t).unwrap());
        let predicate = self
            .term(&args[1], row, schema, ctx)?
            .map(|t| helpers::value_of(ctx, t).unwrap());
        let object = match &args[2] {
            Expression::FunctionCall(Function::Triple, inner)
                if is_triple_constructor(&args[2]) =>
            {
                self.triple_value(inner, row, schema, ctx)?
            }
            object => self
                .term(object, row, schema, ctx)?
                .map(|t| helpers::value_of(ctx, t).unwrap()),
        };
        Ok(helpers::triple_value(subject, predicate, object))
    }

    fn string_arg(
        &mut self,
        expr: Option<&Expression>,
        row: &[Option<Term>],
        schema: &VarSchema,
        ctx: &mut Ctx<'_>,
    ) -> Result<Option<helpers::StringArg>, EvalError> {
        let Some(expr) = expr else {
            return Ok(None);
        };
        match expr {
            Expression::Literal(lit)
                if lit.datatype().as_str() == XSD_STRING
                    || lit.datatype().as_str() == RDF_LANG_STRING =>
            {
                Ok(Some((
                    lit.value().to_owned(),
                    lit.language().map(purrdf_iri::langtag::identity_fold),
                    None,
                )))
            }
            Expression::FunctionCall(Function::Str, inner) if inner.len() == 1 => {
                let lexical = match &inner[0] {
                    Expression::NamedNode(node) => Some(node.as_str().to_owned()),
                    Expression::Literal(lit) => Some(lit.value().to_owned()),
                    other => self
                        .term(other, row, schema, ctx)?
                        .and_then(|term| helpers::str_lexical_term(ctx, term).unwrap())
                        .map(|value| value.parts().0.to_owned()),
                };
                Ok(lexical.map(|s| (s, None, None)))
            }
            Expression::FunctionCall(Function::Lang, inner) if inner.len() == 1 => {
                let lexical = match &inner[0] {
                    Expression::Literal(lit) => Some(
                        lit.language()
                            .map_or_default(purrdf_iri::langtag::identity_fold),
                    ),
                    other => self
                        .term(other, row, schema, ctx)?
                        .and_then(|term| helpers::lang_lexical_term(ctx, term).unwrap())
                        .map(|value| value.parts().0.to_owned()),
                };
                Ok(lexical.map(|s| (s, None, None)))
            }
            _ => {
                let Some(term) = self.term(expr, row, schema, ctx)? else {
                    return Ok(None);
                };
                Ok(helpers::string_arg_of_term(ctx, term)
                    .unwrap()
                    .map(|value| {
                        let (lexical, language, direction) = value.parts();
                        (lexical.to_owned(), language.map(str::to_owned), direction)
                    }))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// the differential harness
// ---------------------------------------------------------------------------

fn dataset() -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri(&format!("{EX}p")).unwrap();
    let q = b.intern_iri(&format!("{EX}q")).unwrap();
    let a = b.intern_iri(&format!("{EX}a")).unwrap();
    let c = b.intern_iri(&format!("{EX}c")).unwrap();
    let thirty = b
        .intern_literal(RdfLiteral {
            lexical_form: "30".to_owned(),
            datatype: Some(format!("{XSD}integer")),
            language: None,
            direction: None,
        })
        .unwrap();
    let name = b.intern_literal(RdfLiteral::simple("Ann")).unwrap();
    b.push_quad(a, p, thirty, None).unwrap();
    b.push_quad(a, q, name, None).unwrap();
    b.push_quad(c, p, a, None).unwrap();
    b.freeze().expect("the fixture freezes")
}

fn literal(lexical: &str, datatype: &str) -> TermValue {
    TermValue::Literal {
        lexical_form: lexical.to_owned(),
        datatype: format!("{XSD}{datatype}"),
        language: None,
        direction: None,
    }
}

/// The values a row's cells are drawn from: dataset terms, computed literals of every
/// kind the operators distinguish, and a blank node.
fn palette() -> Vec<TermValue> {
    vec![
        TermValue::Iri(format!("{EX}a")),
        literal("30", "integer"),
        literal("Ann", "string"),
        TermValue::Literal {
            lexical_form: "chat".to_owned(),
            datatype: RDF_LANG_STRING.to_owned(),
            language: Some("fr".to_owned()),
            direction: None,
        },
        literal("2.5", "decimal"),
        literal("true", "boolean"),
        literal("NaN", "double"),
        TermValue::Iri(format!("{EX}zzz")),
        TermValue::Blank {
            label: "b0".to_owned(),
            scope: BlankScope::DEFAULT,
        },
        literal("-7", "integer"),
        literal("abc", "string"),
        TermValue::Literal {
            lexical_form: "chat".to_owned(),
            datatype: purrdf_iri::vocab::rdf::DIR_LANG_STRING.to_owned(),
            language: Some("fr".to_owned()),
            direction: Some(purrdf_core::RdfTextDirection::Rtl),
        },
        TermValue::Literal {
            lexical_form: "ha".to_owned(),
            datatype: purrdf_iri::vocab::rdf::DIR_LANG_STRING.to_owned(),
            language: Some("fr".to_owned()),
            direction: Some(purrdf_core::RdfTextDirection::Ltr),
        },
        literal("0.1", "float"),
        literal("1.5e-7", "double"),
        literal("-0", "double"),
    ]
}

/// A context in a fixed state: the same `NOW()`, the same random seed, and the palette
/// interned in the same order.
fn twin<'d>(ds: &'d Arc<RdfDataset>, now: &purrdf_xsd::XsdValue) -> (Ctx<'d>, Vec<Term>) {
    let mut ctx = EvalCtx::at(ds, now.clone(), 0x5EED_1234);
    let terms = palette()
        .into_iter()
        .map(|value| {
            ctx.scratch
                .try_intern_checked(ctx.dataset, value)
                .unwrap()
                .expect("the palette's tags are well formed")
        })
        .collect();
    (ctx, terms)
}

/// One evaluation's observable outcome for one row.
fn outcome(ctx: &Ctx<'_>, result: Result<Option<Term>, EvalError>) -> String {
    match result {
        Ok(Some(term)) => format!("{:?}", helpers::value_of(ctx, term).unwrap()),
        Ok(None) => "unbound".to_owned(),
        Err(error) => format!("error {error:?}"),
    }
}

fn ebv_outcome(result: Result<Option<bool>, EvalError>) -> String {
    match result {
        Ok(value) => format!("{value:?}"),
        Err(error) => format!("error {error:?}"),
    }
}

/// Everything one evaluator did over the rows: each row's outcome, then the context's
/// state afterwards.
#[derive(Debug, PartialEq, Eq)]
struct Run {
    rows: Vec<String>,
    charges: Vec<String>,
    minted: u64,
    rng: u64,
    bnodes: u64,
}

const ROWS: usize = 6;

/// The rows `expr` is evaluated over: every variable it mentions, bound from the
/// palette in a pattern that differs per row and per column, two picks in eighteen
/// unbound.
fn rows_for(expr: &Expression, terms: &[Term]) -> (VarSchema, Vec<Vec<Option<Term>>>) {
    let mut vars = crate::DetHashSet::default();
    helpers::expr_vars(expr, &mut vars);
    let mut vars: Vec<Variable> = vars.into_iter().collect();
    vars.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let rows = (0..ROWS)
        .map(|r| {
            (0..vars.len())
                .map(|c| {
                    let pick = (r * 7 + c * 3) % (terms.len() + 2);
                    terms.get(pick).copied()
                })
                .collect()
        })
        .collect();
    (VarSchema::from_vars(vars), rows)
}

fn run_vm(expr: &Expression, ebv: bool, ds: &Arc<RdfDataset>, now: &purrdf_xsd::XsdValue) -> Run {
    let (mut ctx, terms) = twin(ds, now);
    let (schema, rows) = rows_for(expr, &terms);
    let base = ctx.scratch.minted_bytes();
    let (outcomes, charges) = super::charge_trace::capture(|| {
        let program = Arc::new(ExprProgram::compile(expr));
        let mut linked = Linked::link(program, expr, &schema, &mut ctx);
        let mut outcomes = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            ctx.current_row = index as u64;
            outcomes.push(if ebv {
                ebv_outcome(linked.ebv(Some(expr), row, &schema, &mut ctx))
            } else {
                let result = linked.term(Some(expr), row, &schema, &mut ctx);
                outcome(&ctx, result)
            });
        }
        outcomes
    });
    Run {
        rows: outcomes,
        charges,
        minted: ctx.scratch.minted_bytes() - base,
        rng: ctx.rng_state,
        bnodes: ctx.bnode_counter,
    }
}

fn run_walker(
    expr: &Expression,
    ebv: bool,
    ds: &Arc<RdfDataset>,
    now: &purrdf_xsd::XsdValue,
) -> Run {
    let (mut ctx, terms) = twin(ds, now);
    let (schema, rows) = rows_for(expr, &terms);
    let base = ctx.scratch.minted_bytes();
    let (outcomes, charges) = super::charge_trace::capture(|| {
        let mut walker = Walker::default();
        let mut outcomes = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            ctx.current_row = index as u64;
            outcomes.push(if ebv {
                ebv_outcome(walker.ebv(expr, row, &schema, &mut ctx))
            } else {
                let result = walker.term(expr, row, &schema, &mut ctx);
                outcome(&ctx, result)
            });
        }
        outcomes
    });
    Run {
        rows: outcomes,
        charges,
        minted: ctx.scratch.minted_bytes() - base,
        rng: ctx.rng_state,
        bnodes: ctx.bnode_counter,
    }
}

/// Run both evaluators over `expr`, as a term and as an effective boolean value, and
/// require the same runs.
fn assert_same(expr: &Expression, context: &str) {
    let ds = dataset();
    let now = purrdf_xsd::XsdValue::DateTime(crate::clock::wall_clock_now().unwrap());
    for ebv in [false, true] {
        let walked = run_walker(expr, ebv, &ds, &now);
        let run = run_vm(expr, ebv, &ds, &now);
        assert_eq!(run, walked, "{context} (ebv: {ebv}): {expr:?}");
    }
}

#[test]
fn the_vm_matches_the_tree_walk_over_every_suite_expression() {
    let root = purrdf_testkit::paths::workspace_root!();
    let suites = root.join("crates/sparql-conformance");
    let vectors = root.join("vectors");
    let mut files = Vec::new();
    // The conformance suites and corpus, and the vendored SEP-0009 and governor
    // vectors, whose queries are the ones dense in composite-datatype function calls.
    let mut dirs = vec![
        suites.join("suite"),
        suites.join("corpus"),
        vectors.join("sparql-cdt"),
        vectors.join("sparql-governors"),
    ];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("the conformance suites are present") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rq") {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut compared = 0_usize;
    for file in &files {
        let text = std::fs::read_to_string(file).expect("a query file is UTF-8");
        let Ok(query) = purrdf_sparql_algebra::SparqlParser::new().parse_query(&text) else {
            continue;
        };
        let mut exprs: Vec<&Expression> = Vec::new();
        crate::governor::soundness::walk_spine(
            crate::eval::query_pattern(&query),
            &mut |node, _context, _depth| {
                crate::governor::soundness::visit_pattern_parts(node, &mut |part| {
                    if let crate::governor::soundness::PatternPart::Expression(expr) = part {
                        exprs.push(expr);
                    }
                    false
                });
            },
        );
        for expr in exprs {
            assert_same(expr, &file.display().to_string());
            compared += 1;
        }
    }
    assert!(compared > 500, "the suites hold expressions: {compared}");
}

/// A deterministic choice source for the generator.
struct Choices(u64);

impl Choices {
    fn next(&mut self, bound: usize) -> usize {
        let state = lcg64_next(&mut self.0, LCG64_MMIX_INCREMENT);
        ((state >> 33) % bound as u64) as usize
    }
}

fn var(name: &str) -> Expression {
    Expression::Variable(Variable::new(name))
}

fn int(value: i64) -> Expression {
    Expression::Literal(Literal::new_typed(
        value.to_string(),
        NamedNode::new_unchecked(format!("{XSD}integer")),
    ))
}

fn boolean(value: bool) -> Expression {
    Expression::Literal(Literal::new_typed(
        value.to_string(),
        NamedNode::new_unchecked(format!("{XSD}boolean")),
    ))
}

fn call(function: Function, args: Vec<Expression>) -> Expression {
    Expression::FunctionCall(function, args.into())
}

fn leaf(choices: &mut Choices) -> Expression {
    match choices.next(17) {
        15 => Expression::Literal(Literal::new_typed(
            "0.1",
            NamedNode::new_unchecked(format!("{XSD}float")),
        )),
        16 => Expression::Literal(Literal::new_typed(
            "1e7",
            NamedNode::new_unchecked(format!("{XSD}double")),
        )),
        0 => var("a"),
        1 => var("b"),
        2 => var("c"),
        3 => int(i64::try_from(choices.next(5)).unwrap_or(0) - 1),
        4 => Expression::Literal(Literal::new_simple("Ann")),
        5 => Expression::Literal(Literal::new_lang("chat", "FR", None)),
        6 => Expression::NamedNode(NamedNode::new_unchecked(format!("{EX}a"))),
        7 => boolean(choices.next(2) == 0),
        8 => Expression::Literal(Literal::new_typed(
            "NaN",
            NamedNode::new_unchecked(format!("{XSD}double")),
        )),
        9 => Expression::Bound(Variable::new("b")),
        10 => Expression::Literal(Literal::new_simple("^A")),
        11 => Expression::Literal(Literal::new_lang(
            "ha",
            "fr",
            Some(purrdf_core::RdfTextDirection::Rtl),
        )),
        12 => Expression::Literal(Literal::new_lang("ha", "FR", None)),
        13 => Expression::Literal(Literal::new_simple("i")),
        _ => Expression::Literal(Literal::new_typed(
            "2.5",
            NamedNode::new_unchecked(format!("{XSD}decimal")),
        )),
    }
}

fn exists_pattern(choices: &mut Choices) -> GraphPattern {
    let predicate = if choices.next(2) == 0 { "p" } else { "q" };
    GraphPattern::Bgp {
        patterns: vec![TriplePattern {
            subject: TermPattern::Variable(Variable::new("a")),
            predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(format!(
                "{EX}{predicate}"
            ))),
            object: TermPattern::Variable(Variable::new("o")),
        }],
    }
}

/// A generated expression over `?a`, `?b`, `?c`, of at most `budget` nodes.
fn generate(choices: &mut Choices, budget: &mut usize) -> Expression {
    if *budget == 0 {
        return leaf(choices);
    }
    *budget -= 1;
    let sub = |choices: &mut Choices, budget: &mut usize| generate(choices, budget);
    match choices.next(43) {
        0..=3 => leaf(choices),
        4 => {
            let (a, b) = (sub(choices, budget), sub(choices, budget));
            Expression::or(a, b)
        }
        5 => {
            let (a, b) = (sub(choices, budget), sub(choices, budget));
            let c = sub(choices, budget);
            Expression::and(Expression::and(a, b), c)
        }
        6 => Expression::Not(Child::new(sub(choices, budget))),
        7 => Expression::Equal(
            Child::new(sub(choices, budget)),
            Child::new(sub(choices, budget)),
        ),
        8 => Expression::Less(
            Child::new(sub(choices, budget)),
            Child::new(sub(choices, budget)),
        ),
        9 => Expression::GreaterOrEqual(
            Child::new(sub(choices, budget)),
            Child::new(sub(choices, budget)),
        ),
        10 => Expression::SameTerm(
            Child::new(sub(choices, budget)),
            Child::new(sub(choices, budget)),
        ),
        11 => Expression::If(
            Child::new(sub(choices, budget)),
            Child::new(sub(choices, budget)),
            Child::new(sub(choices, budget)),
        ),
        12 => {
            let items = (0..choices.next(4))
                .map(|_| sub(choices, budget))
                .collect::<Vec<_>>();
            Expression::Coalesce(items.into())
        }
        13 => {
            let needle = sub(choices, budget);
            let items = (0..choices.next(4))
                .map(|_| sub(choices, budget))
                .collect::<Vec<_>>();
            Expression::In(Child::new(needle), items.into())
        }
        14 => {
            let operators = [
                ArithmeticOperator::Add,
                ArithmeticOperator::Subtract,
                ArithmeticOperator::Multiply,
                ArithmeticOperator::Divide,
            ];
            let first = sub(choices, budget);
            let op = operators[choices.next(4)];
            let second = sub(choices, budget);
            Expression::arithmetic(first, op, second)
        }
        15 => Expression::UnaryMinus(Child::new(sub(choices, budget))),
        16 => Expression::UnaryPlus(Child::new(sub(choices, budget))),
        17 => call(Function::Str, vec![sub(choices, budget)]),
        18 => call(Function::Lang, vec![sub(choices, budget)]),
        19 => call(
            Function::Contains,
            vec![sub(choices, budget), sub(choices, budget)],
        ),
        20 => call(
            Function::StrStarts,
            vec![
                call(Function::Str, vec![sub(choices, budget)]),
                call(Function::Lang, vec![sub(choices, budget)]),
            ],
        ),
        21 => {
            let text = sub(choices, budget);
            let pattern = if choices.next(2) == 0 {
                Expression::Literal(Literal::new_simple("^a"))
            } else {
                sub(choices, budget)
            };
            let mut args = vec![text, pattern];
            match choices.next(3) {
                0 => args.push(Expression::Literal(Literal::new_simple("i"))),
                // Flags that are computed: unbound, an error, a non-string or a
                // tagged string in some rows.
                1 => args.push(sub(choices, budget)),
                _ => {}
            }
            call(Function::Regex, args)
        }
        22 => call(
            Function::Replace,
            vec![
                sub(choices, budget),
                Expression::Literal(Literal::new_simple("n")),
                Expression::Literal(Literal::new_simple("N")),
            ],
        ),
        23 => call(
            Function::LangMatches,
            vec![
                call(Function::Lang, vec![sub(choices, budget)]),
                // `*`, and the empty range that matches nothing.
                Expression::Literal(Literal::new_simple(if choices.next(3) == 0 {
                    ""
                } else {
                    "*"
                })),
            ],
        ),
        24 => call(
            Function::Concat,
            vec![sub(choices, budget), sub(choices, budget)],
        ),
        25 => call(Function::StrLen, vec![sub(choices, budget)]),
        26 => call(
            Function::BNode,
            vec![call(Function::Str, vec![sub(choices, budget)])],
        ),
        27 => call(Function::BNode, Vec::new()),
        28 => call(Function::Rand, Vec::new()),
        29 => call(Function::StrUuid, Vec::new()),
        30 => {
            // Every XSD constructor cast among the numeric, boolean and string
            // types, which casts a numeric or boolean value by value.
            let targets = [
                "integer", "decimal", "float", "double", "string", "boolean", "byte",
            ];
            let target = targets[choices.next(targets.len())];
            call(
                Function::Custom(NamedNode::new_unchecked(format!("{XSD}{target}"))),
                vec![sub(choices, budget)],
            )
        }
        31 => call(
            Function::Custom(NamedNode::new_unchecked(format!("{EX}unregistered"))),
            vec![sub(choices, budget)],
        ),
        32 => Expression::Exists(Child::new(exists_pattern(choices))),
        33 => call(
            match choices.next(3) {
                0 => Function::StrStarts,
                1 => Function::StrEnds,
                _ => Function::Contains,
            },
            vec![sub(choices, budget), sub(choices, budget)],
        ),
        34 => {
            let mut args = vec![sub(choices, budget), sub(choices, budget)];
            if choices.next(2) == 0 {
                args.push(sub(choices, budget));
            }
            call(Function::SubStr, args)
        }
        35 => call(
            if choices.next(2) == 0 {
                Function::StrBefore
            } else {
                Function::StrAfter
            },
            vec![sub(choices, budget), sub(choices, budget)],
        ),
        36 => {
            // A pattern, replacement and flags that are constants (linked once) or
            // computed: tagged, unbound, an error or not a string in some rows.
            let constant_or_computed = |choices: &mut Choices, budget: &mut usize, text: &str| {
                if choices.next(2) == 0 {
                    Expression::Literal(Literal::new_simple(text))
                } else {
                    sub(choices, budget)
                }
            };
            let text = sub(choices, budget);
            let pattern = constant_or_computed(choices, budget, "a");
            let replacement = constant_or_computed(choices, budget, "x");
            let mut args = vec![text, pattern, replacement];
            if choices.next(2) == 0 {
                args.push(constant_or_computed(choices, budget, "i"));
            }
            call(Function::Replace, args)
        }
        37 => call(
            if choices.next(2) == 0 {
                Function::UCase
            } else {
                Function::LCase
            },
            vec![sub(choices, budget)],
        ),
        38 => call(
            Function::LangMatches,
            vec![sub(choices, budget), sub(choices, budget)],
        ),
        39 => call(
            match choices.next(3) {
                0 => Function::Md5,
                1 => Function::Sha256,
                _ => Function::Sha3_256,
            },
            vec![sub(choices, budget)],
        ),
        40 => {
            let lexical = sub(choices, budget);
            let mut args = vec![lexical, sub(choices, budget)];
            let function = if choices.next(2) == 0 {
                Function::StrLang
            } else {
                args.push(sub(choices, budget));
                Function::StrLangDir
            };
            call(function, args)
        }
        41 => call(Function::Iri, vec![sub(choices, budget)]),
        _ => call(Function::IsLiteral, vec![sub(choices, budget)]),
    }
}

/// A generated chain of triple term constructors, each level's object the level below:
/// subjects and predicates that are IRIs, blank nodes, variables, literals (a type error,
/// so unbound) and minted blank nodes; an innermost object that may be a language-tagged
/// literal or unbound; and the chain read as a term, tested with `isTRIPLE`, compared, or
/// taken apart with `OBJECT`.
fn triple_chain(choices: &mut Choices) -> Expression {
    let iri = |local: &str| Expression::NamedNode(NamedNode::new_unchecked(format!("{EX}{local}")));
    let mut expr = match choices.next(4) {
        0 => var("c"),
        1 => Expression::Literal(Literal::new_lang("chat", "FR", None)),
        2 => call(Function::BNode, Vec::new()),
        _ => leaf(choices),
    };
    for _ in 0..=choices.next(5) {
        let subject = match choices.next(6) {
            0 => var("a"),
            1 => call(Function::BNode, Vec::new()),
            2 => Expression::Literal(Literal::new_simple("not a subject")),
            _ => iri("s"),
        };
        let predicate = match choices.next(5) {
            0 => var("b"),
            1 => Expression::Literal(Literal::new_simple("not a predicate")),
            _ => iri("p"),
        };
        expr = call(Function::Triple, vec![subject, predicate, expr]);
    }
    match choices.next(4) {
        0 => call(Function::IsTriple, vec![expr]),
        1 => Expression::SameTerm(Child::new(expr.clone()), Child::new(expr)),
        2 => call(Function::Object, vec![expr]),
        _ => expr,
    }
}

/// **A nested triple term constructor evaluates as the tree walk evaluates it**: the same
/// value or error, the same bytes minted — its outermost term alone — the same charges
/// and the same blank-node state.
#[test]
fn the_vm_matches_the_tree_walk_over_nested_triple_constructors() {
    let mut choices = Choices(0x7219_1E5E);
    for index in 0..500 {
        let expr = triple_chain(&mut choices);
        assert_same(&expr, &format!("triple chain {index}"));
    }
}

#[test]
fn the_vm_matches_the_tree_walk_over_generated_expressions() {
    let mut choices = Choices(0x0DD5_EED5);
    for index in 0..2_000 {
        let mut budget = 12;
        let expr = generate(&mut choices, &mut budget);
        assert_same(&expr, &format!("generated expression {index}"));
    }
}

fn typed(lexical: &str, datatype: &str) -> Expression {
    Expression::Literal(Literal::new_typed(
        lexical,
        NamedNode::new_unchecked(format!("{XSD}{datatype}")),
    ))
}

/// **A NaN comparison answers the same, and the specified, boolean on both
/// evaluators**: `=`, `<`, `>`, `<=`, `>=` are `false` and `!=` is `true` for a NaN
/// against any number (XPath F&O `op:numeric-equal`/`-less-than`/`-greater-than`);
/// a NaN equals nothing and orders against nothing, itself included, so `!=` is the
/// only relation true of `NaN` and `NaN` (SPARQL 1.2 §17.4.2.2).
/// Over the palette's rows too, which put a NaN cell beside every other kind.
#[test]
fn the_vm_matches_the_tree_walk_over_nan_comparisons() {
    let nan_double = || typed("NaN", "double");
    let nan_float = || typed("NaN", "float");
    let operands: Vec<fn() -> Expression> = vec![
        || typed("NaN", "double"),
        || typed("NaN", "float"),
        || int(1),
        || typed("2.5", "decimal"),
        || typed("INF", "double"),
        || var("a"),
        || var("b"),
    ];
    type Build = fn(Expression, Expression) -> Expression;
    let relations: [(&str, Build); 6] = [
        ("=", |a, b| Expression::Equal(Child::new(a), Child::new(b))),
        ("!=", |a, b| {
            Expression::Not(Child::new(Expression::Equal(Child::new(a), Child::new(b))))
        }),
        ("<", |a, b| Expression::Less(Child::new(a), Child::new(b))),
        (">", |a, b| {
            Expression::Greater(Child::new(a), Child::new(b))
        }),
        ("<=", |a, b| {
            Expression::LessOrEqual(Child::new(a), Child::new(b))
        }),
        (">=", |a, b| {
            Expression::GreaterOrEqual(Child::new(a), Child::new(b))
        }),
    ];
    for left in &operands {
        for right in &operands {
            for (name, build) in &relations {
                let expr = build(left(), right());
                assert_same(&expr, &format!("NaN comparison {name}"));
            }
        }
    }
    let answer = |expr: &Expression| match evaluate(expr) {
        Some(TermValue::Literal { lexical_form, .. }) => Some(lexical_form == "true"),
        Some(other) => panic!("a comparison bound {other:?}"),
        None => None,
    };
    for nan in [nan_double(), nan_float()] {
        for number in [int(1), typed("2.5", "decimal"), typed("INF", "double")] {
            for (name, build) in &relations {
                let expected = *name == "!=";
                for expr in [
                    build(nan.clone(), number.clone()),
                    build(number.clone(), nan.clone()),
                ] {
                    assert_eq!(answer(&expr), Some(expected), "{name}: {expr:?}");
                }
            }
        }
    }
    for (name, build) in &relations {
        let expected = *name == "!=";
        for (left, right) in [
            (nan_double(), nan_double()),
            (nan_float(), nan_float()),
            (nan_double(), nan_float()),
        ] {
            let same = build(left, right);
            assert_eq!(answer(&same), Some(expected), "NaN {name} NaN: {same:?}");
        }
    }
}

/// **Every numeric constructor cast evaluates as the tree walk evaluates it**: each
/// numeric, boolean and string target over sources of every numeric type, a boolean, a
/// string, an ill-typed literal and an IRI, alone and over a bound variable.
#[test]
fn the_vm_matches_the_tree_walk_over_numeric_casts() {
    let typed = |lexical: &str, datatype: &str| {
        Expression::Literal(Literal::new_typed(
            lexical,
            NamedNode::new_unchecked(format!("{XSD}{datatype}")),
        ))
    };
    let sources = [
        typed("0.1", "float"),
        typed("16777217", "float"),
        typed("1.00000005960464477539062500001", "double"),
        typed("0.0000057220458984375", "double"),
        typed("1e300", "double"),
        typed("-0", "double"),
        typed("NaN", "float"),
        typed("INF", "double"),
        typed("170141183460469231731687303715884105727", "integer"),
        typed("12345678901234567.5", "decimal"),
        typed("300", "integer"),
        typed("true", "boolean"),
        typed("abc", "integer"),
        Expression::Literal(Literal::new_simple("0.1")),
        Expression::NamedNode(NamedNode::new_unchecked(format!("{EX}a"))),
        var("a"),
    ];
    for target in [
        "integer", "decimal", "float", "double", "string", "boolean", "byte", "long",
    ] {
        for source in &sources {
            let expr = call(
                Function::Custom(NamedNode::new_unchecked(format!("{XSD}{target}"))),
                vec![source.clone()],
            );
            assert_same(&expr, &format!("xsd:{target} cast"));
        }
    }
}

// ---------------------------------------------------------------------------
// depth
// ---------------------------------------------------------------------------

const DEPTH: usize = 100_000;

/// Compile, link and run `expr` over the empty row, on a fresh context.
fn evaluate(expr: &Expression) -> Option<TermValue> {
    let ds = RdfDatasetBuilder::new().freeze().expect("an empty dataset");
    let mut ctx = EvalCtx::new(&ds);
    let schema = VarSchema::default();
    let program = Arc::new(ExprProgram::compile(expr));
    let mut linked = Linked::link(program, expr, &schema, &mut ctx);
    let term = linked
        .term(Some(expr), &[], &schema, &mut ctx)
        .expect("no hard error");
    term.map(|term| helpers::value_of(&ctx, term).unwrap())
}

#[test]
fn a_deep_arithmetic_chain_evaluates_on_a_small_stack() {
    let value = purrdf_stack::on_stack(128 * 1024, || {
        // `1 + (1 + (1 + … 1))`: the right operand nests, so the tree is DEPTH deep.
        let mut expr = int(1);
        for _ in 0..DEPTH {
            expr = Expression::Arithmetic(
                Child::new(int(1)),
                NonEmpty::new((ArithmeticOperator::Add, expr)),
            );
        }
        evaluate(&expr)
    })
    .expect("the thread spawns");
    // DEPTH additions of 1 onto the innermost 1.
    let expected = (DEPTH + 1).to_string();
    assert_eq!(value, Some(literal(&expected, "integer")));
}

/// **A hundred thousand nested triple term constructors build one term, interned once.**
/// Interning every level's whole term — each up to the whole chain — cost the square of
/// the depth in time and memory; the chain is built as one value, and the scratch holds
/// its outermost term, the subject and predicate constants, and nothing else.
#[test]
fn a_deep_triple_constructor_chain_interns_its_outermost_term_once() {
    let (value, computed) = purrdf_stack::on_stack(128 * 1024, || {
        let iri =
            |local: &str| Expression::NamedNode(NamedNode::new_unchecked(format!("{EX}{local}")));
        let mut expr = int(7);
        for _ in 0..DEPTH {
            expr = call(Function::Triple, vec![iri("s"), iri("p"), expr]);
        }
        let ds = RdfDatasetBuilder::new().freeze().expect("an empty dataset");
        let mut ctx = EvalCtx::new(&ds);
        let schema = VarSchema::default();
        let program = Arc::new(ExprProgram::compile(&expr));
        let mut linked = Linked::link(program, &expr, &schema, &mut ctx);
        let term = linked
            .term(Some(&expr), &[], &schema, &mut ctx)
            .expect("no hard error");
        let value = term.map(|term| helpers::value_of(&ctx, term).unwrap());
        let computed = ctx.scratch.computed_count();
        drop(linked);
        drop(expr);
        (value.map(|value| triple_depth_and_core(&value)), computed)
    })
    .expect("the thread spawns");
    assert_eq!(value, Some((DEPTH, literal("7", "integer"))));
    assert_eq!(
        computed, 4,
        "the scratch holds the two IRIs, the integer and the outermost triple term"
    );
}

/// How many triple terms `value` nests, and the innermost object; the value is dropped
/// over a work list, as the term's own drop takes it apart.
fn triple_depth_and_core(value: &TermValue) -> (usize, TermValue) {
    let mut depth = 0;
    let mut at = value;
    while let TermValue::Triple { o, .. } = at {
        depth += 1;
        at = o;
    }
    (depth, at.clone())
}

#[test]
fn a_deep_if_nest_evaluates_on_a_small_stack() {
    let value = purrdf_stack::on_stack(128 * 1024, || {
        // Alternating `IF(true, e, 0)` and `IF(false, 0, e)`: every level takes the
        // branch holding the nest, so the answer is the innermost value.
        let mut expr = int(7);
        for level in 0..DEPTH {
            expr = if level.is_multiple_of(2) {
                Expression::If(
                    Child::new(boolean(true)),
                    Child::new(expr),
                    Child::new(int(0)),
                )
            } else {
                Expression::If(
                    Child::new(boolean(false)),
                    Child::new(int(0)),
                    Child::new(expr),
                )
            };
        }
        evaluate(&expr)
    })
    .expect("the thread spawns");
    assert_eq!(value, Some(literal("7", "integer")));
}

#[test]
fn a_deep_coalesce_nest_evaluates_on_a_small_stack() {
    let value = purrdf_stack::on_stack(128 * 1024, || {
        // `COALESCE(?unbound, COALESCE(?unbound, … 5))`: every level's first item is
        // unbound, so every level falls through to the nest and the answer is 5.
        let mut expr = int(5);
        for _ in 0..DEPTH {
            expr = Expression::Coalesce(vec![var("unbound"), expr].into());
        }
        evaluate(&expr)
    })
    .expect("the thread spawns");
    assert_eq!(value, Some(literal("5", "integer")));
}

#[test]
fn a_deep_not_nest_evaluates_on_a_small_stack() {
    let value = purrdf_stack::on_stack(128 * 1024, || {
        let mut expr = boolean(true);
        for _ in 0..DEPTH {
            expr = Expression::Not(Child::new(expr));
        }
        evaluate(&expr)
    })
    .expect("the thread spawns");
    // An even number of negations of `true` is `true`, an odd number `false`.
    let expected = if DEPTH.is_multiple_of(2) {
        "true"
    } else {
        "false"
    };
    assert_eq!(value, Some(literal(expected, "boolean")));
}

// ---------------------------------------------------------------------------
// linking
// ---------------------------------------------------------------------------

#[test]
fn exists_link_refuses_a_different_expression_owner() {
    let ds = dataset();
    let mut ctx = EvalCtx::new(&ds);
    let schema = VarSchema::default();
    let expr = Expression::Exists(Child::new(GraphPattern::Values {
        variables: Vec::new(),
        bindings: vec![Vec::new()],
    }));
    let other = expr.clone();
    let program = Arc::new(ExprProgram::compile(&expr));
    let mut linked = Linked::link(program, &expr, &schema, &mut ctx);
    assert_eq!(
        linked.ebv(Some(&expr), &[], &schema, &mut ctx).unwrap(),
        Some(true)
    );
    let error = linked
        .ebv(Some(&other), &[], &schema, &mut ctx)
        .unwrap_err();
    let captured = purrdf_testkit::error_capture::Capture::read(&error);
    assert_eq!(
        captured.child("cause").code,
        "eval-invariant-exists-expression-owner-changed"
    );
    assert_eq!(error.code(), Some(EvalError::INTERNAL_CODE));
    assert_eq!(
        error.to_string(),
        "internal evaluator error: an EXISTS link was run with a different expression owner"
    );
}

#[test]
fn native_stack_refusals_keep_the_original_expected_category() {
    use purrdf_testkit::error_capture::Capture;
    use thin_rust_alloc_probe::CurrentThreadWindow;

    let mut stack: super::ValStack<purrdf_core::TermId> = vec![super::Val::Ebv(Some(true))];
    let window = CurrentThreadWindow::open();
    let error = super::pop_term(&mut stack).unwrap_err();
    let copy = error.clone();
    let underflow = super::pop_term(&mut stack).unwrap_err();
    let measured = window.close();
    assert_eq!((measured.allocations, measured.requested_bytes), (0, 0));
    drop(error);
    drop(stack);

    let captured = Capture::read(&copy);
    assert_eq!(captured.code, "sparql-eval-invariant");
    assert_eq!(
        captured.child("cause").child("expected").code,
        "vm-stack-term"
    );
    assert_eq!(copy.code(), Some(EvalError::INTERNAL_CODE));
    assert_eq!(
        crate::protocol::FailureCode::from(&copy).code(),
        "native-sparql-evaluation"
    );
    assert_eq!(
        std::error::Error::source(&copy)
            .unwrap()
            .downcast_ref::<crate::EvaluatorInvariant>(),
        Some(&crate::EvaluatorInvariant::UnexpectedStackValue {
            expected: crate::StackExpectation::Term,
        })
    );
    assert_eq!(
        copy.to_string(),
        "internal evaluator error: an expression program found a stack entry that is not a term"
    );
    assert_eq!(
        Capture::read(&underflow).child("cause").code,
        "eval-invariant-vm-stack-underflow"
    );
    assert_eq!(
        underflow.to_string(),
        "internal evaluator error: an expression program popped an empty stack"
    );

    let mut stack: super::ValStack<purrdf_core::TermId> = vec![super::Val::Term(None)];
    let window = CurrentThreadWindow::open();
    let error = super::pop_ebv(&mut stack).unwrap_err();
    let measured = window.close();
    assert_eq!((measured.allocations, measured.requested_bytes), (0, 0));
    assert_eq!(
        Capture::read(&error).child("cause").child("expected").code,
        "vm-stack-boolean"
    );
    stack.push(super::Val::Ebv(Some(true)));
    assert_eq!(super::pop_ebv(&mut stack).unwrap(), Some(true));
    stack.push(super::Val::Term(None));
    assert_eq!(super::pop_term(&mut stack).unwrap(), None);
}

#[test]
fn copied_filter_exists_resolves_through_its_retained_pattern_owner() {
    let ds = dataset();
    let mut ctx = EvalCtx::new(&ds);
    let source = GraphPattern::Filter {
        expr: Expression::Exists(Child::new(GraphPattern::Values {
            variables: Vec::new(),
            bindings: vec![Vec::new()],
        })),
        inner: Child::new(GraphPattern::Values {
            variables: Vec::new(),
            bindings: vec![Vec::new()],
        }),
    };
    let copied = crate::expr::CorrelatedPattern::copy(&source, &ctx.growth).unwrap();
    let owner = crate::expr::PreparedPattern::new(copied, &ctx.growth).unwrap();
    let GraphPattern::Filter { expr, .. } = owner.as_ref() else {
        unreachable!("the copied filter keeps its variant")
    };
    ctx.active_copied_pattern = Some(owner.clone());
    let schema = VarSchema::default();
    let program = Arc::new(ExprProgram::compile(expr));
    let mut linked = Linked::link_filter_admitted(program, expr, &schema, &mut ctx).unwrap();
    assert_eq!(
        linked.ebv(None, &[], &schema, &mut ctx).unwrap(),
        Some(true)
    );
    let other = expr.clone();
    assert!(matches!(
        linked.ebv(Some(&other), &[], &schema, &mut ctx),
        Err(EvalError::Invariant(
            crate::EvaluatorInvariant::ExistsExpressionOwnerChanged
        ))
    ));
}

#[test]
fn two_ordered_exists_sites_resolve_with_their_original_patterns() {
    let present = GraphPattern::Values {
        variables: Vec::new(),
        bindings: vec![Vec::new()],
    };
    let absent = GraphPattern::Values {
        variables: Vec::new(),
        bindings: Vec::new(),
    };
    let expr = Expression::and(
        Expression::Exists(Child::new(present)),
        Expression::Not(Child::new(Expression::Exists(Child::new(absent)))),
    );
    assert_eq!(evaluate(&expr), Some(literal("true", "boolean")));
}

#[test]
fn a_link_resolves_each_variable_once_not_once_per_row() {
    let ds = dataset();
    let mut ctx = EvalCtx::new(&ds);
    let expr = Expression::and(
        Expression::Less(Child::new(var("a")), Child::new(var("b"))),
        Expression::Bound(Variable::new("a")),
    );
    let schema = VarSchema::from_vars([Variable::new("a"), Variable::new("b")]);
    let one = ctx
        .scratch
        .try_intern_checked(ctx.dataset, literal("1", "integer"))
        .unwrap();
    let two = ctx
        .scratch
        .try_intern_checked(ctx.dataset, literal("2", "integer"))
        .unwrap();
    let program = Arc::new(ExprProgram::compile(&expr));
    VarSchema::reset_index_of_calls();
    let mut linked = Linked::link(program, &expr, &schema, &mut ctx);
    let linked_calls = VarSchema::index_of_call_count();
    for _ in 0..100 {
        assert_eq!(
            linked
                .ebv(Some(&expr), &[one, two], &schema, &mut ctx)
                .expect("ebv"),
            Some(true)
        );
    }
    assert_eq!(linked_calls, 2, "one resolution per distinct variable");
    assert_eq!(
        VarSchema::index_of_call_count(),
        linked_calls,
        "none per row"
    );
}

#[test]
fn a_plan_site_compiles_once_and_every_call_shares_it() {
    let filter = GraphPattern::Filter {
        expr: Expression::Equal(Child::new(var("a")), Child::new(int(1))),
        inner: Child::new(GraphPattern::Bgp {
            patterns: Vec::new(),
        }),
    };
    let GraphPattern::Filter { expr, .. } = &filter else {
        unreachable!("built as a filter");
    };
    let ds = dataset();
    let tree = crate::plan::Tree::build(&filter);
    let mut ctx = EvalCtx::new(&ds);
    ctx.install_plan(&tree);
    let first = super::program_at(&ctx, &filter, expr)
        .unwrap()
        .caller_arc()
        .unwrap();
    let second = super::program_at(&ctx, &filter, expr)
        .unwrap()
        .caller_arc()
        .unwrap();
    assert!(
        Arc::ptr_eq(&first, &second),
        "the site's program is kept on the plan"
    );

    // A structurally equal expression that is not the node's own is compiled apart.
    let copy = expr.clone();
    let apart = super::program_at(&ctx, &filter, &copy)
        .unwrap()
        .caller_arc()
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &apart));
}
