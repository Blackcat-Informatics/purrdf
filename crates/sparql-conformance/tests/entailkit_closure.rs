// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The W3C OWL 2 RL and SPARQL entailment suites over EntailKit's closures.

use std::sync::Arc;

use ::entailkit::entailment::Profile;
use purrdf_core::{RdfDataset, RdfDatasetBuilder, SparqlResult, TermFactory, TermValue};
use purrdf_iri::vocab::{owl, rdf};
use purrdf_sparql_conformance::entailkit::{
    Graded, NoClosure, Row, answer_both, close, grade_beyond_closure, grade_by_extension,
    grade_by_public_operations, grade_caller, grade_owl_rl, grade_sparql, offered, scoped,
};
use purrdf_sparql_conformance::{manifest, owl2_rl, run, scoping};

/// Print every row and count the agreements of each side.
fn report(suite: &str, rows: &[Row]) -> (usize, usize) {
    let agrees = |side: fn(&Row) -> &Graded| {
        rows.iter()
            .filter(|row| *side(row) == Graded::Agrees)
            .count()
    };
    for row in rows {
        println!(
            "{suite}\t{}\t{:?}\t{:?}\t{:?}\t{}\tunrestricted {:?}",
            row.name, row.regime, row.entailkit, row.purrdf, row.native_step, row.unrestricted
        );
    }
    let counts = (agrees(|row| &row.entailkit), agrees(|row| &row.purrdf));
    println!(
        "{suite}: total {} entailkit {} purrdf (both routes) {}",
        rows.len(),
        counts.0,
        counts.1
    );
    counts
}

/// The PurRDF agreements of the rows with a closure route and of the rows without one,
/// counted apart, with the names of the closure rows where PurRDF disagrees.
fn purrdf_by_route(rows: &[Row]) -> (usize, usize, Vec<&str>) {
    let closure = rows.iter().filter(|row| row.regime.is_some());
    let closure_agrees = closure
        .clone()
        .filter(|row| row.purrdf == Graded::Agrees)
        .count();
    let differs: Vec<&str> = closure
        .filter(|row| row.purrdf != Graded::Agrees)
        .map(|row| row.name.as_str())
        .collect();
    let native_agrees = rows
        .iter()
        .filter(|row| row.regime.is_none() && row.purrdf == Graded::Agrees)
        .count();
    (closure_agrees, native_agrees, differs)
}

#[test]
fn owl2_rl_suite() {
    let root = owl2_rl::suite_root();
    let imports = owl2_rl::vendored_imports(&root).unwrap();
    let rows: Vec<_> = owl2_rl::discover(&root)
        .unwrap()
        .iter()
        .map(|case| grade_owl_rl(case, &imports).unwrap())
        .collect();
    assert_eq!(rows.len(), 50);
    assert_eq!(report("owl2-rl", &rows), (34, 35));
}

#[test]
fn sparql_entailment_suite() {
    let path = purrdf_testkit::paths::workspace_root!()
        .join("crates/sparql-conformance/suite/w3c-sparql11/entailment/manifest.ttl");
    let mut control =
        purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
    let cases = manifest::load(&path).unwrap();
    let rows: Vec<_> = cases
        .iter()
        .map(|case| grade_sparql(case, &mut control).unwrap())
        .collect();
    assert_eq!(rows.len(), 70);
    let counts = report("sparql-entailment", &rows);
    // Every case through the route the conformance caller takes, which is a third grade
    // beside the two closures: it answers a case declaring OWL-Direct by that regime.
    for (case, row) in cases.iter().zip(&rows) {
        let caller = grade_caller(case, &mut control);
        println!("caller\t{}\t{}\t{caller:?}", case.iri, row.native_step);
        assert_eq!(caller, Graded::Agrees, "{}", row.name);
    }
    // EntailKit offers no regime of these cases, so only the native route answers them.
    let native: Vec<_> = rows.iter().filter(|row| row.regime.is_none()).collect();
    for row in &native {
        println!(
            "native\t{}\t{}\t{:?}",
            row.name, row.native_step, row.purrdf
        );
        assert!(
            matches!(row.entailkit, Graded::NoClosure(NoClosure::Unsupported(_))),
            "{row:?}"
        );
        assert_eq!(row.purrdf, Graded::Agrees, "{}", row.name);
    }
    let (closure_agrees, native_agrees, differs) = purrdf_by_route(&rows);
    let closure_rows = rows.iter().filter(|row| row.regime.is_some()).count();
    println!(
        "sparql-entailment: purrdf closure route {closure_agrees} of {closure_rows}, \
         native route {native_agrees} of {}; closure differences {differs:?}",
        native.len()
    );
    assert_eq!(counts.0, 46, "EntailKit agreements");
    assert_eq!((closure_rows, closure_agrees), (48, 46));
    let stems: Vec<&str> = differs
        .iter()
        .map(|name| name.split(':').next().unwrap_or(name))
        .collect();
    assert_eq!(stems, ["sparqldl-11.rq", "sparqldl-12.rq"]);
    assert_eq!((native.len(), native_agrees), (22, 22));
}

/// The RDFS closure of a TriG document.
fn close_text(trig: &str) -> Result<Arc<RdfDataset>, NoClosure> {
    let data = purrdf::parse_dataset(trig.as_bytes(), "application/trig", None).unwrap();
    close(&data, Profile::Rdfs)
}

/// The adapter compares one plain graph. A named graph and a triple term are unsupported,
/// not a negative result, and the same statements in the default graph still close.
#[test]
fn a_form_the_adapter_does_not_cover_is_unsupported() {
    const PREFIX: &str = "PREFIX : <http://example.org/>\n";
    for (form, reason) in [
        (":g { _:b :p :o }", "the premise has a named graph"),
        (
            "_:b :p :o . :g { _:b :p :o }",
            "the premise has a named graph",
        ),
        (":s :p <<( _:b :p :o )>> .", "the premise has a triple term"),
    ] {
        assert_eq!(
            close_text(&format!("{PREFIX}{form}")).err(),
            Some(NoClosure::Unsupported(reason.to_owned())),
            "{form}"
        );
    }
    assert!(close_text(&format!("{PREFIX}_:b :p :o .")).is_ok());
}

/// The positive cases that take a step beyond materialization which adds an assumption to
/// the premise, with each assumption a refutation adds.
const ASSUMED: [(&str, &[[&str; 3]]); 9] = [
    ("chain2trans1", &[]),
    ("disjointclasses-001", &[["Stewie", rdf::TYPE, "Girl"]]),
    (
        "disjointclasses-003",
        &[["Stewie", rdf::TYPE, "Girl"], ["Stewie", rdf::TYPE, "Dog"]],
    ),
    (
        "new-feature-disjointdataproperties-002",
        &[
            ["Peter", owl::SAME_AS, "Peter_Griffin"],
            ["Peter", owl::SAME_AS, "Petre"],
            ["Peter_Griffin", owl::SAME_AS, "Petre"],
        ],
    ),
    (
        "new-feature-disjointobjectproperties-001",
        &[["Peter", owl::SAME_AS, "Lois"]],
    ),
    (
        "new-feature-disjointobjectproperties-002",
        &[
            ["Peter", owl::SAME_AS, "Lois"],
            ["Peter", owl::SAME_AS, "StewieJr"],
            ["Lois", owl::SAME_AS, "StewieJr"],
        ],
    ),
    (
        "new-feature-objectqcr-002",
        &[["Stewie", rdf::TYPE, "Woman"]],
    ),
    (
        "owl2-rl-rules-fp-differentfrom",
        &[["Y1", owl::SAME_AS, "Y2"]],
    ),
    (
        "owl2-rl-rules-ifp-differentfrom",
        &[["X1", owl::SAME_AS, "X2"]],
    ),
];

/// EntailKit decides each case of [`ASSUMED`] from the premise and one assumption at a time.
/// These are answers of a caller over the engine, so they are no part of the closure counts.
#[test]
fn entailkit_discharges_the_cases_that_assume() {
    let root = owl2_rl::suite_root();
    let imports = owl2_rl::vendored_imports(&root).unwrap();
    let cases = owl2_rl::discover(&root).unwrap();
    let local = |term: &TermValue| {
        let iri = term.as_iri().expect("a named term");
        iri.rsplit('/').next().unwrap().to_owned()
    };
    let (mut refusals, mut instances) = (0, 0);
    for (name, assumptions) in ASSUMED {
        let case = cases.iter().find(|case| case.name == name).expect(name);
        let beyond = grade_beyond_closure(case, &imports).unwrap_or_else(|e| panic!("{name}: {e}"));
        for step in beyond.refuted.iter().chain(&beyond.frozen) {
            println!(
                "assumed\t{name}\t{}\t{} controls\t{} refused\t{:?}",
                step.established, step.controls, step.refused, step.added
            );
            assert!(step.established && step.controls > 0, "{name}: {step:?}");
        }
        let added: Vec<_> = beyond
            .refuted
            .iter()
            .flat_map(|step| &step.added)
            .map(|[s, p, o]| [local(s), p.as_iri().unwrap().to_owned(), local(o)])
            .collect();
        assert_eq!(added, assumptions, "{name}");
        refusals += beyond.refuted.len();
        instances += beyond.frozen.len();
    }
    println!(
        "assumed: {} cases, {refusals} refusals, {instances} frozen",
        ASSUMED.len()
    );
    assert_eq!((refusals, instances), (13, 1));
}

/// Every OWL 2 RL case once, by what establishes it: EntailKit's closure alone, a caller
/// step over that closure, or PurRDF's extension rule. A positive case the closure misses is
/// offered to every step. So is every negative case, and each step has to refuse it.
#[test]
fn owl2_rl_cases_by_what_establishes_them() {
    let root = owl2_rl::suite_root();
    let imports = owl2_rl::vendored_imports(&root).unwrap();
    let cases = owl2_rl::discover(&root).unwrap();
    let (mut closure, mut caller, mut extension, mut combined) = (0, 0, 0, 0);
    let mut unsound = Vec::new();
    println!("four\tcase\tdirection\tclosure\tcaller\textension\tcombined\tsource");
    for case in &cases {
        let positive = case.direction.expects_match();
        let held = grade_owl_rl(case, &imports).unwrap().entailkit == Graded::Agrees;
        let (mut by_caller, mut by_extension) = (None, None);
        if !(positive && held) {
            let assumed = grade_beyond_closure(case, &imports);
            let public = grade_by_public_operations(case, &imports);
            let extended = grade_by_extension(case, &imports);
            println!("detail\t{}\tassumption\t{assumed:?}", case.name);
            println!("detail\t{}\tpublic\t{public:?}", case.name);
            println!("detail\t{}\textension\t{extended:?}", case.name);
            let discharged = assumed.is_ok_and(|beyond| {
                let mut steps = beyond.refuted.iter().chain(&beyond.frozen).peekable();
                steps.peek().is_some() && steps.all(|step| step.established && step.controls > 0)
            });
            by_caller = discharged
                .then(|| "assumption".to_owned())
                .or_else(|| public.ok().map(|found| found.mechanism));
            by_extension = extended.ok().map(|found| found.mechanism);
        }
        if !positive && (by_caller.is_some() || by_extension.is_some()) {
            unsound.push(case.name.clone());
        }
        let established = held || (positive && (by_caller.is_some() || by_extension.is_some()));
        println!(
            "four\t{}\t{}\t{held}\t{}\t{}\t{established}\t{}",
            case.name,
            case.direction.label(),
            by_caller.is_some(),
            by_extension.is_some(),
            if held {
                "closure"
            } else {
                by_caller
                    .as_deref()
                    .or(by_extension.as_deref())
                    .unwrap_or("none")
            }
        );
        closure += usize::from(held);
        caller += usize::from(by_caller.is_some());
        extension += usize::from(by_extension.is_some());
        combined += usize::from(established);
    }
    println!(
        "four: total {} closure {closure} caller {caller} extension {extension} combined {combined}",
        cases.len()
    );
    assert_eq!(unsound, Vec::<String>::new());
    assert_eq!(
        (cases.len(), closure, caller, extension, combined),
        (50, 34, 15, 1, 50)
    );
}

/// The rows of an outcome, each cell put through `name` and rendered, in one order.
fn cells(
    outcome: &Result<run::RunOutcome, run::RunFailure>,
    name: fn(TermValue) -> TermValue,
) -> Vec<String> {
    let Ok(run::RunOutcome::Eval {
        result: SparqlResult::Solutions { rows, .. },
        ..
    }) = outcome
    else {
        panic!("no solutions")
    };
    let mut cells: Vec<_> = rows
        .iter()
        .map(|row| {
            let row: Vec<_> = row.iter().map(|cell| cell.clone().map(name)).collect();
            format!("{row:?}")
        })
        .collect();
    cells.sort();
    cells
}

fn sparql_case(name: &str) -> manifest::SparqlTestCase {
    let path = purrdf_testkit::paths::workspace_root!()
        .join("crates/sparql-conformance/suite/w3c-sparql11/entailment/manifest.ttl");
    let cases = manifest::load(&path).unwrap();
    let found = cases.into_iter().find(|case| case.name.starts_with(name));
    found.unwrap_or_else(|| panic!("no case {name}"))
}

/// Each query is one basic graph pattern, so its rows are the bindings of that pattern:
/// where they differ is the first point at which the two closures differ.
#[test]
fn the_disputed_sparql_cases_by_their_bindings() {
    let answers = |name: &str| {
        let case = sparql_case(name);
        let profile = offered(&case).unwrap();
        // EntailKit's closure names each node of the data by its scoped label. Naming
        // PurRDF's answers the same way maps the nodes of both one to one.
        let [entailkit, native] = answer_both(&case, profile).unwrap();
        let sides = [
            (entailkit, (|term| term) as fn(TermValue) -> TermValue),
            (native, scoped),
        ]
        .map(|(side, name)| {
            let restricted = cells(&side.restricted.unwrap(), name);
            let unrestricted = cells(&side.unrestricted.unwrap(), name);
            (restricted, unrestricted)
        });
        for (side, (restricted, unrestricted)) in ["entailkit", "purrdf"].iter().zip(&sides) {
            println!("bindings\t{name}\t{profile:?}\t{side}\trestricted {restricted:#?}");
            println!("bindings\t{name}\t{profile:?}\t{side}\tunrestricted {unrestricted:#?}");
        }
        sides
    };
    for (name, open, held) in [
        ("RDFS inference test to show that neither literals", 4, 0),
        ("sparqldl-04.rq: bug fixing test", 8, 2),
    ] {
        let [(restricted, unrestricted), native] = answers(name);
        assert_eq!(
            (unrestricted.len(), restricted.len()),
            (open, held),
            "{name}"
        );
        assert_eq!(native.0, restricted, "{name}");
    }
    // The query of `-11` asks for the range of `:parent` and that of `-12` for the domain of
    // `:child`, whatever the titles say.
    for name in ["sparqldl-11.rq: domain test", "sparqldl-12.rq: range test"] {
        let [entailkit, native] = answers(name);
        assert_eq!(entailkit.0, native.0, "{name}");
    }
}

/// The restriction acts on the solutions of a basic graph pattern, before an aggregate
/// counts them or `OPTIONAL` joins them; it leaves the nodes of the data and the witness of
/// a query's own blank node, and a kept solution keeps its multiplicity.
#[test]
fn a_created_node_witnesses_and_does_not_bind() {
    let mut case = sparql_case("sparqldl-04.rq: bug fixing test");
    let mut b = RdfDatasetBuilder::new();
    let given = TermValue::blank("given");
    let mut id = |term: &TermValue| b.intern_value(term).unwrap();
    let [s, t, p, q] = ["s", "t", "p", "q"].map(|n| id(&TermValue::iri(format!("http://e/{n}"))));
    let [known, made] = [&given, &TermValue::blank("made")].map(&mut id);
    for (s, p, o) in [
        (s, p, known),
        (s, p, made),
        (s, q, known),
        (s, q, made),
        (t, q, made),
    ] {
        b.push_quad(s, p, o, None).unwrap();
    }
    let closure = b.freeze().unwrap();
    let scope = Arc::new([given].into());
    case.base = "http://e/".to_owned();
    let count = |query: &str| {
        cells(
            &scoping::evaluate_in_scope(&case, query, &closure, &scope),
            |term| term,
        )
        .len()
    };
    assert_eq!(count("SELECT ?o { <s> <p> ?o }"), 1);
    assert_eq!(
        count("SELECT ?s { ?s <q> _:any }"),
        3,
        "two for s, one for t"
    );
    assert_eq!(
        count("SELECT ?s { ?s <q> ?o }"),
        1,
        "an unprojected variable binds too"
    );
    assert_eq!(
        count("SELECT ?s ?o { ?s <q> _:any OPTIONAL { ?s <p> ?o } }"),
        3
    );
    assert_eq!(
        count("SELECT ?s { { ?s <q> ?o } UNION { ?s <q> ?o } }"),
        2,
        "each arm keeps its solution"
    );
    assert_eq!(
        count("SELECT ?n { { SELECT (COUNT(*) AS ?n) { <s> <p> ?o } } FILTER(?n = 1) }"),
        1
    );
}

/// The OWL 2 RL suite with EntailKit's closure as the closure route, and the caller step
/// and the extension of the harness after it. A positive case agrees when its target is in
/// that closure, or one of the two steps establishes it. A negative case agrees when its
/// target is not in the closure.
#[test]
fn owl2_rl_suite_with_entailkit_closure() {
    let root = owl2_rl::suite_root();
    let imports = owl2_rl::vendored_imports(&root).unwrap();
    let cases = owl2_rl::discover(&root).unwrap();
    let mut by = [0_usize; 5];
    let mut failing = Vec::new();
    for case in &cases {
        let row = grade_owl_rl(case, &imports).unwrap();
        let by_closure = row.entailkit == Graded::Agrees;
        let by_extension = grade_by_extension(case, &imports).is_ok();
        let by_caller = grade_by_public_operations(case, &imports).is_ok();
        // Refutation and frozen steps, each established with its controls discriminating:
        // the same kind of step the native chase runs for these cases.
        let by_assumption = grade_beyond_closure(case, &imports).is_ok_and(|beyond| {
            !(beyond.refuted.is_empty() && beyond.frozen.is_empty())
                && beyond
                    .refuted
                    .iter()
                    .chain(&beyond.frozen)
                    .all(|step| step.established && step.controls > 0)
        });
        let agrees = if case.direction.expects_match() {
            by_closure || by_extension || by_caller || by_assumption
        } else {
            by_closure
        };
        let slot = match (by_closure, by_extension, by_caller, by_assumption) {
            (true, _, _, _) => 0,
            (false, true, _, _) => 1,
            (false, false, true, _) => 2,
            (false, false, false, true) => 3,
            _ => 4,
        };
        by[slot] += 1;
        let step = ["closure", "extension", "caller", "assumption", "none"][slot];
        println!(
            "owl2-rl-entailkit-closure: case {} step {step} agrees {agrees}",
            case.name
        );
        if !agrees {
            failing.push(case.name.clone());
        }
    }
    println!(
        "owl2-rl-entailkit-closure: agreed {} total {}",
        cases.len() - failing.len(),
        cases.len()
    );
    println!(
        "owl2-rl-entailkit-closure: by closure {} extension {} caller {} assumption {} none {}",
        by[0], by[1], by[2], by[3], by[4]
    );
    for name in &failing {
        println!("owl2-rl-entailkit-closure: not agreed {name}");
    }
    assert_eq!(cases.len(), 50);
    assert_eq!(failing, Vec::<String>::new(), "every OWL 2 RL case agrees");
    assert_eq!(by, [34, 1, 6, 9, 0], "the mechanism of each agreement");
}
