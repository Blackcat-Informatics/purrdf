// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `helper-census` — the structural census of the workspace's Rust: shipping
//! code, and the test, bench and example targets whose support code is copied as
//! readily.
//!
//! It finds functionality written more than once: function bodies that are the
//! same algorithm under different names, constants and borrow spellings (clone
//! types 1 and 2, and the value-form near misses of type 3), thin
//! forwarders that forward to the same place, integer constants compared by value
//! whatever their spelling, and hex-digit tables. It reads `helpers-ledger.toml`,
//! which names the one home of each job and the sanctioned variants, and reports
//! against it. The shared helper source policy verifies that ledger. See
//! [`USAGE`] for the modes.
//!
//! It hosts the Cargo graph, manifest and build-policy checks
//! (`--cargo-policy`, [`cargo_policy`]).
//!
//! It also hosts the non-Rust ratchet (`--non-rust-ratchet`, [`non_rust`]): the
//! repository-hygiene check that keeps tooling and tests in Rust, run by the
//! pre-commit hook, `make check` and CI.

mod asm_reports;
mod book_guides;
mod build_dir_sizes;
mod capacity;
mod cargo_fuzz_policy;
mod cargo_policy;
mod cargo_source_policy;
mod census;
mod conformance_cases;
mod crate_docs;
mod error_inspection;
mod glossary;
mod job_homes;
mod layout;
mod ledger;
mod non_rust;
mod normalize;
mod policy;
mod rules;
mod source;
mod source_policy;
mod structure;
mod toml;
mod wasm_bindgen_release;
mod wasm_imports;
mod wasm_package;
mod workflow_security;

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::normalize::MIN_TOKENS;
use crate::source::{Disk, Memory, Tree, Workspace};

/// The CLI contract, printed by `--help` and beside every argument error.
const USAGE: &str = "\
Usage: helper-census [--root DIR] [--ledger FILE] <mode>
       helper-census --glossary-gate [--root DIR] [--po FILE]
                     [--glossary FILE] [--self-test] [--inventory FILE]
       helper-census --wasm-package-hosts
       helper-census [--root DIR] --wasm-bindgen-release [--check VERSION_OUTPUT]
       helper-census --cargo-source-policy ROOT CONSUMER [CARGO_HOME ROOT_JSON CONSUMER_JSON]
       helper-census [--root DIR] --cargo-policy [CHECK ... | update-metrics | report
                     | home-for CRATE ... | integration-order CRATE ... | shared-helper-evidence]
       helper-census --wasm-imports FILE
       helper-census --build-dir-sizes DIR
       helper-census [--root DIR] --conformance-sources
       helper-census [--root DIR] --conformance-cases RESULTS_DIR
                     [--write | --export SLICE]
       helper-census [--root DIR] --error-inspection
       helper-census [--root DIR] --non-rust-ratchet
                     (--base REV | --merge-base-with REF)
                     --target (index | worktree | rev:REV)

Modes:
  --baseline [PATH]  write every isomorphic group, shim group, hex table and
                     cross-package constant as JSON (default PATH:
                     target/helper-census/clone-baseline.json under the root)
  --census JOB       list the units matching JOB's forbidden set
  --count JOB        print copies=<n>: matches outside JOB's home that are not
                     ledger variants
  --check            fail on any unsanctioned isomorphic group and on any
                     forbidden match outside its home
  --index            print the JSON index of resolved symbols and matches
  --merge-asm-reports validate reports against source/manifest/producer receipts
                     using a JSON request read from stdin
  --dump-ledger      print the parsed ledger as JSON
  --job-homes        print the shared-job reference as Markdown
  --write-job-homes FILE
                     regenerate the shared-job reference
  --check-job-homes FILE
                     refuse an out-of-date shared-job reference
  --self-test        run the seeded fixtures and exit
  --no-features      refuse any Cargo feature declaration and feature
                     predicates in Rust cfg invocations
  --python-binding-tests
                     refuse Rust tests that the PyO3 extension never runs
  --workflow-security refuse mutable third-party actions and package selectors
                     in privileged jobs; verify the release-download inventory
  --crate-docs       fail when a package under crates/ or bindings/ lacks an
                     OPTIMIZATIONS.md, a docs/HOW_TO_OPTIMIZE.md table row
                     links a missing file, the book's SUMMARY.md does not list
                     exactly the guide pages, or a crate root does not link
                     its book page
  --error-inspection fail when a shipping type implements Error without
                     StructuredError and is not in error-inspection-exempt.txt
  --write-book-guides
                     generate the guide pages of the book under
                     docs/book/src/guides/ from the usage guide, the
                     optimization guide and every package's OPTIMIZATIONS.md,
                     failing on a link that cannot be rewritten
  --wasm-bindgen-release
                     print the wasm-bindgen release Cargo.lock holds; with
                     --check, fail unless the given `wasm-bindgen --version`
                     output names that release
  --wasm-imports FILE
                     fail when the WebAssembly module FILE imports anything,
                     naming each import
  --build-dir-sizes DIR
                     report, per package under DIR/debug/build, the unit
                     directories, their bytes and the largest unit; report
                     only, failing when DIR holds no debug/build tree
  --non-rust-ratchet fail when TARGET adds a non-Rust file without a
                     `Why not Rust:` explanation, or grows a legacy one under
                     a ratcheted root, compared with BASE (see AGENTS.md)
  --conformance-sources
                    verify the source digests in docs/conformance-cases.tsv
  --conformance-cases RESULTS_DIR
                     read the conformance matrix shard results in RESULTS_DIR,
                     reconcile every row's counts with the unique case
                     identifiers of its slices, and fail on drift from
                     docs/conformance-cases.tsv or from the release table in
                     docs/CONFORMANCE.md; --write regenerates both, --export
                     prints one slice as the pinned replay export
  --source-policy    check all or selected source policies: shared-helpers,
                     hash-domains, iri-resolver-singleton, terminal-predicates,
                     serializer-rewinds, thread-locals. For hash-domains alone
                     use --list or --write-readme. For terminal-predicates
                     alone use --census or --census-refusals.
  --cargo-policy     run the Cargo graph, manifest and build-policy checks
                     named after it (toolchain, build-profiles, banned-deps,
                     ledger-complete, layers, ring-fence, test-shards), every
                     check but ledger-complete when none is named, acquiring
                     each Cargo and manifest input once; or one command:
                     update-metrics, report, home-for CRATE ..., integration-order CRATE ...,
                     shared-helper-evidence
  --help, -h         print this text

Non-Rust ratchet options:
  --base REV            BASE is this commit
  --merge-base-with REF BASE is the merge-base of REF with the target (with
                        HEAD and any MERGE_HEAD for index and worktree)
  --target index        TARGET is the staged index (GIT_INDEX_FILE honoured)
  --target worktree     TARGET is the working tree: tracked and untracked,
                        unignored files
  --target rev:REV      TARGET is this commit

--root defaults to the workspace this binary was built from (for the ratchet,
the git work tree to read); --ledger defaults to helpers-ledger.toml under the
root.
";

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Baseline(Option<PathBuf>),
    Census(String),
    Count(String),
    Check,
    SourcePolicy(Vec<String>),
    Index,
    AsmReports,
    DumpLedger,
    JobHomes(job_homes::Output),
    SelfTest,
    NoFeatures,
    PythonBindingTests,
    WorkflowSecurity,
    CrateDocs,
    ErrorInspection,
    BookGuides,
    NonRustRatchet,
    ConformanceSources,
    ConformanceCases(PathBuf),
    Help,
}

/// Parsed arguments.
#[derive(Debug)]
struct Arguments {
    root: Option<PathBuf>,
    ledger: Option<PathBuf>,
    mode: Mode,
    base: Option<non_rust::Base>,
    target: Option<non_rust::Target>,
    cases: conformance_cases::Action,
}

impl Arguments {
    /// Resolve the compiled checkout only for commands that read it.
    fn workspace_root(&self) -> Cow<'_, Path> {
        self.root.as_deref().map_or_else(
            || Cow::Owned(purrdf_testkit::paths::workspace_root!()),
            Cow::Borrowed,
        )
    }
}

fn parse_arguments(mut args: impl Iterator<Item = String>) -> Result<Arguments, String> {
    let mut root = None;
    let mut ledger = None;
    let mut mode = None;
    let mut base = None;
    let mut target = None;
    let mut cases = None;
    let set = |next: Mode, mode: &mut Option<Mode>| {
        if mode.replace(next).is_some() {
            Err("give exactly one mode".to_owned())
        } else {
            Ok(())
        }
    };
    let mut pending: Vec<String> = Vec::new();
    while let Some(arg) = pending.pop().or_else(|| args.next()) {
        match arg.as_str() {
            "--root" => root = Some(args.next().ok_or("--root needs a directory")?.into()),
            "--ledger" => ledger = Some(args.next().ok_or("--ledger needs a file")?.into()),
            "--baseline" => {
                let path = match args.next() {
                    Some(next) if next.starts_with("--") => {
                        pending.push(next);
                        None
                    }
                    other => other.map(PathBuf::from),
                };
                set(Mode::Baseline(path), &mut mode)?;
            }
            "--census" => set(
                Mode::Census(args.next().ok_or("--census needs a job id")?),
                &mut mode,
            )?,
            "--count" => set(
                Mode::Count(args.next().ok_or("--count needs a job id")?),
                &mut mode,
            )?,
            "--check" => set(Mode::Check, &mut mode)?,
            "--source-policy" => set(Mode::SourcePolicy(args.by_ref().collect()), &mut mode)?,
            "--index" => set(Mode::Index, &mut mode)?,
            "--merge-asm-reports" => set(Mode::AsmReports, &mut mode)?,
            "--dump-ledger" => set(Mode::DumpLedger, &mut mode)?,
            "--job-homes" => set(Mode::JobHomes(job_homes::Output::Stdout), &mut mode)?,
            "--write-job-homes" | "--check-job-homes" => {
                let path = args
                    .next()
                    .filter(|path| !path.starts_with("--"))
                    .ok_or_else(|| format!("{arg} needs a file"))?
                    .into();
                let output = if arg == "--write-job-homes" {
                    job_homes::Output::Write(path)
                } else {
                    job_homes::Output::Check(path)
                };
                set(Mode::JobHomes(output), &mut mode)?;
            }
            "--self-test" => set(Mode::SelfTest, &mut mode)?,
            "--no-features" => set(Mode::NoFeatures, &mut mode)?,
            "--python-binding-tests" => set(Mode::PythonBindingTests, &mut mode)?,
            "--workflow-security" => set(Mode::WorkflowSecurity, &mut mode)?,
            "--crate-docs" => set(Mode::CrateDocs, &mut mode)?,
            "--error-inspection" => set(Mode::ErrorInspection, &mut mode)?,
            "--write-book-guides" => set(Mode::BookGuides, &mut mode)?,
            "--non-rust-ratchet" => set(Mode::NonRustRatchet, &mut mode)?,
            "--conformance-sources" => set(Mode::ConformanceSources, &mut mode)?,
            "--conformance-cases" => set(
                Mode::ConformanceCases(
                    args.next()
                        .filter(|path| !path.starts_with("--"))
                        .ok_or("--conformance-cases needs a results directory")?
                        .into(),
                ),
                &mut mode,
            )?,
            "--write" | "--export" => {
                let next = if arg == "--write" {
                    conformance_cases::Action::Write
                } else {
                    conformance_cases::Action::Export(
                        args.next()
                            .filter(|slice| !slice.starts_with("--"))
                            .ok_or("--export needs a slice identifier")?,
                    )
                };
                if cases.replace(next).is_some() {
                    return Err("give one of --write and --export".to_owned());
                }
            }
            "--base" | "--merge-base-with" => {
                let rev = args
                    .next()
                    .ok_or_else(|| format!("{arg} needs a revision"))?;
                let next = if arg == "--base" {
                    non_rust::Base::Rev(rev)
                } else {
                    non_rust::Base::MergeBaseWith(rev)
                };
                if base.replace(next).is_some() {
                    return Err("give exactly one of --base and --merge-base-with".to_owned());
                }
            }
            "--target" => {
                let spec = args.next().ok_or("--target needs a value")?;
                if target.replace(non_rust::Target::parse(&spec)?).is_some() {
                    return Err("give --target once".to_owned());
                }
            }
            "--help" | "-h" => set(Mode::Help, &mut mode)?,
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    let mode = mode.ok_or("give a mode")?;
    if mode == Mode::NonRustRatchet {
        if base.is_none() {
            return Err("--non-rust-ratchet needs --base or --merge-base-with".to_owned());
        }
        if target.is_none() {
            return Err("--non-rust-ratchet needs --target".to_owned());
        }
    } else if base.is_some() || target.is_some() {
        return Err(
            "--base, --merge-base-with and --target belong to --non-rust-ratchet".to_owned(),
        );
    }
    if cases.is_some() && !matches!(mode, Mode::ConformanceCases(_)) {
        return Err("--write and --export belong to --conformance-cases".to_owned());
    }
    Ok(Arguments {
        root,
        ledger,
        mode,
        base,
        target,
        cases: cases.unwrap_or(conformance_cases::Action::Check),
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let specialized = if args
        .first()
        .is_some_and(|arg| arg == "--cargo-source-policy")
    {
        Some((
            "cargo-source-policy",
            cargo_source_policy::run(&args).map_err(|error| error.to_string()),
        ))
    } else if args.iter().any(|arg| arg == "--cargo-policy") {
        return cargo_policy::run(&args);
    } else if args.iter().any(|arg| arg == "--wasm-bindgen-release") {
        Some(("wasm-bindgen-release", wasm_bindgen_release::run(&args)))
    } else if args.iter().any(|arg| arg == "--wasm-package-hosts") {
        Some(("wasm-package", wasm_package::run(&args)))
    } else if args.iter().any(|arg| arg == "--build-dir-sizes") {
        Some(("build-dir-sizes", build_dir_sizes::run(&args)))
    } else if args.iter().any(|arg| arg == "--wasm-imports") {
        Some(("wasm-imports", wasm_imports::run(&args)))
    } else if args.iter().any(|arg| arg == "--glossary-gate") {
        Some(("glossary", glossary::run(args)))
    } else {
        None
    };
    if let Some((mode, result)) = specialized {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("helper-census {mode}: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let arguments = match parse_arguments(std::env::args().skip(1)) {
        Ok(arguments) => arguments,
        Err(error) => {
            eprintln!("helper-census: {error}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&arguments) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("helper-census: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(arguments: &Arguments) -> Result<ExitCode, String> {
    match &arguments.mode {
        Mode::Help => {
            print!("{USAGE}");
            return Ok(ExitCode::SUCCESS);
        }
        Mode::SelfTest => return Ok(self_test()),
        Mode::AsmReports => return asm_reports::run(),
        Mode::NoFeatures => return policy::no_features(&arguments.workspace_root()),
        Mode::PythonBindingTests => {
            return policy::python_binding_tests(&arguments.workspace_root());
        }
        Mode::WorkflowSecurity => {
            return workflow_security::run(&arguments.workspace_root())
                .map_err(|error| error.to_string());
        }
        Mode::CrateDocs => {
            return crate_docs::run(&arguments.workspace_root());
        }
        Mode::ErrorInspection => {
            return error_inspection::run(&arguments.workspace_root());
        }
        Mode::BookGuides => {
            return book_guides::run(&arguments.workspace_root());
        }
        Mode::NonRustRatchet => {
            let (Some(base), Some(target)) = (&arguments.base, &arguments.target) else {
                unreachable!("parse_arguments requires both");
            };
            return non_rust::run(&arguments.workspace_root(), base, target);
        }
        Mode::ConformanceSources => {
            return conformance_cases::check_sources(&arguments.workspace_root());
        }
        Mode::ConformanceCases(results) => {
            return conformance_cases::run(&arguments.workspace_root(), results, &arguments.cases);
        }
        _ => {}
    }
    let requested_root = arguments.workspace_root();
    let root = requested_root
        .canonicalize()
        .map_err(|error| format!("{}: {error}", requested_root.display()))?;
    let ledger_path = arguments
        .ledger
        .clone()
        .unwrap_or_else(|| root.join("helpers-ledger.toml"));
    let ledger_text = std::fs::read_to_string(&ledger_path)
        .map_err(|error| format!("{}: {error}", ledger_path.display()))?;
    let ledger = ledger::parse(&ledger_text)?;
    if let Mode::SourcePolicy(selected) = &arguments.mode {
        return source_policy::run(&Disk { root }, &ledger, selected)
            .map_err(|error| error.to_string());
    }
    if arguments.mode == Mode::DumpLedger {
        println!("{}", toml::Value::Table(ledger.document).to_json());
        return Ok(ExitCode::SUCCESS);
    }
    if let Mode::JobHomes(output) = &arguments.mode {
        job_homes::run(&root, &ledger.jobs, output)?;
        return Ok(ExitCode::SUCCESS);
    }
    let workspace =
        Workspace::walk(&Disk { root: root.clone() }).map_err(|error| error.to_string())?;
    if !workspace.errors.is_empty() {
        return Err(format!(
            "the walk failed:\n  {}",
            workspace.errors.join("\n  ")
        ));
    }
    let job = |id: &str| {
        ledger
            .job(id)
            .ok_or_else(|| format!("no job `{id}` in the ledger"))
    };
    match &arguments.mode {
        Mode::Baseline(path) => {
            let path = path
                .clone()
                .unwrap_or_else(|| root.join("target/helper-census/clone-baseline.json"));
            let document = census::baseline(&workspace, &ledger);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("{}: {error}", parent.display()))?;
            }
            let text = purrdf_lex::json::write_pretty(&document);
            std::fs::write(&path, text + "\n")
                .map_err(|error| format!("{}: {error}", path.display()))?;
            println!(
                "{} units; {} isomorphic groups, {} shim groups, {} hex tables, {} shared constants -> {}",
                workspace.units.len(),
                document["isomorphic_groups"].as_array().map_or(0, Vec::len),
                document["shim_groups"].as_array().map_or(0, Vec::len),
                document["hex_tables"].as_array().map_or(0, Vec::len),
                document["shared_constants"].as_array().map_or(0, Vec::len),
                path.display()
            );
        }
        Mode::Census(id) => {
            for line in census::census_lines(job(id)?, &workspace)? {
                println!("{line}");
            }
        }
        Mode::Count(id) => {
            let job = job(id)?;
            let home = census::home(job, &workspace)?;
            println!(
                "copies={}",
                census::copies(&census::matches(job, &workspace, &home.package))
            );
        }
        Mode::Check => {
            let findings = census::check_findings(&workspace, &ledger);
            if !findings.is_empty() {
                eprintln!("helper-census --check: {} finding(s)", findings.len());
                for finding in &findings {
                    eprintln!("  {finding}");
                }
                return Ok(ExitCode::FAILURE);
            }
            println!(
                "OK: no unsanctioned isomorphic group and no forbidden match outside its home"
            );
        }
        Mode::Index => println!("{}", census::index(&workspace, &ledger)),
        Mode::SourcePolicy(_) => unreachable!("handled during discovery"),
        Mode::DumpLedger
        | Mode::JobHomes(_)
        | Mode::AsmReports
        | Mode::SelfTest
        | Mode::NonRustRatchet
        | Mode::ConformanceSources
        | Mode::ConformanceCases(_)
        | Mode::Help
        | Mode::NoFeatures
        | Mode::PythonBindingTests
        | Mode::WorkflowSecurity
        | Mode::CrateDocs
        | Mode::ErrorInspection
        | Mode::BookGuides => {
            unreachable!("handled above")
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The seeded fixture workspace: a home package and a second package that
/// re-derives it, plus the near misses that must not be reported.
fn fixture_tree() -> Memory {
    let files = [
        (
            "crates/alpha/Cargo.toml",
            "[package]\nname = \"fixture-alpha\"\n",
        ),
        (
            "crates/alpha/src/lib.rs",
            "/// The one FNV-1a.\npub fn fnv1a(bytes: &[u8]) -> u64 {\n    let mut hash = 0xcbf2_9ce4_8422_2325_u64;\n    for byte in bytes {\n        hash ^= u64::from(*byte);\n        hash = hash.wrapping_mul(0x0100_0000_01b3);\n    }\n    hash\n}\n",
        ),
        (
            "crates/beta/Cargo.toml",
            "[package]\nname = \"fixture-beta\"\n",
        ),
        (
            "crates/beta/src/lib.rs",
            "mod digits;\n/// A retyped copy under other names.\npub fn fold(input: &[u8]) -> u64 {\n    let mut state = 14695981039346656037_u64;\n    for b in input {\n        state ^= u64::from(*b);\n        state = state.wrapping_mul(1099511628211);\n    }\n    state\n}\n/// The same length, a different algorithm.\npub fn count(input: &[u8]) -> u64 {\n    let mut state = 0_u64;\n    let mut index = 0;\n    while index < input.len() {\n        if input[index] == b'/' { state += 1; }\n        index += 1;\n    }\n    state\n}\n#[cfg(test)]\nmod tests {\n    fn fnv_again(bytes: &[u8]) -> u64 {\n        let mut hash = 0xcbf2_9ce4_8422_2325_u64;\n        for byte in bytes { hash ^= u64::from(*byte); hash = hash.wrapping_mul(0x0100_0000_01b3); }\n        hash\n    }\n}\n",
        ),
        (
            "crates/beta/src/digits.rs",
            // The two tables' digits are joined at run time below, so this
            // file spells no table of its own.
            "pub(crate) const DIGITS: &[u8; 16] = b\"01234567LOWER\";\npub(crate) const NOT_DIGITS: &[u8; 16] = b\"01234567NEAR\";\n",
        ),
        (
            "crates/beta/tests/copy.rs",
            "pub fn fnv1a(bytes: &[u8]) -> u64 { 0xcbf2_9ce4_8422_2325 }\n",
        ),
    ];
    Memory {
        files: files
            .into_iter()
            .map(|(path, text)| {
                let text = text
                    .replace("LOWER", "89abcdef")
                    .replace("NEAR", "89abcdeF");
                (path.to_owned(), text)
            })
            .collect(),
    }
}

const FIXTURE_JOB: &str = "[[job]]\nid = \"fnv\"\nsummary = \"FNV-1a\"\nhome = \"fixture_alpha::fnv1a\"\nentry_points = []\nspec = \"FNV-1a\"\nvectors = []\nbench = []\nsites = []\nreplaces_external = []\nenforced = true\n[job.forbidden]\nconstants = [\"0xcbf29ce484222325\"]\nfingerprints = [\"table:hex-lower\"]\nnames = []\n";

const FIXTURE_VARIANT: &str = "[[job.variant]]\nsymbol = \"fixture_beta::fold\"\nfile = \"crates/beta/src/lib.rs\"\ndetector = \"DETECTOR\"\ncriterion = \"a\"\nanchor = \"fixture_beta::fold\"\nreason = \"fixture\"\n";

const FIXTURE_DISTINCT: &str = "[[distinct]]\nmembers = [MEMBERS]\nkind = \"KIND\"\ncriterion = \"b\"\nanchor = \"ANCHOR\"\nreason = \"fixture\"\n";

/// The `--check` findings over `tree` under a ledger of one `[[distinct]]` row.
fn distinct_findings(tree: &dyn Tree, members: &str, kind: &str, anchor: &str) -> Vec<String> {
    let row = FIXTURE_DISTINCT
        .replace("MEMBERS", members)
        .replace("KIND", kind)
        .replace("ANCHOR", anchor);
    ledger::parse(&row).map_or_else(
        |error| vec![error],
        |ledger| {
            Workspace::walk(tree).map_or_else(
                |error| vec![error.to_string()],
                |workspace| census::check_findings(&workspace, &ledger),
            )
        },
    )
}

/// The `[[distinct]]` cases: the row sanctions its exact group and nothing
/// else, and a row that no longer matches, or whose anchor is undocumented, fails.
fn distinct_cases() -> Vec<(&'static str, bool)> {
    let tree = fixture_tree();
    let pair = "\"fixture_beta::fold\", \"fixture_alpha::fnv1a\"";
    let mut grown = fixture_tree();
    grown.files.insert(
        "crates/gamma/Cargo.toml".to_owned(),
        "[package]\nname = \"fixture-gamma\"\n".to_owned(),
    );
    grown.files.insert(
        "crates/gamma/src/lib.rs".to_owned(),
        "/// A third copy of the sanctioned shape.\npub fn mix(data: &[u8]) -> u64 {\n    let mut acc = 1_u64;\n    for d in data {\n        acc ^= u64::from(*d);\n        acc = acc.wrapping_mul(3);\n    }\n    acc\n}\n".to_owned(),
    );
    vec![
        (
            "a distinct row naming exactly its group's members sanctions it",
            distinct_findings(&tree, pair, "body", "fixture_alpha::fnv1a").is_empty(),
        ),
        (
            "a distinct row of the other kind does not sanction the group, and is STALE",
            distinct_findings(&tree, pair, "shim", "fixture_alpha::fnv1a").len() == 2,
        ),
        (
            "a group that gains a member its distinct row does not name fails, and the row is STALE",
            distinct_findings(&grown, pair, "body", "fixture_alpha::fnv1a")
                .iter()
                .filter(|finding| {
                    finding.contains("fixture_gamma::mix") || finding.contains("STALE")
                })
                .count()
                == 2,
        ),
        (
            "a distinct row whose members are no group is STALE, and the group still fails",
            {
                let findings = distinct_findings(
                    &tree,
                    "\"fixture_alpha::fnv1a\", \"fixture_beta::count\"",
                    "body",
                    "fixture_alpha::fnv1a",
                );
                findings.len() == 2
                    && findings
                        .iter()
                        .any(|finding| finding.starts_with("isomorphic bodies"))
                    && findings.iter().any(|finding| finding.contains("STALE"))
            },
        ),
        (
            "a distinct row naming a member that no longer exists is STALE",
            distinct_findings(
                &tree,
                "\"fixture_alpha::fnv1a\", \"fixture_beta::gone\"",
                "body",
                "fixture_alpha::fnv1a",
            )
            .iter()
            .any(|finding| finding.contains("STALE") && finding.contains("fixture_beta::gone")),
        ),
        (
            "a distinct row whose anchor carries no documentation fails",
            distinct_findings(&tree, pair, "body", "fixture_beta::digits::DIGITS")
                == [
                    "[[distinct]] body [fixture_alpha::fnv1a, fixture_beta::fold]: anchor `fixture_beta::digits::DIGITS` carries no documentation",
                ],
        ),
        (
            "a distinct row whose anchor does not resolve fails",
            distinct_findings(&tree, pair, "body", "fixture_alpha::missing")
                .iter()
                .any(|finding| finding.contains("does not resolve")),
        ),
    ]
}

/// The seeded near-miss workspace: copies that differ only in how they hold
/// their values, a test helper copied between two test files, and a copy below
/// the old thirty-token floor — each of which must be grouped — beside the
/// neighbours of each that must not be.
fn near_miss_tree() -> Memory {
    const RULE_PATH: &str = "use std::collections::{BTreeMap, BTreeSet, VecDeque};
/// The shortest rule path, over rule indices.
pub fn shortest_rule_path(depends: &BTreeMap<usize, BTreeSet<usize>>, from: usize, to: usize) -> Option<Vec<usize>> {
    let mut parent: BTreeMap<usize, usize> = BTreeMap::new();
    let mut queue: VecDeque<usize> = VecDeque::from([from]);
    let mut seen: BTreeSet<usize> = BTreeSet::from([from]);
    while let Some(node) = queue.pop_front() {
        if node == to {
            let mut path = vec![node];
            let mut cursor = node;
            while cursor != from {
                cursor = parent[&cursor];
                path.push(cursor);
            }
            path.reverse();
            return Some(path);
        }
        for &next in depends.get(&node).into_iter().flatten() {
            if seen.insert(next) {
                parent.insert(next, node);
                queue.push_back(next);
            }
        }
    }
    None
}
/// A comment line or a blank one.
pub fn skipped(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}
/// The same shape, another comment marker: another table.
pub fn skipped_ini(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with(';')
}
/// A state machine's stop reason.
pub enum Run { Stopped { tripped: u8, partial: Vec<u8> }, Running }
impl Run {
    /// The governor that tripped.
    pub fn tripped(&self) -> Option<u8> {
        match self {
            Self::Stopped { tripped, .. } => Some(*tripped),
            Self::Running => None,
        }
    }
    /// The partial answers: the same shape over another field.
    pub fn partial(&self) -> Option<&Vec<u8>> {
        match self {
            Self::Stopped { partial, .. } => Some(partial),
            Self::Running => None,
        }
    }
}
/// A minimal executor: a nested waker type and its impl live inside the body.
pub fn block_on<F: Future>(future: F) -> F::Output {
    struct ParkWaker(std::thread::Thread);
    impl Wake for ParkWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(ParkWaker(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}
/// Canonical decomposition, then composition.
pub fn nfc(text: &str) -> String {
    collect(text, |next| Decompose::<false, _>::new(Compose::new(next)), |stage| stage.into_next())
}
/// Compatibility decomposition, then composition: a const argument apart.
pub fn nfkc(text: &str) -> String {
    collect(text, |next| Decompose::<true, _>::new(Compose::new(next)), |stage| stage.into_next())
}
";
    const DEPENDENCY_PATH: &str = "use std::collections::{BTreeMap, BTreeSet, VecDeque};
/// The shortest dependency path, over predicate symbols.
pub fn shortest_dependency_path<'a>(depends: &'a BTreeMap<String, BTreeSet<String>>, from: &'a str, to: &str) -> Option<Vec<&'a str>> {
    let mut parent: BTreeMap<&str, &str> = BTreeMap::new();
    let mut queue: VecDeque<&str> = VecDeque::from([from]);
    let mut seen: BTreeSet<&str> = BTreeSet::from([from]);
    while let Some(node) = queue.pop_front() {
        if node == to {
            // Walk the parent chain back to `from`, then reverse it.
            let mut path = vec![node];
            let mut cursor = node;
            while cursor != from {
                cursor = parent[cursor];
                path.push(cursor);
            }
            path.reverse();
            return Some(path);
        }
        for next in depends.get(node).into_iter().flatten() {
            if seen.insert(next.as_str()) {
                parent.insert(next.as_str(), node);
                queue.push_back(next.as_str());
            }
        }
    }
    None
}
/// The same executor with the nested waker renamed.
pub fn drive<F: Future>(work: F) -> F::Output {
    struct Park(std::thread::Thread);
    impl Wake for Park {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let handle = Waker::from(Arc::new(Park(std::thread::current())));
    let mut cx = Context::from_waker(&handle);
    let mut work = Box::pin(work);
    loop {
        match work.as_mut().poll(&mut cx) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}
/// A comment line or a blank one, retyped under other names.
pub fn is_comment(text: &str) -> bool {
    let rest = text.trim();
    rest.is_empty() || rest.starts_with('#')
}
";
    const WRITE_FILE: &str = "use std::path::Path;
mod support;
fn write_file(dir: &Path, name: &str, contents: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, contents).expect(\"write fixture\");
    path.to_str().expect(\"utf-8 path\").to_owned()
}
#[test]
fn case() { let _ = write_file(Path::new(\"/tmp\"), \"a\", \"b\"); support::shared(); }
";
    const WRITE_FILE_AGAIN: &str = "use std::path::Path;
mod support;
fn write_fixture(root: &Path, file: &str, text: &str) -> String {
    let target = root.join(file);
    std::fs::write(&target, text).expect(\"write the fixture\");
    target.to_str().expect(\"a UTF-8 path\").to_owned()
}
#[test]
fn other_case() { let _ = write_fixture(Path::new(\"/tmp\"), \"a\", \"b\"); support::shared(); }
";
    const SUPPORT: &str = "/// Shared by every test target that declares it: one source, not two.
pub fn shared() -> u64 {
    let mut total = 0_u64;
    for step in 0..16_u64 {
        total = total.wrapping_mul(31).wrapping_add(step);
    }
    total
}
";
    let files = [
        (
            "crates/delta/Cargo.toml",
            "[package]\nname = \"fixture-delta\"\n",
        ),
        ("crates/delta/src/lib.rs", RULE_PATH),
        ("crates/delta/tests/one.rs", WRITE_FILE),
        ("crates/delta/tests/two.rs", WRITE_FILE_AGAIN),
        ("crates/delta/tests/support/mod.rs", SUPPORT),
        (
            "crates/epsilon/Cargo.toml",
            "[package]\nname = \"fixture-epsilon\"\n",
        ),
        ("crates/epsilon/src/lib.rs", DEPENDENCY_PATH),
    ];
    Memory {
        files: files
            .into_iter()
            .map(|(path, text)| (path.to_owned(), text.to_owned()))
            .collect(),
    }
}

/// The near-miss cases: each seeded copy is one group with its original, and
/// no neighbour joins a group.
fn near_miss_cases() -> Vec<(&'static str, bool)> {
    let Ok(workspace) = Workspace::walk(&near_miss_tree()) else {
        return vec![("fixture inventory is complete", false)];
    };
    let groups: Vec<Vec<&str>> = census::isomorphic_groups(&workspace)
        .iter()
        .map(|group| {
            let mut members: Vec<&str> = group
                .members
                .iter()
                .map(|&index| workspace.units[index].symbol.as_str())
                .collect();
            members.sort_unstable();
            members
        })
        .collect();
    let grouped = |symbol: &str| groups.iter().flatten().any(|member| *member == symbol);
    let small = census::isomorphic_groups(&workspace)
        .iter()
        .find(|group| {
            group
                .members
                .iter()
                .any(|&index| workspace.units[index].name == "skipped")
        })
        .map_or(0, |group| group.tokens);
    let findings = ledger::parse("").map_or_else(
        |error| vec![error],
        |ledger| census::check_findings(&workspace, &ledger),
    );
    vec![
        (
            "the near-miss fixture walks cleanly",
            workspace.errors.is_empty(),
        ),
        (
            "two breadth-first searches that differ only in `&next`/`parent[&cursor]` against `next.as_str()`/`parent[cursor]` are one group",
            groups.contains(&vec![
                "fixture_delta::shortest_rule_path",
                "fixture_epsilon::shortest_dependency_path",
            ]),
        ),
        (
            "a helper copied between two tests/ files is one group",
            groups.contains(&vec![
                "fixture_delta::test_crate::one::write_file",
                "fixture_delta::test_crate::two::write_fixture",
            ]),
        ),
        (
            "a copy below the old thirty-token floor is one group",
            groups.contains(&vec![
                "fixture_delta::skipped",
                "fixture_epsilon::is_comment",
            ]) && (MIN_TOKENS..30).contains(&small),
        ),
        (
            "a support module every test target declares is one source, not a group",
            !grouped("fixture_delta::test_crate::one::support::shared")
                && workspace
                    .units
                    .iter()
                    .filter(|unit| unit.name == "shared")
                    .count()
                    == 1,
        ),
        (
            "a small body of the same shape with a different constant is another table",
            !grouped("fixture_delta::skipped_ini"),
        ),
        (
            "two accessors of the same shape over different fields are not grouped",
            !grouped("fixture_delta::Run::tripped") && !grouped("fixture_delta::Run::partial"),
        ),
        (
            "a const generic argument is kept: `::<true, _>` and `::<false, _>` are not grouped",
            !grouped("fixture_delta::nfc") && !grouped("fixture_delta::nfkc"),
        ),
        (
            "a function whose body declares a nested struct and impl is one group with its copy once the nested type is renamed",
            groups.contains(&vec!["fixture_delta::block_on", "fixture_epsilon::drive"]),
        ),
        (
            "--check fails on exactly the four seeded near-miss groups",
            findings.len() == 4
                && findings
                    .iter()
                    .all(|finding| finding.starts_with("isomorphic bodies")),
        ),
    ]
}

/// One seeded case: its name and whether it held.
fn self_test_cases() -> Vec<(&'static str, bool)> {
    let tree: &dyn Tree = &fixture_tree();
    let Ok(workspace) = Workspace::walk(tree) else {
        return vec![("fixture inventory is complete", false)];
    };
    let Ok(plain) = ledger::parse(FIXTURE_JOB) else {
        return vec![("the fixture ledger parses", false)];
    };
    let with_variant = |detector: &str| {
        ledger::parse(&format!(
            "{FIXTURE_JOB}{}",
            FIXTURE_VARIANT.replace("DETECTOR", detector)
        ))
    };
    let (Ok(isomorphic), Ok(forbidden)) = (with_variant("isomorphic"), with_variant("forbidden"))
    else {
        return vec![("the fixture ledger with a variant parses", false)];
    };
    let groups = census::isomorphic_groups(&workspace);
    let group_symbols: Vec<Vec<&str>> = groups
        .iter()
        .map(|group| {
            group
                .members
                .iter()
                .map(|&index| workspace.units[index].symbol.as_str())
                .collect()
        })
        .collect();
    let Some(job) = plain.job("fnv") else {
        return vec![("the fixture job exists", false)];
    };
    let home_package = census::home(job, &workspace).map(|home| home.package);
    let found = home_package
        .as_ref()
        .map_or_default(|package| census::matches(job, &workspace, package));
    let matched: Vec<(&str, bool)> = found
        .iter()
        .map(|found| (found.symbol.as_str(), found.in_home))
        .collect();
    let copies_with_forbidden_variant = forbidden.job("fnv").map_or(usize::MAX, |job| {
        census::copies(&census::matches(job, &workspace, "fixture-alpha"))
    });
    let mut cases = vec![
        (
            "the walk reads every fixture file",
            workspace.errors.is_empty(),
        ),
        (
            "a renamed, re-spelt copy of a body is one isomorphic group with its original",
            group_symbols == [vec!["fixture_alpha::fnv1a", "fixture_beta::fold"]],
        ),
        (
            "a body of the same size with different control flow is not grouped",
            !group_symbols
                .iter()
                .flatten()
                .any(|symbol| *symbol == "fixture_beta::count"),
        ),
        (
            "test-only code is never walked, and a tests/ file is walked as a test crate of its own",
            !workspace.units.iter().any(|unit| unit.name == "fnv_again")
                && workspace.units.iter().any(|unit| {
                    unit.symbol == "fixture_beta::test_crate::copy::fnv1a" && !unit.shipping
                }),
        ),
        (
            "the home resolves to its package",
            home_package.as_deref() == Ok("fixture-alpha"),
        ),
        (
            "a decimal spelling of a forbidden hex constant is a copy outside the home",
            matched.contains(&("fixture_beta::fold", false))
                && matched.contains(&("fixture_alpha::fnv1a", true)),
        ),
        (
            "a hex-digit table is a forbidden fingerprint and a near-miss table is not",
            matched.contains(&("fixture_beta::digits::DIGITS", false))
                && !matched
                    .iter()
                    .any(|(symbol, _)| *symbol == "fixture_beta::digits::NOT_DIGITS"),
        ),
        (
            "a forbidden constant in a tests/ file is a copy too",
            matched.contains(&("fixture_beta::test_crate::copy::fnv1a", false)),
        ),
        (
            "--count counts all three copies",
            census::copies(&found) == 3,
        ),
        (
            "--check reports the unsanctioned group and all three copies",
            census::check_findings(&workspace, &plain).len() == 4,
        ),
        (
            "an isomorphic variant row sanctions its group",
            census::check_findings(&workspace, &isomorphic).len() == 3,
        ),
        (
            "a forbidden variant row removes its copy from the count",
            copies_with_forbidden_variant == 2,
        ),
    ];
    cases.extend(distinct_cases());
    cases.extend(near_miss_cases());
    cases.extend(policy::self_test_cases());
    cases.extend(source_policy::fixtures::cases());
    cases.extend(asm_reports::self_test_cases());
    cases.extend(workflow_security::self_test_cases());
    cases.extend(cargo_policy::self_test_cases());
    cases
}

fn self_test() -> ExitCode {
    let mut failed = 0;
    for (name, held) in self_test_cases() {
        if held {
            println!("PASS: {name}");
        } else {
            println!("FAIL: {name}");
            failed += 1;
        }
    }
    if failed == 0 {
        println!("OK: helper-census self-test");
        ExitCode::SUCCESS
    } else {
        eprintln!("helper-census self-test: {failed} case(s) failed");
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::{Mode, non_rust, parse_arguments, self_test_cases};

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter()
            .map(|arg| (*arg).to_owned())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn every_seeded_case_holds() {
        for (name, held) in self_test_cases() {
            assert!(held, "{name}");
        }
    }

    #[test]
    fn baseline_takes_an_optional_path() {
        assert_eq!(
            parse_arguments(args(&["--baseline"])).expect("bare").mode,
            Mode::Baseline(None)
        );
        assert_eq!(
            parse_arguments(args(&["--baseline", "out.json"]))
                .expect("with a path")
                .mode,
            Mode::Baseline(Some("out.json".into()))
        );
        let followed =
            parse_arguments(args(&["--baseline", "--root", "."])).expect("followed by a flag");
        assert_eq!(followed.mode, Mode::Baseline(None));
    }

    #[test]
    fn two_modes_or_none_are_refused() {
        assert!(parse_arguments(args(&["--check", "--index"])).is_err());
        assert!(parse_arguments(args(&[])).is_err());
        assert!(parse_arguments(args(&["--count"])).is_err());
        assert_eq!(
            parse_arguments(args(&["--count", "fnv"]))
                .expect("one mode")
                .mode,
            Mode::Count("fnv".to_owned())
        );
    }

    #[test]
    fn the_ratchet_needs_exactly_one_base_and_a_target() {
        let ok = parse_arguments(args(&[
            "--non-rust-ratchet",
            "--merge-base-with",
            "origin/main",
            "--target",
            "index",
        ]))
        .expect("complete");
        assert_eq!(ok.mode, Mode::NonRustRatchet);
        assert_eq!(
            ok.base,
            Some(non_rust::Base::MergeBaseWith("origin/main".to_owned()))
        );
        assert_eq!(ok.target, Some(non_rust::Target::Index));
        let rev = parse_arguments(args(&[
            "--non-rust-ratchet",
            "--base",
            "abc",
            "--target",
            "rev:HEAD",
        ]))
        .expect("explicit base and commit target");
        assert_eq!(rev.target, Some(non_rust::Target::Rev("HEAD".to_owned())));
        for refused in [
            &["--non-rust-ratchet", "--target", "index"][..],
            &["--non-rust-ratchet", "--base", "a"],
            &[
                "--non-rust-ratchet",
                "--base",
                "a",
                "--merge-base-with",
                "b",
                "--target",
                "index",
            ],
            &["--non-rust-ratchet", "--base", "a", "--target", "staged"],
            &["--non-rust-ratchet", "--base", "a", "--target", "rev:"],
            &["--check", "--target", "index"],
        ] {
            assert!(parse_arguments(args(refused)).is_err(), "{refused:?}");
        }
    }
}
