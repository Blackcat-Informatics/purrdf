// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! ShEx 2.1 validation conformance over the vendored shexTest corpus
//! (`vectors/shexTest/validation/manifest.ttl`, upstream tag v2.1.0).
//!
//! The manifest is parsed as Turtle (via the `purrdf-rdf` dev-dependency);
//! each `sht:ValidationTest` / `sht:ValidationFailure` entry loads its
//! schema (ShExC, with the schema URL as base), its data graph (Turtle,
//! with the data URL as base) and its focus/shape (or shape-map JSON), runs
//! [`purrdf_shex::validate_exact`] over the schema parsed as an
//! [`purrdf_shex::ExactSchema`] (the path the CLI and the bindings take), checks
//! that [`purrdf_shex::validate_with`] over the plain AST gives the same result,
//! and compares the verdict.
//!
//! * **SKIP**: the trait-skip list ([`SKIP_TRAITS`]) is now **empty** — every
//!   trait in the corpus is exercised (`Import` resolved, `SemanticAction`
//!   dispatched via the Test extension, `Greedy`/`Exhaustive`/`OutsideBMP`
//!   attempted). The harness asserts nothing is skipped so a regression that
//!   re-adds a skip is caught. The `Import` (32/32) and `SemanticAction`
//!   (22/22) trait totals are additionally locked by exact-count assertions,
//!   so a silent drop in classified/attempted entries under those traits is
//!   caught even though every entry still passes.
//! * **XFAIL**: genuine engine gaps, listed exactly (name + reason). A
//!   passing xfail fails the harness (a stale ledger is a test error).

#[path = "support/corpus.rs"]
mod corpus;

use purrdf_core::FastMap;
use purrdf_testkit::cases::{CaseRecord, Grade, RowUnit, SliceRecord, Source};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use purrdf_rdf::{DatasetView, GraphMatch, RdfDataset, TermId, TermValue, parse_dataset};
use purrdf_shex::{
    ConformanceStatus, ExactSchema, ResultShapeMap, SemAct, SemActRegistry, ShapeExpr,
    ShapeSelector, ShexError, ValidationOptions, parse_shexc, validate_exact, validate_with,
};

/// The corpus is byte-frozen; drift in the entry count means the vectors
/// were touched, which this harness must notice.
const ENTRY_COUNT: usize = 1105;

/// The URL prefix the vendored tree mirrors.
const CORPUS_URL: &str = "https://raw.githubusercontent.com/shexSpec/shexTest/master/";

/// Traits this engine deliberately does not implement (skipped, counted). The
/// engine now runs every trait in the corpus, so this list is empty and the
/// harness asserts nothing is skipped.
const SKIP_TRAITS: &[&str] = &[];

/// Genuine engine gaps: entries expected to produce the WRONG verdict, each
/// with a reason. A passing xfail fails the harness.
const XFAIL: &[(&str, &str)] = &[];

/// The slice of the shexTest validation manifest.
const SLICE: &str = "shex/validation";

// ── vocabulary ──────────────────────────────────────────────────────────────

const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
const SHT: &str = "http://www.w3.org/ns/shacl/test-suite#";
use purrdf_iri::vocab::rdf::NS as RDF;

fn url_to_path(url: &str) -> PathBuf {
    let rest = url
        .strip_prefix(CORPUS_URL)
        .unwrap_or_else(|| panic!("URL outside the vendored corpus: {url}"));
    corpus::shex_test().join(rest)
}

// ── manifest access ─────────────────────────────────────────────────────────

struct Manifest {
    ds: Arc<RdfDataset>,
}

impl Manifest {
    fn load() -> Self {
        let path = corpus::shex_test().join("validation/manifest.ttl");
        let text = fs::read_to_string(&path).expect("read validation manifest");
        let ds = parse_dataset(
            text.as_bytes(),
            "text/turtle",
            Some(&format!("{CORPUS_URL}validation/manifest")),
        )
        .expect("parse validation manifest");
        Self { ds }
    }

    fn named(&self, iri: &str) -> Option<TermId> {
        self.ds.as_ref().term_id_by_value(&TermValue::iri(iri))
    }

    fn objects(&self, s: TermId, p: &str) -> Vec<TermId> {
        let Some(pid) = self.named(p) else {
            return Vec::new();
        };
        self.ds
            .quads_for_pattern(Some(s), Some(pid), None, GraphMatch::Any)
            .map(|q| q.o)
            .collect()
    }

    fn object(&self, s: TermId, p: &str) -> Option<TermId> {
        self.objects(s, p).into_iter().next()
    }

    fn iri(&self, id: TermId) -> Option<String> {
        match self.ds.term_value(id).unwrap() {
            TermValue::Iri(iri) => Some(iri),
            _ => None,
        }
    }

    fn lexical(&self, id: TermId) -> Option<String> {
        match self.ds.term_value(id).unwrap() {
            TermValue::Literal { lexical_form, .. } => Some(lexical_form),
            _ => None,
        }
    }

    /// Walk the `mf:entries` rdf:List.
    fn entries(&self) -> Vec<TermId> {
        let entries_pred = self
            .named(&format!("{MF}entries"))
            .expect("mf:entries predicate");
        let mut head = self
            .ds
            .quads_for_pattern(None, Some(entries_pred), None, GraphMatch::Any)
            .map(|q| q.o)
            .next()
            .expect("manifest entry list");
        let nil = self.named(&format!("{RDF}nil"));
        let mut out = Vec::new();
        loop {
            if Some(head) == nil {
                break;
            }
            let Some(first) = self.object(head, &format!("{RDF}first")) else {
                break;
            };
            out.push(first);
            let Some(rest) = self.object(head, &format!("{RDF}rest")) else {
                break;
            };
            head = rest;
        }
        out
    }
}

// ── entry model ─────────────────────────────────────────────────────────────

struct Entry {
    name: String,
    /// `true` for `sht:ValidationTest`, `false` for `sht:ValidationFailure`.
    expect_conformant: bool,
    /// Trait local names (`Import`, `Stem`, …).
    traits: Vec<String>,
    schema_url: String,
    data_url: String,
    /// `None` = the schema's START shape.
    shape: Option<String>,
    focus: Option<TermValue>,
    map_url: Option<String>,
    result_url: Option<String>,
    /// `sht:semActs` — query-level semantic actions supplied out-of-band.
    sem_acts_url: Option<String>,
    /// `sht:shapeExterns` — a schema resolving this entry's `EXTERNAL` shapes.
    shape_externs_url: Option<String>,
}

fn read_entry(m: &Manifest, id: TermId) -> Entry {
    let name = m
        .object(id, &format!("{MF}name"))
        .and_then(|o| m.lexical(o))
        .expect("mf:name");
    let types: Vec<String> = m
        .objects(id, &format!("{RDF}type"))
        .into_iter()
        .filter_map(|t| m.iri(t))
        .collect();
    let expect_conformant = if types.iter().any(|t| t == &format!("{SHT}ValidationTest")) {
        true
    } else {
        assert!(
            types
                .iter()
                .any(|t| t == &format!("{SHT}ValidationFailure")),
            "{name}: unexpected entry type {types:?}"
        );
        false
    };
    let traits: Vec<String> = m
        .objects(id, &format!("{SHT}trait"))
        .into_iter()
        .filter_map(|t| m.iri(t))
        .filter_map(|iri| iri.strip_prefix(SHT).map(str::to_owned))
        .collect();
    let action = m.object(id, &format!("{MF}action")).expect("mf:action");
    let schema_url = m
        .object(action, &format!("{SHT}schema"))
        .and_then(|o| m.iri(o))
        .expect("sht:schema");
    let data_url = m
        .object(action, &format!("{SHT}data"))
        .and_then(|o| m.iri(o))
        .expect("sht:data");
    let shape =
        m.object(action, &format!("{SHT}shape"))
            .map(|o| match m.ds.term_value(o).unwrap() {
                TermValue::Iri(iri) => iri,
                TermValue::Blank { label, .. } => format!("_:{label}"),
                other => panic!("{name}: unsupported sht:shape term {other:?}"),
            });
    let focus = m
        .object(action, &format!("{SHT}focus"))
        .map(|o| m.ds.term_value(o).unwrap());
    let map_url = m
        .object(action, &format!("{SHT}map"))
        .and_then(|o| m.iri(o));
    let result_url = m.object(id, &format!("{MF}result")).and_then(|o| m.iri(o));
    let sem_acts_url = m
        .object(action, &format!("{SHT}semActs"))
        .and_then(|o| m.iri(o));
    let shape_externs_url = m
        .object(action, &format!("{SHT}shapeExterns"))
        .and_then(|o| m.iri(o));
    Entry {
        name,
        expect_conformant,
        traits,
        schema_url,
        data_url,
        shape,
        focus,
        map_url,
        result_url,
        sem_acts_url,
        shape_externs_url,
    }
}

// ── caches ──────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Caches {
    schemas: FastMap<String, Result<Arc<ExactSchema>, String>>,
    data: FastMap<String, Result<Arc<RdfDataset>, String>>,
}

/// Read one schema document, choosing ShExC/ShExJ by the on-disk extension
/// and parsing with `url` as base — both syntaxes, because ShExJ is a JSON-LD
/// dialect whose IRI-valued members are document-relative exactly as ShExC's
/// IRIREFs are. An import IRI carries no extension, so `.shex` then `.json` are
/// tried; a schema URL names the file directly.
fn read_schema(url: &str) -> Result<ExactSchema, ShexError> {
    let base = url_to_path(url);
    let candidates: Vec<PathBuf> = if base.extension().is_some() {
        vec![base]
    } else {
        vec![base.with_extension("shex"), base.with_extension("json")]
    };
    for path in candidates {
        let Ok(source) = fs::read_to_string(&path) else {
            continue;
        };
        return if path.extension().is_some_and(|x| x == "json") {
            ExactSchema::parse_shexj(&source, Some(url))
        } else {
            ExactSchema::parse_shexc(&source, Some(url))
        };
    }
    Err(ShexError::shexj(format!("no schema document for {url}")))
}

/// Load a schema and fold in its transitive imports. The import resolver reads
/// each imported IRI from the vendored corpus, parsing it with its own IRI as
/// base (per-document base resolution).
///
/// The resolver returns the concrete `ShexError` for a failed import read or
/// parse; `resolve_imports` wraps it into `ShexError::Import` alongside the IRI,
/// so an import parse regression surfaces its real cause rather than a vague
/// unresolved-import message.
fn load_schema(url: &str) -> Result<ExactSchema, String> {
    let root = read_schema(url).map_err(|e| e.to_string())?;
    root.resolve_imports(&|iri| read_schema(iri))
        .map_err(|e| e.to_string())
}

/// Read a `sht:semActs` document (a bare sequence of semantic actions) as a
/// start-actions-only schema and return those actions.
fn read_sem_acts(url: &str) -> Result<Vec<SemAct>, String> {
    let source =
        fs::read_to_string(url_to_path(url)).map_err(|e| format!("read semActs {url}: {e}"))?;
    Ok(parse_shexc(&source, Some(url))
        .map_err(|e| e.to_string())?
        .start_acts)
}

/// Validate one entry with the shexTest-shaped options: the Test extension is
/// registered, any `sht:semActs` fire as start actions, and any
/// `sht:shapeExterns` schema resolves the entry's `EXTERNAL` shapes.
///
/// When the exact and the plain AST paths return different verdicts the entry
/// was loaded and validated, so `observed` records the disagreement rather
/// than a load refusal.
fn validate_entry(
    entry: &Entry,
    schema: &ExactSchema,
    data: &RdfDataset,
    associations: &[(TermValue, ShapeSelector)],
    observed: &mut Observed,
) -> Result<ResultShapeMap, String> {
    let extern_acts = match &entry.sem_acts_url {
        Some(url) => read_sem_acts(url)?,
        None => Vec::new(),
    };
    let externs = match &entry.shape_externs_url {
        Some(url) => Some(read_schema(url).map_err(|e| e.to_string())?),
        None => None,
    };
    let resolver = |label: &str| -> Option<ShapeExpr> {
        externs.as_ref().and_then(|s| {
            s.schema()
                .shapes
                .iter()
                .find(|decl| decl.id.as_str() == label)
                .map(|decl| decl.expr.clone())
        })
    };
    let options = ValidationOptions::default()
        .with_external_resolver(&resolver)
        .with_sem_acts(SemActRegistry::with_test())
        .with_extern_start_acts(&extern_acts);
    let exact = validate_exact(schema, data, associations, &options).expect("validation finishes");
    let plain =
        validate_with(schema.schema(), data, associations, &options).expect("validation finishes");
    if exact != plain {
        *observed = Observed::PathsDisagree;
        return Err(format!(
            "the exact and the plain AST paths disagree: {exact:?} vs {plain:?}"
        ));
    }
    Ok(exact)
}

impl Caches {
    fn schema(&mut self, url: &str) -> Result<Arc<ExactSchema>, String> {
        self.schemas
            .entry(url.to_owned())
            .or_insert_with(|| load_schema(url).map(Arc::new))
            .clone()
    }

    fn dataset(&mut self, url: &str) -> Result<Arc<RdfDataset>, String> {
        self.data
            .entry(url.to_owned())
            .or_insert_with(|| {
                let path = url_to_path(url);
                let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
                parse_dataset(&bytes, "text/turtle", Some(url)).map_err(|e| e.to_string())
            })
            .clone()
    }
}

// ── shape-map JSON entries ──────────────────────────────────────────────────

fn json_node_to_value(node: &str) -> TermValue {
    if let Some(label) = node.strip_prefix("_:") {
        TermValue::blank(label)
    } else {
        TermValue::iri(node)
    }
}

/// Run a `sht:map`-driven entry: validate every association in the map JSON
/// and compare each verdict to the results JSON.
fn run_shape_map_entry(
    entry: &Entry,
    caches: &mut Caches,
    observed: &mut Observed,
) -> Result<(), String> {
    let schema = caches.schema(&entry.schema_url)?;
    let data = caches.dataset(&entry.data_url)?;
    let map_url = entry.map_url.as_deref().expect("map url");
    let map_text =
        fs::read_to_string(url_to_path(map_url)).map_err(|e| format!("read map: {e}"))?;
    let map_json = purrdf_lex::json::read(&map_text).map_err(|e| format!("map JSON: {e}"))?;
    let mut associations = Vec::new();
    for pair in map_json.as_array().ok_or("map JSON is not an array")? {
        let node = pair["node"].as_str().ok_or("map node")?;
        let shape = pair["shape"].as_str().ok_or("map shape")?;
        associations.push((
            json_node_to_value(node),
            ShapeSelector::Label(shape.to_owned()),
        ));
    }
    let outcome = validate_entry(entry, &schema, &data, &associations, observed)?;
    *observed = verdict_of(
        outcome
            .entries
            .iter()
            .map(|entry| entry.status == ConformanceStatus::Conformant),
    );

    let result_url = entry
        .result_url
        .as_deref()
        .ok_or("shape-map entry without mf:result")?;
    let result_text =
        fs::read_to_string(url_to_path(result_url)).map_err(|e| format!("read result: {e}"))?;
    let result_json =
        purrdf_lex::json::read(&result_text).map_err(|e| format!("result JSON: {e}"))?;
    for (index, (node, selector)) in associations.iter().enumerate() {
        let node_key = match node {
            TermValue::Iri(iri) => iri.clone(),
            TermValue::Blank { label, .. } => format!("_:{label}"),
            other => return Err(format!("unsupported map node {other:?}")),
        };
        let ShapeSelector::Label(shape_key) = selector else {
            return Err("START in a map entry".to_owned());
        };
        let expected = result_json[node_key.as_str()]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["shape"].as_str() == Some(shape_key))
            })
            .and_then(|row| row["result"].as_bool())
            .ok_or_else(|| format!("no expected result for {node_key} / {shape_key}"))?;
        let got = outcome.entries[index].status == ConformanceStatus::Conformant;
        if got != expected {
            return Err(format!(
                "{node_key} @ {shape_key}: expected {expected}, got {got} ({})",
                outcome.entries[index]
                    .reason
                    .as_deref()
                    .unwrap_or("conformant")
            ));
        }
    }
    Ok(())
}

/// What the engine did with one manifest entry, independent of its grade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Observed {
    /// The entry carries a trait the engine does not implement and was not run.
    Skipped,
    /// The schema, data or map could not be loaded, so no verdict exists.
    RefusedLoad,
    /// Every association conformed.
    Conformant,
    /// Every association failed to conform.
    Nonconformant,
    /// Some associations conformed and some did not.
    Mixed,
    /// The entry validated no association.
    Empty,
    /// The exact and the plain AST validation paths returned different
    /// verdicts, so the entry has no single verdict.
    PathsDisagree,
}

impl Observed {
    /// The observed-outcome token of the case record.
    const fn token(self) -> &'static str {
        match self {
            Self::Skipped => "skipped",
            Self::RefusedLoad => "refused:load",
            Self::Conformant => "conformant",
            Self::Nonconformant => "nonconformant",
            Self::Mixed => "mixed",
            Self::Empty => "empty",
            Self::PathsDisagree => "paths-disagree",
        }
    }
}

/// The observed outcome of a set of association verdicts.
fn verdict_of(verdicts: impl Iterator<Item = bool>) -> Observed {
    let (mut conformant, mut nonconformant) = (false, false);
    for verdict in verdicts {
        if verdict {
            conformant = true;
        } else {
            nonconformant = true;
        }
    }
    match (conformant, nonconformant) {
        (true, false) => Observed::Conformant,
        (false, true) => Observed::Nonconformant,
        (true, true) => Observed::Mixed,
        (false, false) => Observed::Empty,
    }
}

/// Run a focus/shape entry; `Ok(())` when the verdict matches expectation.
fn run_focus_entry(
    entry: &Entry,
    caches: &mut Caches,
    observed: &mut Observed,
) -> Result<(), String> {
    let schema = caches.schema(&entry.schema_url)?;
    let data = caches.dataset(&entry.data_url)?;
    let focus = entry.focus.clone().ok_or("entry without sht:focus")?;
    let selector = entry
        .shape
        .clone()
        .map_or(ShapeSelector::Start, ShapeSelector::Label);
    let outcome = validate_entry(entry, &schema, &data, &[(focus, selector)], observed)?;
    let conformant = outcome.all_conformant();
    *observed = if conformant {
        Observed::Conformant
    } else {
        Observed::Nonconformant
    };
    if conformant == entry.expect_conformant {
        Ok(())
    } else if entry.expect_conformant {
        Err(format!(
            "expected conformant, got: {}",
            outcome.entries[0].reason.as_deref().unwrap_or("?")
        ))
    } else {
        Err("expected nonconformant, but the node conformed".to_owned())
    }
}

// ── the harness ─────────────────────────────────────────────────────────────

#[test]
fn validation_conformance() {
    let manifest = Manifest::load();
    let ids = manifest.entries();
    assert_eq!(ids.len(), ENTRY_COUNT, "corpus drift in the manifest");

    let xfail: BTreeMap<&str, &str> = XFAIL.iter().copied().collect();
    let mut caches = Caches::default();

    let mut passed = 0usize;
    let mut xfailed: Vec<&str> = Vec::new();
    let mut stale_xfails: Vec<String> = Vec::new();
    let mut unexpected: Vec<String> = Vec::new();
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut trait_totals: BTreeMap<String, (usize, usize)> = BTreeMap::new();

    SliceRecord::rust(
        SLICE,
        "ShEx 2.1 validation",
        "manifest entry",
        "manifest",
        RowUnit::Case,
        env!("CARGO_PKG_VERSION"),
    )
    .emit();
    let manifest_pin =
        purrdf_testkit::cases::pin(&corpus::shex_test().join("validation/manifest.ttl"));
    let source = Source {
        origin: "shexTest",
        root: "vectors/shexTest",
        revision: "v2.1.0",
        profile: "shex-2.1",
    };
    for id in ids {
        let entry = read_entry(&manifest, id);
        let record = CaseRecord::new(SLICE, &source, &manifest_pin, entry.name.clone())
            .kind(if entry.expect_conformant {
                "sht:ValidationTest"
            } else {
                "sht:ValidationFailure"
            })
            .group("validation");
        if let Some(skip) = entry
            .traits
            .iter()
            .find(|t| SKIP_TRAITS.contains(&t.as_str()))
        {
            record
                .observed(Observed::Skipped.token())
                .graded(Grade::Skipped, format!("trait {skip} is not implemented"))
                .emit();
            *skipped.entry(skip.clone()).or_default() += 1;
            continue;
        }
        // What the engine did: a refusal until a verdict exists.
        let mut engine_verdict = Observed::RefusedLoad;
        let outcome = if entry.map_url.is_some() {
            run_shape_map_entry(&entry, &mut caches, &mut engine_verdict)
        } else {
            run_focus_entry(&entry, &mut caches, &mut engine_verdict)
        };
        let ok = outcome.is_ok();
        let ledgered = xfail.get(entry.name.as_str()).copied();
        let observed = engine_verdict.token();
        match (ok, ledgered) {
            (true, None) => record.observed(observed).emit(),
            (false, Some(why)) => record.observed(observed).graded(Grade::Xfail, why).emit(),
            (true, Some(_)) => record.observed(observed).graded(Grade::Xpass, "").emit(),
            (false, None) => record
                .observed(observed)
                .graded(
                    Grade::Fail,
                    outcome
                        .as_ref()
                        .err()
                        .map_or("", |e| e.lines().next().unwrap_or_default()),
                )
                .emit(),
        }
        for t in &entry.traits {
            let slot = trait_totals.entry(t.clone()).or_default();
            slot.0 += 1;
            if ok {
                slot.1 += 1;
            }
        }
        match (ok, xfail.contains_key(entry.name.as_str())) {
            (true, false) => passed += 1,
            (false, true) => {
                xfailed.push(xfail.get_key_value(entry.name.as_str()).expect("xfail").0);
            }
            (true, true) => stale_xfails.push(entry.name.clone()),
            (false, false) => unexpected.push(format!(
                "{}: {}",
                entry.name,
                outcome.expect_err("failed outcome")
            )),
        }
    }

    // Scoreboard.
    let attempted = passed + xfailed.len() + stale_xfails.len() + unexpected.len();
    let skipped_total: usize = skipped.values().sum();
    let mut board = String::new();
    let _ = writeln!(board, "shexTest validation scoreboard:");
    let _ = writeln!(
        board,
        "  entries {ENTRY_COUNT} | attempted {attempted} | pass {passed} | xfail {} | fail {} | skipped {skipped_total}",
        xfailed.len(),
        // A stale XFAIL entry (one that now passes) is graded XPASS, which
        // the inventory reconciles as a failure; the printed count agrees.
        unexpected.len() + stale_xfails.len(),
    );
    for (trait_name, count) in &skipped {
        let _ = writeln!(board, "  skip[{trait_name}] = {count}");
    }
    for (trait_name, (total, ok)) in &trait_totals {
        let _ = writeln!(board, "  trait[{trait_name}] = {ok}/{total}");
    }
    println!("{board}");

    assert!(
        skipped.is_empty(),
        "the trait-skip list is empty, so no entry may be skipped: {skipped:?}\n{board}"
    );
    // Exact-count locks on the two trait categories this harness closed:
    // `Import` (imports are now resolved) and `SemanticAction` (semantic
    // actions now dispatch via the Test extension). A regression that stops
    // classifying or attempting entries under these traits — without
    // tripping the generic pass/fail gates below — must still fail here.
    assert_eq!(
        trait_totals.get("Import").copied(),
        Some((32, 32)),
        "Import trait coverage regressed\n{board}"
    );
    assert_eq!(
        trait_totals.get("SemanticAction").copied(),
        Some((22, 22)),
        "SemanticAction trait coverage regressed\n{board}"
    );
    assert!(
        stale_xfails.is_empty(),
        "XFAIL entries now pass (remove them from the ledger): {stale_xfails:?}\n{board}"
    );
    assert!(
        unexpected.is_empty(),
        "{} entries produced the wrong verdict and are not in the XFAIL ledger:\n{}\n{board}",
        unexpected.len(),
        unexpected.join("\n"),
    );
    assert_eq!(
        xfailed.len(),
        XFAIL.len(),
        "some XFAIL ledger entries were skipped instead of failing\n{board}"
    );
}
