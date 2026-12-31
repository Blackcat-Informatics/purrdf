// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench targets are not public API, so the workspace `missing_docs` lint is
// not asked of their items.
#![allow(missing_docs)]

//! Forward-materialization chase benchmark.
//!
//! Builds a synthetic subclass chain `C0 ⊑ C1 ⊑ … ⊑ C{n}` with one instance per
//! class, then materializes the RDFS closure. The subClassOf-transitivity +
//! instance-typing rules produce O(n²) inferred triples, so this makes the
//! semi-naive fixpoint cost visible to regression tracking. Report-only.
//!
//! # The multi-graph lane
//!
//! `rdfs_dataset` closes the SAME terminology with the instances spread over `g`
//! named graphs — the layout PurRDF's defined dataset semantics exists for. Each
//! named graph is closed against the union of itself and the default graph, so the
//! run is `1 + g` evaluations of one program and the cost is expected to grow with
//! `g`. It is measured rather than asserted: this bench exists so a later change to
//! the per-graph seeding has a number to move, not so a speedup can be claimed.
//!
//! The simple entailment lane measures endpoint selection against a growing
//! predicate bucket, with a broad enumeration over the same closure as a control.
//! The literal lane closes a growing number of distinct literals under OWL-RL, once
//! consistent and once with a functional property that has two values. Its cost is
//! expected to grow with the literals, not with the pairs of them.
//! The equality lane closes instances of a class hierarchy under OWL-RL, once with no
//! `owl:sameAs` in the source and once with an alias for every tenth instance. The first
//! shows what the assertions `eq-ref` makes about every term cost by themselves.
//! The refutation lane shrinks alternate supports and checks its warrant as
//! unrelated source axioms grow.

use std::sync::Arc;

use purrdf_testkit::bench::{Bench, BenchmarkId, bench_group, bench_main};

use purrdf_core::{RdfDataset, RdfDatasetBuilder, RdfLiteral, TermValue};
use purrdf_entail::{
    EntailError, EntailmentOutcome, EntailmentWarrant, ImportMap, Materialization, QNode, QTriple,
    Regime, certain_answers, entails, materialize, verify,
};

use purrdf_iri::vocab::owl::{
    CLASS, COMPLEMENT_OF, DIFFERENT_FROM, DISJOINT_WITH, FUNCTIONAL_PROPERTY,
    PROPERTY_DISJOINT_WITH, SAME_AS,
};
use purrdf_iri::vocab::rdf::TYPE;
use purrdf_iri::vocab::rdfs::{SUB_CLASS_OF as SUBCLASSOF, SUB_PROPERTY_OF};

/// The fixture namespace. `example.org` per the project rule: a bench mints no
/// vocabulary of its own, and a reserved-for-documentation authority is the only
/// one it may put in a term.
const EX: &str = "http://example.org/";

/// `C{i} subClassOf C{i+1}` for i in 0..n, plus `x{i} a C{i}`.
fn hierarchy(n: usize) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let sco = b.intern_iri(SUBCLASSOF).unwrap();
    let ty = b.intern_iri(TYPE).unwrap();
    for i in 0..n {
        let ci = b.intern_iri(&format!("{EX}C{i}")).unwrap();
        let cj = b.intern_iri(&format!("{EX}C{}", i + 1)).unwrap();
        b.push_quad(ci, sco, cj, None).unwrap();
        let xi = b.intern_iri(&format!("{EX}x{i}")).unwrap();
        b.push_quad(xi, ty, ci, None).unwrap();
    }
    b.freeze().expect("freeze")
}

/// The same terminology in the DEFAULT graph, with the `n` instances dealt round-robin
/// into `graphs` named graphs.
///
/// The real-world layout, and the one the defined dataset semantics is for: schema in the
/// default graph, instances in named graphs. `graphs == 0` is the single-graph control —
/// every instance in the default graph — so the two ends of the sweep are directly
/// comparable.
fn dataset_hierarchy(n: usize, graphs: usize) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let sco = b.intern_iri(SUBCLASSOF).unwrap();
    let ty = b.intern_iri(TYPE).unwrap();
    let names: Vec<_> = (0..graphs)
        .map(|g| b.intern_iri(&format!("{EX}g{g}")).unwrap())
        .collect();
    for i in 0..n {
        let ci = b.intern_iri(&format!("{EX}C{i}")).unwrap();
        let cj = b.intern_iri(&format!("{EX}C{}", i + 1)).unwrap();
        b.push_quad(ci, sco, cj, None).unwrap();
        let xi = b.intern_iri(&format!("{EX}x{i}")).unwrap();
        let g = names.get(i % graphs.max(1)).copied();
        b.push_quad(xi, ty, ci, g).unwrap();
    }
    b.freeze().expect("freeze")
}

fn bench_chase(c: &mut Bench) {
    let mut group = c.benchmark_group("rdfs_chase");
    for &n in &[16usize, 64] {
        let ds = hierarchy(n);
        group.bench_with_input(BenchmarkId::from_parameter(n), &ds, |bch, ds| {
            bch.iter(|| materialize(ds, Materialization::Rdfs).expect("materialize"));
        });
    }
    group.finish();
}

/// The per-graph closure's cost as the graph COUNT grows, with the work held fixed.
fn bench_dataset(c: &mut Bench) {
    let mut group = c.benchmark_group("rdfs_dataset");
    for &graphs in &[0usize, 1, 4, 16] {
        let ds = dataset_hierarchy(32, graphs);
        group.bench_with_input(BenchmarkId::from_parameter(graphs), &ds, |bch, ds| {
            bch.iter(|| materialize(ds, Materialization::Rdfs).expect("materialize"));
        });
    }
    group.finish();
}

/// Vary the number of triples sharing a predicate. The ground subject
/// has one answer, while the open subject ranges over the whole bucket.
fn bench_certain_answers(c: &mut Bench) {
    let mut group = c.benchmark_group("simple_certain_answers");
    let predicate = format!("{EX}predicate");
    let imports = ImportMap::default();
    for n in [1_024, 8_192] {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri(&predicate).expect("predicate");
        for i in 0..n {
            let s = b.intern_iri(&format!("{EX}s{i}")).expect("subject");
            let o = b.intern_iri(&format!("{EX}o{i}")).expect("object");
            b.push_quad(s, p, o, None).expect("triple");
        }
        let ds = b.freeze().expect("freeze");
        for (name, subject) in [
            (
                "ground",
                QNode::Term(TermValue::Iri(format!("{EX}s{}", n - 1))),
            ),
            ("open", QNode::Var("s".to_owned())),
        ] {
            let pattern = [QTriple {
                s: subject,
                p: QNode::Term(TermValue::iri(&predicate)),
                o: QNode::Var("o".to_owned()),
            }];
            group.bench_with_input(BenchmarkId::new(name, n), &pattern, |bch, pattern| {
                bch.iter(|| {
                    certain_answers(&ds, pattern, Regime::Simple, &imports).expect("answers")
                });
            });
        }
    }
    group.finish();
}

/// `n` subjects with one distinct `xsd:string` each. With `clash`, one of them has a second
/// value of a functional property, which `dt-diff` and `eq-diff1` refuse.
fn distinct_literals(n: usize, clash: bool) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let [ty, functional, key, label] = [
        TYPE,
        FUNCTIONAL_PROPERTY,
        "http://example.org/key",
        "http://example.org/label",
    ]
    .map(|iri| b.intern_iri(iri).unwrap());
    b.push_quad(key, ty, functional, None).unwrap();
    for i in 0..n {
        let s = b.intern_iri(&format!("{EX}s{i}")).unwrap();
        let o = b
            .intern_literal(RdfLiteral::simple(format!("value {i}")))
            .unwrap();
        b.push_quad(s, label, o, None).unwrap();
        if clash && i < 2 {
            let s = b.intern_iri(&format!("{EX}s0")).unwrap();
            b.push_quad(s, key, o, None).unwrap();
        }
    }
    b.freeze().expect("freeze")
}

fn bench_literals(c: &mut Bench) {
    let mut group = c.benchmark_group("owl_rl_literals");
    for &n in &[250usize, 1_000, 4_000] {
        for (name, clash) in [("distinct", false), ("clash", true)] {
            let ds = distinct_literals(n, clash);
            group.bench_with_input(BenchmarkId::new(name, n), &ds, |bch, ds| {
                bch.iter(|| {
                    let closed = materialize(ds, Materialization::OwlRl);
                    if clash {
                        assert!(matches!(closed, Err(EntailError::Inconsistent(_))));
                    } else {
                        assert!(closed.is_ok());
                    }
                });
            });
        }
    }
    group.finish();
}

/// `n` instances in a chain of `ex:next`, dealt over eight classes of one hierarchy. With
/// `aliased`, every tenth has a second name.
fn linked_instances(n: usize, aliased: bool) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let [ty, subclass, same, next] = [TYPE, SUBCLASSOF, SAME_AS, "http://example.org/next"]
        .map(|iri| b.intern_iri(iri).unwrap());
    let classes: Vec<_> = (0..8)
        .map(|c| b.intern_iri(&format!("{EX}C{c}")).unwrap())
        .collect();
    for pair in classes.windows(2) {
        b.push_quad(pair[0], subclass, pair[1], None).unwrap();
    }
    for i in 0..n {
        let s = b.intern_iri(&format!("{EX}s{i}")).unwrap();
        let o = b.intern_iri(&format!("{EX}s{}", i + 1)).unwrap();
        b.push_quad(s, next, o, None).unwrap();
        b.push_quad(s, ty, classes[i % classes.len()], None)
            .unwrap();
        if aliased && i % 10 == 0 {
            let alias = b.intern_iri(&format!("{EX}alias{i}")).unwrap();
            b.push_quad(s, same, alias, None).unwrap();
        }
    }
    b.freeze().expect("freeze")
}

fn bench_equality(c: &mut Bench) {
    let mut group = c.benchmark_group("owl_rl_equality");
    for &n in &[1_000usize, 8_000] {
        for (name, aliased) in [("reflexive", false), ("aliased", true)] {
            let ds = linked_instances(n, aliased);
            group.bench_with_input(BenchmarkId::new(name, n), &ds, |bch, ds| {
                bch.iter(|| materialize(ds, Materialization::OwlRl).expect("materialize"));
            });
        }
    }
    group.finish();
}

fn refutation_premise(unrelated: usize) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let [boy, girl, member, alternate] = ["Boy", "Girl", "Stewie", "AlternateBoy"]
        .map(|name| builder.intern_iri(&format!("{EX}{name}")).unwrap());
    let [ty, class, disjoint, subclass] =
        [TYPE, CLASS, DISJOINT_WITH, SUBCLASSOF].map(|iri| builder.intern_iri(iri).unwrap());
    for [s, p, o] in [
        [boy, ty, class],
        [girl, ty, class],
        [boy, disjoint, girl],
        [member, ty, boy],
        [member, ty, alternate],
        [alternate, subclass, boy],
    ] {
        builder.push_quad(s, p, o, None).unwrap();
    }
    for index in 0..unrelated {
        let iri = builder
            .intern_iri(&format!("{EX}Unrelated/{index}"))
            .unwrap();
        builder.push_quad(iri, ty, class, None).unwrap();
    }
    builder.freeze().unwrap()
}

fn named_role_premise(unrelated: usize) -> (Arc<RdfDataset>, Arc<RdfDataset>) {
    let mut builder = RdfDatasetBuilder::new();
    let [
        member,
        left,
        right,
        p,
        q,
        alternate,
        graph,
        disjoint,
        sub,
        ty,
        class,
    ] = [
        "http://example.org/member",
        "http://example.org/left",
        "http://example.org/right",
        "http://example.org/p",
        "http://example.org/q",
        "http://example.org/alternate",
        "http://example.org/named/",
        PROPERTY_DISJOINT_WITH,
        SUB_PROPERTY_OF,
        TYPE,
        CLASS,
    ]
    .map(|iri| builder.intern_iri(iri).unwrap());
    for [s, pred, o] in [
        [p, disjoint, q],
        [member, p, left],
        [member, q, right],
        [member, alternate, left],
        [alternate, sub, p],
    ] {
        builder.push_quad(s, pred, o, None).unwrap();
    }
    builder.push_quad(member, p, left, Some(graph)).unwrap();
    for index in 0..unrelated {
        let iri = builder
            .intern_iri(&format!("{EX}Unrelated/{index}"))
            .unwrap();
        builder.push_quad(iri, ty, class, None).unwrap();
    }
    let premise = builder.freeze().unwrap();
    let mut target = RdfDatasetBuilder::new();
    let [left, neq, right] = [
        "http://example.org/left",
        DIFFERENT_FROM,
        "http://example.org/right",
    ]
    .map(|iri| target.intern_iri(iri).unwrap());
    target.push_quad(left, neq, right, None).unwrap();
    (premise, target.freeze().unwrap())
}

fn bench_refutation_shrink(c: &mut Bench) {
    let mut builder = RdfDatasetBuilder::new();
    let [member, girl, ty, class, complement] = [
        "http://example.org/Stewie",
        "http://example.org/Girl",
        TYPE,
        CLASS,
        COMPLEMENT_OF,
    ]
    .map(|iri| builder.intern_iri(iri).unwrap());
    let node = builder
        .intern_blank("notGirl", purrdf_core::BlankScope::DEFAULT)
        .unwrap();
    for [s, p, o] in [
        [girl, ty, class],
        [node, ty, class],
        [node, complement, girl],
        [member, ty, node],
    ] {
        builder.push_quad(s, p, o, None).unwrap();
    }
    let conclusion = builder.freeze().unwrap();
    let imports = ImportMap::default();
    let mut group = c.benchmark_group("owl_rl_refutation_shrink");
    for count in [16, 64] {
        let named = named_role_premise(count);
        for (id, premise, target) in [
            (
                BenchmarkId::from_parameter(count),
                refutation_premise(count),
                &conclusion,
            ),
            (BenchmarkId::new("named_role", count), named.0, &named.1),
        ] {
            group.bench_with_input(id, &premise, |bch, premise| {
                bch.iter(|| {
                    let EntailmentOutcome::Entailed(warrant @ EntailmentWarrant::Refutation(_)) =
                        entails(premise, target, Regime::OwlRl, &imports)
                            .unwrap()
                            .into_parts()
                            .0
                    else {
                        panic!("expected a refutation warrant");
                    };
                    assert!(verify(&warrant, premise, target));
                });
            });
        }
    }
    group.finish();
}

bench_group!(
    benches,
    bench_chase,
    bench_dataset,
    bench_certain_answers,
    bench_literals,
    bench_equality,
    bench_refutation_shrink
);
bench_main!(benches);
