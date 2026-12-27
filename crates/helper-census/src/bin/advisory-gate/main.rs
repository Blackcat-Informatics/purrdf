// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The dependency-advisory gate: inventories every shipped lock and installed release tool,
//! checks the advisory snapshots for freshness, applies the exception ledger to the scanners'
//! native reports and binds release preparation to the exact audited lock state.
//!
//! ```text
//! advisory-gate inventory --root DIR --out DIR [--tools-root DIR]
//! advisory-gate lock-state --root DIR [--tools-root DIR]
//! advisory-gate reference-time --checkout DIR --ref REF
//! advisory-gate freshness --checkout DIR --revision SHA --max-age-days N --receipt FILE [--as-of SECONDS]
//! advisory-gate pypi-pins --root DIR --out FILE [--tools-root DIR]
//! advisory-gate evaluate --exceptions FILE --manifest FILE --out FILE --pypi FILE
//!                        [--root DIR] [--osv FILE]... [--cargo-deny FILE=LOCK]... [--registry FILE=LOCK]...
//! advisory-gate verify-evidence --root DIR --evidence DIR [--as-of SECONDS]
//! ```

mod date;
mod exceptions;
mod findings;
mod graph;
mod inventory;
mod pypi;
// The shared TOML module also serves the library's manifest parser; this binary
// uses only `parse` and `Value`, so its `parse_manifest` is unused here.
#[path = "../../toml.rs"]
#[allow(
    dead_code,
    reason = "this binary uses only parse and Value of the shared TOML module"
)]
mod toml;
// The one reader of a locked release; this binary uses only `read_locked_release`.
#[path = "../../wasm_bindgen_release.rs"]
#[allow(
    dead_code,
    reason = "this binary uses only the lock reader of the shared module"
)]
mod wasm_bindgen_release;

use date::Day;
use findings::Finding;
use purrdf_lex::json::{self, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const LEDGER: &str = "advisory-exceptions.toml";
const TOOLS: &str = ".github/advisory-tools.toml";
const DOWNLOADS: &str = ".github/release-downloads.tsv";
const TOOLS_STAGE: &str = "stage/tools/tools.cdx.json";

type Outcome<T = ()> = Result<T, Vec<String>>;

fn one<T>(result: Result<T, String>) -> Outcome<T> {
    result.map_err(|message| vec![message])
}

struct Arguments(BTreeMap<String, Vec<String>>);

impl Arguments {
    fn parse(arguments: &[String]) -> Outcome<Self> {
        let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut rest = arguments.iter();
        while let Some(flag) = rest.next() {
            let name = flag
                .strip_prefix("--")
                .ok_or_else(|| vec![format!("unexpected argument `{flag}`")])?;
            let value = rest
                .next()
                .ok_or_else(|| vec![format!("`--{name}` needs a value")])?;
            map.entry(name.to_owned()).or_default().push(value.clone());
        }
        Ok(Self(map))
    }

    fn all(&self, name: &str) -> &[String] {
        self.0.get(name).map_or(&[], Vec::as_slice)
    }

    fn one(&self, name: &str) -> Outcome<&str> {
        match self.all(name) {
            [value] => Ok(value),
            _ => Err(vec![format!("expected exactly one `--{name}`")]),
        }
    }

    /// The checkout that carries the tool ledger; the audited root unless `--tools-root` says
    /// otherwise.
    fn tools_root(&self) -> Outcome<PathBuf> {
        self.0
            .get("tools-root")
            .map_or_else(|| self.root(), |values| Ok(PathBuf::from(&values[0])))
    }

    /// The day freshness and expiry are judged on: the UTC day of `--as-of` (Unix seconds) when
    /// given, otherwise today.
    fn reference_day(&self) -> Outcome<Day> {
        match self.all("as-of") {
            [] => Day::today().map_err(|error| vec![error]),
            [seconds] => one(seconds
                .parse::<i128>()
                .map(|seconds| Day(seconds.div_euclid(86_400)))
                .map_err(|error| format!("`--as-of` must be Unix seconds: {error}"))),
            _ => Err(vec!["expected at most one `--as-of`".to_owned()]),
        }
    }

    fn root(&self) -> Outcome<PathBuf> {
        Ok(PathBuf::from(
            self.0.get("root").map_or(".", |values| values[0].as_str()),
        ))
    }
}

fn read(path: &Path) -> Outcome<String> {
    one(fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display())))
}

fn write(path: &Path, text: &str) -> Outcome {
    if let Some(parent) = path.parent() {
        one(fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display())))?;
    }
    one(fs::write(path, text).map_err(|error| format!("{}: {error}", path.display())))
}

/// The locks of the audited source, and the tools of the workflow's own revision.
struct Audit {
    locks: Vec<inventory::Lock>,
    tools: Vec<inventory::Tool>,
    root: PathBuf,
    tools_root: PathBuf,
}

impl Audit {
    /// Audits the locks tracked in `root`. The tool ledger, the release downloads and the set of
    /// locks every checkout must ship come from `tools_root`, the revision that runs the audit;
    /// they are the same checkout unless a workflow audits an earlier qualified source.
    fn of(root: &Path, tools_root: &Path) -> Outcome<Self> {
        let paths = one(inventory::tracked(root))?;
        let locks = one(inventory::locks(root, &paths))?;
        let anchor = one(inventory::required_locks(tools_root))?;
        let downloads = read(&tools_root.join(DOWNLOADS))?;
        let tools = inventory::tools(
            tools_root,
            &read(&tools_root.join(TOOLS))?,
            &downloads,
            &anchor,
        )?;
        let mut locks = locks;
        locks.extend(inventory::workflow_locks(&locks, &anchor, &downloads));
        locks.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(Self {
            locks,
            tools,
            root: root.to_path_buf(),
            tools_root: tools_root.to_path_buf(),
        })
    }

    /// The checkout that `lock` is read from.
    fn root_of(&self, lock: &inventory::Lock) -> &Path {
        if lock.workflow {
            &self.tools_root
        } else {
            &self.root
        }
    }

    fn state(&self) -> String {
        inventory::state(&self.locks, &self.tools)
    }
}

fn inventory_command(arguments: &Arguments) -> Outcome {
    let root = arguments.root()?;
    let tools_root = arguments.tools_root()?;
    let out = PathBuf::from(arguments.one("out")?);
    let audit = Audit::of(&root, &tools_root)?;
    let mut entries = Vec::new();
    let mut staged = 0_u32;
    for lock in &audit.locks {
        let mut entry = vec![
            ("path", Value::from(lock.path.as_str())),
            ("kind", Value::from(lock.kind.label())),
            ("sha256", Value::from(lock.sha256.as_str())),
        ];
        if lock.kind != inventory::Kind::Cargo {
            staged += 1;
            let relative = format!("stage/{staged}/{}", lock.kind.staged_name(&lock.path));
            let bytes = one(inventory::staged_bytes(audit.root_of(lock), lock))?;
            let target = out.join(&relative);
            one(target
                .parent()
                .map_or(Ok(()), fs::create_dir_all)
                .map_err(|error| format!("{}: {error}", target.display())))?;
            one(
                fs::write(&target, bytes).map_err(|error| format!("{}: {error}", target.display()))
            )?;
            entry.push(("staged", Value::from(relative)));
        }
        entries.push(Value::object(entry));
    }
    entries.push(Value::object([
        ("path", Value::from(TOOLS)),
        ("kind", Value::from("tools")),
        ("staged", Value::from(TOOLS_STAGE)),
    ]));
    write(
        &out.join(TOOLS_STAGE),
        &(json::write_pretty(&inventory::sbom(&audit.tools)) + "\n"),
    )?;
    write(
        &out.join("manifest.json"),
        &(json::write_pretty(&Value::from(entries)) + "\n"),
    )?;
    write(&out.join("lock-state.txt"), &(audit.state() + "\n"))?;
    Ok(())
}

/// Every registry version pinned by the Python locks `(label, kind, file)`, keyed by label.
fn python_pins(
    locks: impl Iterator<Item = (String, inventory::Kind, PathBuf)>,
) -> Outcome<BTreeSet<(String, pypi::Pin)>> {
    let mut pinned = BTreeSet::new();
    for (label, kind, file) in locks {
        if !matches!(kind, inventory::Kind::Uv | inventory::Kind::Requirements) {
            continue;
        }
        let text = read(&file)?;
        for pin in one(pypi::pins(kind, &text).map_err(|error| format!("{label}: {error}")))? {
            pinned.insert((label.clone(), pin));
        }
    }
    Ok(pinned)
}

/// Lists the pinned Python versions, one JSON object per line, for the registry lookup.
fn pypi_pins_command(arguments: &Arguments) -> Outcome {
    let audit = Audit::of(&arguments.root()?, &arguments.tools_root()?)?;
    let pinned = python_pins(audit.locks.iter().map(|lock| {
        (
            lock.path.clone(),
            lock.kind,
            audit.root_of(lock).join(lock.file()),
        )
    }))?;
    let lines: String = pinned
        .iter()
        .map(|(lockfile, (name, version))| {
            json::write_compact(&Value::object([
                ("lockfile", Value::from(lockfile.as_str())),
                ("name", Value::from(name.as_str())),
                ("version", Value::from(version.as_str())),
            ])) + "\n"
        })
        .collect();
    write(Path::new(arguments.one("out")?), &lines)
}

/// The Unix time a tag authorizes its release at: the tagger date in `listing`, the output of
/// `git for-each-ref --format=%(taggerdate:unix)` for `reference`. A lightweight or missing tag
/// has none.
fn tagger_time(reference: &str, listing: &str) -> Result<i128, String> {
    listing.trim().parse().map_err(|_| {
        format!(
            "{reference} has no tagger date: it is missing from the checkout or is a lightweight tag; create release tags with `git tag -a` and fetch the tag object"
        )
    })
}

/// Prints the instant freshness is judged at: the tag's tagger date for a tag reference, so
/// every attempt of one release judges at the instant it was authorized, otherwise now.
fn reference_time_command(arguments: &Arguments) -> Outcome {
    let reference = arguments.one("ref")?;
    if !reference.starts_with("refs/tags/") {
        let now = one(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| format!("the system clock is before 1970: {error}")))?;
        println!("{}", now.as_secs());
        return Ok(());
    }
    let output = one(Command::new("git")
        .args(["-C", arguments.one("checkout")?, "for-each-ref"])
        .arg("--format=%(taggerdate:unix)")
        .arg(reference)
        .output()
        .map_err(|error| format!("git for-each-ref: {error}")))?;
    println!(
        "{}",
        one(tagger_time(
            reference,
            &String::from_utf8_lossy(&output.stdout)
        ))?
    );
    Ok(())
}

/// The age in days of a snapshot committed at `committed` seconds, when it is in the future or
/// older than `max_days` on `today`; `None` when it is valid.
fn outside_validity(committed: i128, today: Day, max_days: i128) -> Option<i128> {
    let age = today.0 - committed.div_euclid(86_400);
    (age < 0 || age > max_days).then_some(age)
}

/// The days an advisory snapshot stays valid, as the audit workflow requires.
const SNAPSHOT_DAYS: i128 = 7;

/// Why a recorded snapshot receipt (`<revision> <commit time>`) no longer holds on `today`.
fn stale_receipt(name: &str, receipt: &str, today: Day) -> Option<String> {
    let Some(committed) = receipt
        .split_whitespace()
        .nth(1)
        .and_then(|time| time.parse::<i128>().ok())
    else {
        return Some(format!("the {name} snapshot receipt is malformed"));
    };
    outside_validity(committed, today, SNAPSHOT_DAYS).map(|age| {
        format!(
            "the {name} snapshot was {age} day(s) old, outside its {SNAPSHOT_DAYS}-day validity; dispatch a new audit"
        )
    })
}

fn freshness_command(arguments: &Arguments) -> Outcome {
    let checkout = arguments.one("checkout")?;
    let revision = arguments.one("revision")?;
    let max_days: i128 = one(arguments
        .one("max-age-days")?
        .parse()
        .map_err(|error| format!("`--max-age-days`: {error}")))?;
    let output = one(Command::new("git")
        .args(["-C", checkout, "log", "-1", "--format=%H %ct"])
        .output()
        .map_err(|error| format!("git log in {checkout}: {error}")))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let parsed = text
        .split_once(' ')
        .and_then(|(head, time)| Some((head, time.trim().parse::<i128>().ok()?)));
    let (Some((head, committed)), true) = (parsed, output.status.success()) else {
        return Err(vec![format!(
            "unable to read the advisory snapshot at {checkout}; check that revision {revision} is available"
        )]);
    };
    if head != revision {
        return Err(vec![format!(
            "advisory snapshot at {checkout} is {head}, not the pinned {revision}"
        )]);
    }
    let today = arguments.reference_day()?;
    if let Some(age) = outside_validity(committed, today, max_days) {
        return Err(vec![format!(
            "advisory snapshot {revision} was committed {age} day(s) before today, outside its {max_days}-day validity; verify the upstream commit time and move the pin to a reviewed newer commit"
        )]);
    }
    write(
        Path::new(arguments.one("receipt")?),
        &format!("{head} {committed}\n"),
    )
}

fn pairs<'a>(arguments: &'a Arguments, name: &str) -> Outcome<Vec<(&'a str, &'a str)>> {
    arguments
        .all(name)
        .iter()
        .map(|value| {
            value
                .rsplit_once('=')
                .ok_or_else(|| vec![format!("`--{name}` expects FILE=LOCK, got `{value}`")])
        })
        .collect()
}

/// Whether a manifest kind is a Cargo lock that the Cargo advisory and registry routes audit.
fn cargo_audited(kind: &str) -> bool {
    matches!(kind, "cargo" | "archive-lock")
}

/// Every dependency path of a finding. A Cargo lock yields its graph's paths; a lock whose graph
/// the audit does not resolve has the single path from the lock to the package, which the ledger
/// cannot accept: it refuses every entry for a lock that is not a Cargo lock.
fn dependency_paths(
    finding: &Finding,
    entries: &[(String, Option<String>, String)],
    root: &Path,
    manifest_dir: &Path,
) -> Result<Vec<String>, String> {
    let (_, staged, kind) = entries
        .iter()
        .find(|(path, _, _)| *path == finding.lockfile)
        .ok_or_else(|| {
            format!(
                "finding in {}, which the manifest does not list",
                finding.lockfile
            )
        })?;
    if !cargo_audited(kind) {
        return Ok(vec![format!("{} > {}", finding.lockfile, finding.package)]);
    }
    let file = staged.as_deref().map_or_else(
        || root.join(&finding.lockfile),
        |staged| manifest_dir.join(staged),
    );
    let text = fs::read_to_string(&file).map_err(|error| format!("{}: {error}", file.display()))?;
    graph::affected_paths(&text, &finding.package, &finding.version)
        .map_err(|error| format!("{}: {error}", finding.describe()))
}

fn evaluate_command(arguments: &Arguments) -> Outcome {
    let today = match arguments.0.get("today") {
        Some(values) => {
            Day::parse(&values[0]).ok_or_else(|| vec!["`--today` must be YYYY-MM-DD".to_owned()])?
        }
        None => Day::today().map_err(|error| vec![error])?,
    };
    let ledger_text = read(Path::new(arguments.one("exceptions")?))?;
    let accepted = exceptions::parse(&ledger_text, today).map_err(|problems| {
        problems
            .into_iter()
            .map(|problem| format!("{LEDGER}: {problem}"))
            .collect::<Vec<_>>()
    })?;
    let manifest = one(json::read(&read(Path::new(arguments.one("manifest")?))?)
        .map_err(|error| format!("manifest: {error}")))?;
    let entries: Vec<(String, Option<String>, String)> = manifest
        .as_array()
        .ok_or_else(|| vec!["manifest is not an array".to_owned()])?
        .iter()
        .filter_map(|entry| {
            Some((
                entry.get("path")?.as_str()?.to_owned(),
                entry
                    .get("staged")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                entry.get("kind")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    let lockfile_of = |source: &str| {
        entries
            .iter()
            .find(|(_, staged, _)| {
                staged
                    .as_deref()
                    .is_some_and(|staged| source.ends_with(staged))
            })
            .map(|(path, _, _)| path.clone())
    };
    let mut found: Vec<Finding> = Vec::new();
    let mut problems = Vec::new();
    for report in arguments.all("osv") {
        match read(Path::new(report)).and_then(|text| one(findings::parse_osv(&text, &lockfile_of)))
        {
            Ok(mut more) => found.append(&mut more),
            Err(mut more) => problems.append(&mut more),
        }
    }
    if arguments.all("osv").is_empty() {
        problems.push("no `--osv` report: the npm, Python and tool audits did not run".to_owned());
    }
    let cargo = pairs(arguments, "cargo-deny")?;
    let registry = pairs(arguments, "registry")?;
    for (path, _, _) in entries.iter().filter(|(_, _, kind)| cargo_audited(kind)) {
        for (name, flag) in [("cargo-deny", &cargo), ("registry", &registry)] {
            if !flag.iter().any(|(_, lock)| lock == path) {
                problems.push(format!(
                    "no `--{name}` report for {path}; every Cargo lock must be audited"
                ));
            }
        }
    }
    for (file, lock) in &cargo {
        match read(Path::new(file)).and_then(|text| one(findings::parse_cargo_deny(&text, lock))) {
            Ok(mut more) => found.append(&mut more),
            Err(mut more) => problems.append(&mut more),
        }
    }
    for (file, lock) in &registry {
        match read(Path::new(file)).and_then(|text| one(findings::parse_yanks(&text, lock))) {
            Ok(mut more) => found.append(&mut more),
            Err(mut more) => problems.append(&mut more),
        }
    }
    let root = arguments.root()?;
    let manifest_dir = Path::new(arguments.one("manifest")?)
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let expected = python_pins(entries.iter().filter_map(|(path, staged, kind)| {
        Some((
            path.clone(),
            inventory::Kind::from_label(kind)?,
            manifest_dir.join(staged.as_deref()?),
        ))
    }))?;
    match read(Path::new(arguments.one("pypi")?))
        .and_then(|text| pypi::parse_records(&text, &expected))
    {
        Ok(mut more) => found.append(&mut more),
        Err(mut more) => problems.append(&mut more),
    }
    let mut used = vec![false; accepted.len()];
    let mut excepted = Vec::new();
    for finding in &mut found {
        match dependency_paths(finding, &entries, &root, &manifest_dir) {
            Ok(paths) => finding.paths = paths,
            Err(problem) => problems.push(problem),
        }
    }
    for finding in found.iter().filter(|finding| !finding.paths.is_empty()) {
        let unaccepted = finding.unaccepted(&accepted, &mut used);
        if unaccepted.is_empty() {
            excepted.push(finding.describe());
        } else {
            problems.push(format!(
                "unaccepted finding: {} via {}",
                finding.describe(),
                unaccepted.join("; ")
            ));
        }
    }
    for (exception, used) in accepted.iter().zip(&used) {
        if !used {
            problems.push(format!(
                "{LEDGER}: stale exception for {} {} {} (expires {}): no scanner reported it; remove it",
                exception.advisory, exception.package, exception.version, exception.expires.render()
            ));
        }
    }
    let list =
        |items: Vec<String>| Value::from(items.into_iter().map(Value::from).collect::<Vec<_>>());
    let evaluation = Value::object([
        ("evaluated_on", Value::from(today.render())),
        (
            "findings",
            Value::from(i64::try_from(found.len()).unwrap_or(i64::MAX)),
        ),
        ("excepted", list(excepted)),
        ("failures", list(problems.clone())),
        ("exceptions", one(toml_json(&ledger_text))?),
    ]);
    write(
        Path::new(arguments.one("out")?),
        &(json::write_pretty(&evaluation) + "\n"),
    )?;
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

fn toml_json(text: &str) -> Result<Value, String> {
    toml::parse(text)
        .map(|root| toml::Value::Table(root).to_json())
        .map_err(|error| format!("{LEDGER}: {error}"))
}

fn verify_command(arguments: &Arguments) -> Outcome {
    let root = arguments.root()?;
    let tools_root = arguments.tools_root()?;
    let evidence = PathBuf::from(arguments.one("evidence")?);
    let audited = read(&evidence.join("lock-state.txt"))?;
    let revision = read(&evidence.join("source-revision.txt"))?;
    let head = one(Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|error| format!("git rev-parse: {error}")))?;
    let head = String::from_utf8_lossy(&head.stdout);
    let mut problems = Vec::new();
    if revision.trim() != head.trim() {
        problems.push(format!(
            "the audit covered commit {}, not {}",
            revision.trim(),
            head.trim()
        ));
    }
    let current = Audit::of(&root, &tools_root)?.state();
    if audited.trim() != current {
        problems.push(format!(
            "the audited lock state {} differs from the tree's {current}",
            audited.trim()
        ));
    }
    let today = arguments.reference_day()?;
    for database in ["rustsec", "ghsa"] {
        let receipt = read(&evidence.join(format!("{database}-revision.txt")))?;
        problems.extend(stale_receipt(database, &receipt, today));
    }
    if let Err(expired) = exceptions::parse(&read(&evidence.join(LEDGER))?, today) {
        problems.extend(
            expired
                .into_iter()
                .map(|problem| format!("the audited exceptions no longer hold: {problem}")),
        );
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

fn run(arguments: &[String]) -> Outcome {
    let [command, rest @ ..] = arguments else {
        return Err(vec![
            "usage: advisory-gate inventory|lock-state|pypi-pins|reference-time|freshness|evaluate|verify-evidence ..."
                .to_owned(),
        ]);
    };
    let parsed = Arguments::parse(rest)?;
    match command.as_str() {
        "inventory" => inventory_command(&parsed),
        "lock-state" => {
            println!(
                "{}",
                Audit::of(&parsed.root()?, &parsed.tools_root()?)?.state()
            );
            Ok(())
        }
        "pypi-pins" => pypi_pins_command(&parsed),
        "reference-time" => reference_time_command(&parsed),
        "freshness" => freshness_command(&parsed),
        "evaluate" => evaluate_command(&parsed),
        "verify-evidence" => verify_command(&parsed),
        other => Err(vec![format!("unknown command `{other}`")]),
    }
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match run(&arguments) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problems) => {
            for problem in problems {
                eprintln!("advisory-gate: {problem}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_older_than_the_snapshot_validity_is_refused_and_the_last_valid_day_is_not() {
        let today = Day(20_000);
        let receipt = |days_old: i128| format!("abc {}\n", (today.0 - days_old) * 86_400 + 5);
        assert_eq!(
            stale_receipt("rustsec", &receipt(SNAPSHOT_DAYS), today),
            None
        );
        assert!(stale_receipt("rustsec", &receipt(SNAPSHOT_DAYS + 1), today).is_some());
        assert!(
            stale_receipt("ghsa", "abc\n", today).is_some(),
            "no commit time"
        );
    }

    #[test]
    fn a_tag_without_a_tagger_date_is_refused_and_an_annotated_one_gives_its_time() {
        assert_eq!(
            tagger_time("refs/tags/rust-v1", "1700000000\n"),
            Ok(1_700_000_000)
        );
        assert!(tagger_time("refs/tags/rust-v1", "\n").is_err());
    }

    #[test]
    fn freshness_is_judged_at_the_reference_instant() {
        let arguments =
            Arguments::parse(&["--as-of".to_owned(), "1000000000".to_owned()]).expect("arguments");
        let reference = arguments.reference_day().expect("day");
        let committed = |days_before: i128| (reference.0 - days_before) * 86_400 + 1;
        assert!(outside_validity(committed(SNAPSHOT_DAYS), reference, SNAPSHOT_DAYS).is_none());
        assert!(outside_validity(committed(SNAPSHOT_DAYS + 1), reference, SNAPSHOT_DAYS).is_some());
    }
}
