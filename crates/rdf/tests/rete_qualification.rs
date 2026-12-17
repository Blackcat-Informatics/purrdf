// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Qualification of the rete export against the unmodified upstream reader.
//!
//! The case runs the pinned upstream command-line reader against a `.rete` file
//! that it builds from the dump of an exported dataset and fetches over HTTP
//! from an empty cache, and compares its answers with PurRDF's answers over
//! the published dataset. It needs the upstream binary, so it is ignored in an
//! ordinary run:
//!
//! ```text
//! PURRDF_RETE_CLI=/path/to/rete PURRDF_RETE_WORK=/path/to/empty/dir \
//!     cargo test -p purrdf-rdf --test rete_qualification -- --ignored
//! ```
//!
//! `PURRDF_RETE_CLI` names a build of the revision recorded in
//! `docs/RETE_INTERCHANGE.md`. `PURRDF_RETE_WORK` names a directory the case
//! writes the dump, the `.rete` file, the request logs and `report.txt` into.

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_core::{RdfDataset, SparqlResult, TermValue};
use purrdf_gts::v2::snapshot::{ProjectionVariant, SnapshotProjection};
use purrdf_gts::v2::{ReadCapacity, ReadGraph, read};
use purrdf_lex::json::record::ToJson;
use purrdf_lex::json::{self, Value};
use purrdf_rdf::gts::{dataset_from_gts_v2_fold, dataset_from_gts_v2_snapshot};
use purrdf_rdf::projections::GraphSelection;
use purrdf_rdf::rete_export::{
    ReteBinding, ReteExportRequest, ReteLossClass, ReteLossPolicy, export_rete_dump,
};
use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};

const PREFIX: &str = "PREFIX e: <https://example.org/>\n";
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
const PATH: &str = "/published/graph.rete";

/// A request the host saw.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    range: Option<String>,
    conditional: Vec<String>,
    status: u16,
    body: usize,
}

/// How a host answers a `Range` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// `206` with exactly the requested slice.
    Honour,
    /// `200` with the whole file: the host ignores `Range`.
    Ignore,
    /// `206` for the first ranged request, then `404` for every later one:
    /// the host withholds the rest of the file.
    Withhold,
    /// `416` with `Content-Range: bytes */<length>` for every ranged request.
    Unsatisfiable,
    /// `206` with the right headers and half the promised body.
    Short,
}

/// A range host: serves one file at [`PATH`] with a validator and answers a
/// `Range` request as its [`Mode`] says.
struct Host {
    address: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
}

impl Host {
    fn start(file: Vec<u8>, mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (log, flag) = (seen.clone(), stop.clone());
        let etag = format!(
            "\"{}\"",
            purrdf_hash::hex::encode(purrdf_hash::blake3::hash(&file).as_bytes())
        );
        let served = AtomicBool::new(false);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(stream) = stream else { continue };
                serve(stream, &file, &etag, mode, &served, &log);
            }
        });
        Self {
            address,
            seen,
            stop,
        }
    }

    fn url(&self) -> String {
        format!("http://{}{PATH}", self.address)
    }

    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(&self.address);
    }
}

/// Appends formatted text to a report string; writing to a `String` cannot fail.
macro_rules! put {
    ($out:expr, $($arg:tt)*) => {
        write!($out, $($arg)*).expect("writing to a String cannot fail")
    };
}

fn serve(
    mut stream: TcpStream,
    file: &[u8],
    etag: &str,
    mode: Mode,
    served: &AtomicBool,
    log: &Mutex<Vec<Seen>>,
) {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read_exact(&mut byte).is_err() {
            return;
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let mut request = lines.next().unwrap().split(' ');
    let (method, path) = (request.next().unwrap(), request.next().unwrap());
    let mut range = None;
    let mut conditional = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.to_ascii_lowercase().as_str() {
            "range" => range = Some(value.trim().to_owned()),
            "if-range" | "if-match" | "if-none-match" | "if-modified-since" => {
                conditional.push(format!("{}: {}", name.to_ascii_lowercase(), value.trim()));
            }
            _ => {}
        }
    }
    let ranged = range.is_some() && mode != Mode::Ignore;
    let first_range = ranged && !served.swap(true, Ordering::SeqCst);
    let (status, body, content_range) = if path != PATH {
        (404, &file[..0], None)
    } else if ranged && mode == Mode::Unsatisfiable {
        (416, &file[..0], Some(format!("bytes */{}", file.len())))
    } else if ranged && mode == Mode::Withhold && !first_range {
        (404, &file[..0], None)
    } else if let (true, Some(spec)) = (ranged, range.as_deref()) {
        let (first, last) = spec
            .strip_prefix("bytes=")
            .and_then(|spec| spec.split_once('-'))
            .unwrap();
        let first: usize = first.parse().unwrap();
        let last = last
            .parse::<usize>()
            .map_or(file.len() - 1, |last| last.min(file.len() - 1));
        (
            206,
            &file[first..=last],
            Some(format!("bytes {first}-{last}/{}", file.len())),
        )
    } else {
        (200, file, None)
    };
    let mut response = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nETag: {etag}\r\nAccept-Ranges: {}\r\nConnection: close\r\n",
        body.len(),
        if mode == Mode::Ignore {
            "none"
        } else {
            "bytes"
        }
    );
    // A short response promises the whole slice and sends half of it.
    let body = if mode == Mode::Short && status == 206 {
        &body[..body.len() / 2]
    } else {
        body
    };
    if let Some(content_range) = content_range {
        put!(response, "Content-Range: {content_range}\r\n");
    }
    response.push_str("\r\n");
    let sent = if method == "HEAD" { 0 } else { body.len() };
    let _ = stream.write_all(response.as_bytes());
    if method != "HEAD" {
        let _ = stream.write_all(body);
    }
    log.lock().unwrap().push(Seen {
        method: method.to_owned(),
        range,
        conditional,
        status,
        body: sent,
    });
}

/// The normal form both sides are compared in: an IRI as `<iri>`, a literal as
/// its lexical form with datatype, or language and direction, a triple term as
/// its three components and a blank node as `_:` alone, since its label is
/// local to each side.
fn from_value(value: &TermValue) -> String {
    match value {
        TermValue::Iri(iri) => format!("<{iri}>"),
        TermValue::Blank { .. } => "_:".to_owned(),
        TermValue::Literal {
            lexical_form,
            language: Some(tag),
            direction,
            ..
        } => match direction {
            Some(direction) => format!("\"{lexical_form}\"@{tag}--{}", direction.as_str()),
            None => format!("\"{lexical_form}\"@{tag}"),
        },
        TermValue::Literal {
            lexical_form,
            datatype,
            ..
        } => format!("\"{lexical_form}\"^^<{datatype}>"),
        TermValue::Triple { s, p, o } => {
            format!(
                "<<( {} {} {} )>>",
                from_value(s),
                from_value(p),
                from_value(o)
            )
        }
    }
}

fn from_json(binding: &Value) -> String {
    match binding["type"].as_str().unwrap() {
        "uri" => format!("<{}>", binding["value"].as_str().unwrap()),
        "bnode" => "_:".to_owned(),
        "triple" => {
            let part = |name: &str| from_json(&binding["value"][name]);
            format!(
                "<<( {} {} {} )>>",
                part("subject"),
                part("predicate"),
                part("object")
            )
        }
        "literal" | "typed-literal" => {
            let value = binding["value"].as_str().unwrap();
            match binding.get("xml:lang") {
                Some(tag) => match binding.get("its:dir") {
                    Some(dir) => format!(
                        "\"{value}\"@{}--{}",
                        tag.as_str().unwrap(),
                        dir.as_str().unwrap()
                    ),
                    None => format!("\"{value}\"@{}", tag.as_str().unwrap()),
                },
                None => format!(
                    "\"{value}\"^^<{}>",
                    binding
                        .get("datatype")
                        .map_or(XSD_STRING, |datatype| datatype.as_str().unwrap())
                ),
            }
        }
        other => panic!("the reader answered a `{other}` term this comparison does not know"),
    }
}

/// What the unmodified reader answered, and what it cost.
struct Run {
    rows: Result<Vec<Vec<String>>, String>,
    stderr: String,
    seen: Vec<Seen>,
}

fn rete_query(cli: &Path, work: &Path, host: &Host, whole_mb: &str, query: &str) -> Run {
    let cache = work.join("empty-cache");
    std::fs::create_dir_all(&cache).unwrap();
    assert_eq!(
        std::fs::read_dir(&cache).unwrap().count(),
        0,
        "the cache is empty"
    );
    let output = Command::new(cli)
        .args([
            "sparql-url",
            &host.url(),
            &format!("{PREFIX}{query}"),
            "--json",
        ])
        .env("HOME", &cache)
        .env("XDG_CACHE_HOME", &cache)
        .env("RETE_HTTP_WHOLE_MB", whole_mb)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let seen = host.take();
    let rows = if output.status.success() {
        let document = json::read(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
        let variables: Vec<String> = document["head"]["vars"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap().to_owned())
            .collect();
        let mut rows: Vec<Vec<String>> = document["results"]["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                variables
                    .iter()
                    .map(|name| from_json(&row[name.as_str()]))
                    .collect()
            })
            .collect();
        rows.sort();
        Ok(rows)
    } else {
        Err(format!("exit {:?}", output.status.code()))
    };
    Run { rows, stderr, seen }
}

fn purrdf_query(dataset: &Arc<RdfDataset>, query: &str) -> Vec<Vec<String>> {
    let engine = NativeSparqlEngine::new();
    let query = format!("{PREFIX}{query}");
    let plan = engine.prepare_query(&query, None).unwrap();
    let SparqlResult::Solutions { rows, .. } = engine
        .query_prepared(dataset, &plan, &[], &QueryOptions::EMPTY)
        .unwrap()
    else {
        panic!("SELECT returns solutions")
    };
    let mut rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| from_value(cell.as_ref().unwrap()))
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

/// The snapshot projection of the corpus case whose input ends with `file`.
fn fixture(file: &str) -> SnapshotProjection {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../gts/tests/fixtures/v2/proposals/snapshot-projection-fidelity");
    let cases = json::read(&std::fs::read_to_string(base.join("cases.json")).unwrap()).unwrap();
    let case = cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["input_file"].as_str().unwrap().ends_with(file))
        .unwrap();
    let input = std::fs::read(base.join(case["input_file"].as_str().unwrap())).unwrap();
    let ReadGraph::Second(graph) = read(&input, ReadCapacity::default()).unwrap() else {
        panic!("expected GTS v2")
    };
    let capacity = &case["capacity"];
    graph
        .snapshot_projection(
            purrdf_hash::hex::decode_32(case["state"].as_str().unwrap()).unwrap(),
            ProjectionVariant::Visible,
            Limit::new(capacity["labelling_units"].as_u64().unwrap()),
            &mut LabellingCapacity::new(
                capacity["labelled_lines"].as_u64().unwrap(),
                capacity["labelled_bytes_per_read"].as_u64().unwrap(),
            ),
        )
        .unwrap()
}

/// Build a `.rete` file from a dump with the unmodified reader.
fn build_rete(cli: &Path, dump: &Path, out: &Path) -> Vec<u8> {
    let built = Command::new(cli)
        .arg("build")
        .arg(dump)
        .arg("-o")
        .arg(out)
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "rete build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    std::fs::read(out).unwrap()
}

/// A `.rete` file larger than the reader's first range, built from a chain of
/// statements, so a read of it needs more than the opening request.
fn chain_rete(cli: &Path, work: &Path) -> Vec<u8> {
    let mut chain = String::new();
    for n in 0..60_000 {
        put!(
            chain,
            "<https://example.org/n{n}> <https://example.org/next> <https://example.org/n{}> .\n",
            n + 1
        );
    }
    let dump = work.join("chain.nq");
    std::fs::write(&dump, &chain).unwrap();
    build_rete(cli, &dump, &work.join("chain.rete"))
}

fn env_path(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| {
        panic!("{name} is not set: the qualification needs the pinned upstream reader and a work directory")
    }))
}

#[test]
#[ignore = "needs the pinned upstream reader named by PURRDF_RETE_CLI and a directory named by PURRDF_RETE_WORK"]
fn the_unmodified_upstream_reader_answers_as_purrdf_does_over_the_selected_graphs() {
    let cli = env_path("PURRDF_RETE_CLI");
    let work = env_path("PURRDF_RETE_WORK");
    let projection = fixture("blank-nodes/source.bin");
    let published = dataset_from_gts_v2_snapshot(&projection).unwrap();
    let oracle = dataset_from_gts_v2_fold(published.import()).unwrap();

    // The audience may read the default graph and `g1`; `g2` is a private neighbour.
    let selection = GraphSelection::include(
        true,
        std::iter::once("https://example.org/g1".to_owned()).collect(),
    )
    .unwrap();
    let dump = export_rete_dump(
        &published,
        &ReteExportRequest {
            selection,
            policy: ReteLossPolicy::projecting([ReteLossClass::EmptyNamedGraph]),
            binding: ReteBinding {
                gts_digest: *projection.dataset_digest(),
                audience: "reader".to_owned(),
            },
            max_dump_bytes: 1 << 20,
        },
    )
    .unwrap();
    let dump_path = work.join("dump.nq");
    let rete_path = work.join("graph.rete");
    std::fs::write(&dump_path, dump.nquads()).unwrap();
    let built = Command::new(&cli)
        .arg("build")
        .arg(&dump_path)
        .arg("-o")
        .arg(&rete_path)
        .output()
        .unwrap();
    std::fs::write(work.join("build.log"), &built.stderr).unwrap();
    assert!(built.status.success(), "rete build failed");
    let rete = std::fs::read(&rete_path).unwrap();
    // Not evidence of privacy: the reader stores its term list compressed, with
    // shared prefixes written once, so a term can be present while its full
    // spelling is not. This search cannot tell a leak from that encoding. The
    // graph listing and the neighbour query below carry that case.
    for private in [&b"example.org/g2"[..], b"example.org/d"] {
        assert!(
            !rete.windows(private.len()).any(|window| window == private),
            "the private neighbour reached the .rete bytes"
        );
    }
    std::fs::write(
        work.join("metadata.json"),
        json::write_compact(&dump.metadata(&rete).to_json()),
    )
    .unwrap();

    // Each query, with the published answer it must give over the selected graphs.
    let queries: &[(&str, &str, bool)] = &[
        (
            "named graph",
            "SELECT ?o WHERE { GRAPH e:g1 { ?s e:p2 ?o } }",
            true,
        ),
        (
            "default graph",
            "SELECT ?o WHERE { ?x e:p1 ?o . FILTER(isIRI(?o)) }",
            true,
        ),
        (
            "multi-pattern",
            "SELECT ?y WHERE { e:a e:p1 ?x . ?x e:p1 ?y }",
            true,
        ),
        (
            "triple term",
            "SELECT ?a WHERE { ?a e:p3 <<( e:b e:p1 e:c )>> }",
            true,
        ),
        (
            "count of triple terms",
            "SELECT (COUNT(*) AS ?n) WHERE { e:a e:p3 ?t }",
            true,
        ),
        ("empty", "SELECT ?s WHERE { ?s e:absent ?o }", true),
        (
            "graphs",
            "SELECT DISTINCT ?g WHERE { GRAPH ?g { ?s ?p ?o } }",
            false,
        ),
        (
            "private neighbour",
            "SELECT ?o WHERE { GRAPH e:g2 { ?s e:p2 ?o } FILTER(isIRI(?o)) }",
            false,
        ),
    ];
    let mut report = String::new();
    let mut ranged_answers = Vec::new();
    for (mode, whole) in [("ranged", "0"), ("small file fetched whole", "8")] {
        let host = Host::start(rete.clone(), Mode::Honour);
        put!(report, "== {mode} (RETE_HTTP_WHOLE_MB={whole})\n");
        for (name, query, same_as_published) in queries {
            let run = rete_query(&cli, &work, &host, whole, query);
            let rows = run.rows.clone().unwrap_or_else(|failure| {
                panic!("{name}: the reader failed: {failure}\n{}", run.stderr)
            });
            if *same_as_published {
                assert_eq!(rows, purrdf_query(&oracle, query), "{name}");
            }
            match *name {
                "empty" => assert!(rows.is_empty(), "the empty query returned rows"),
                "private neighbour" => {
                    assert!(rows.is_empty(), "the reader found the private neighbour");
                    assert!(
                        !purrdf_query(&oracle, query).is_empty(),
                        "the published dataset holds the neighbour the reader must not"
                    );
                }
                "graphs" => assert_eq!(rows, [["<https://example.org/g1>".to_owned()]]),
                _ => {}
            }
            if mode == "ranged" {
                ranged_answers.push(rows.clone());
            }
            let bytes: usize = run.seen.iter().map(|seen| seen.body).sum();
            put!(
                report,
                "{name}: {} row(s); {} request(s), {bytes} body byte(s) of {} file byte(s)\n",
                rows.len(),
                run.seen.len(),
                rete.len()
            );
            for seen in &run.seen {
                put!(
                    report,
                    "  {} range={:?} conditional={:?} -> {} ({} bytes)\n",
                    seen.method,
                    seen.range,
                    seen.conditional,
                    seen.status,
                    seen.body
                );
            }
            for line in run.stderr.lines() {
                put!(report, "  stderr: {line}\n");
            }
            if *whole == *"0" {
                assert!(
                    run.seen.iter().any(|seen| seen.status == 206),
                    "{name}: a ranged read gets a partial response"
                );
            }
        }
    }

    // A host that ignores `Range` answers `200` with the whole file. At this
    // pin the reader keeps that body and answers each query exactly as it does
    // from a host that honours ranges, in one request that carries the file.
    let file_len = rete.len();
    let host = Host::start(rete, Mode::Ignore);
    report.push_str("== a host that ignores Range\n");
    for ((name, query, _), honoured) in queries.iter().zip(&ranged_answers) {
        let run = rete_query(&cli, &work, &host, "0", query);
        put!(report, "{name}: {:?}\n", run.rows.as_ref().map(Vec::len));
        for seen in &run.seen {
            put!(
                report,
                "  {} range={:?} -> {} ({} bytes)\n",
                seen.method,
                seen.range,
                seen.status,
                seen.body
            );
        }
        for line in run.stderr.lines() {
            put!(report, "  stderr: {line}\n");
        }
        assert_eq!(run.rows.as_ref().unwrap(), honoured, "{name}");
        assert_eq!(run.seen.len(), 1, "{name}: one request");
        assert_eq!(run.seen[0].status, 200, "{name}");
        assert_eq!(run.seen[0].body, file_len, "{name}: the whole file");
    }

    // The published dataset above is smaller than the reader's first range, so
    // one request carries it whole. A larger chain of statements, built by the
    // same reader, shows what a selective query fetches and what a host that
    // ignores `Range` does to it.
    let chain_rete = chain_rete(&cli, &work);
    let lookup = "SELECT ?o WHERE { e:n31337 e:next ?o }";
    let expected = [["<https://example.org/n31338>".to_owned()]];
    let host = Host::start(chain_rete.clone(), Mode::Honour);
    let run = rete_query(&cli, &work, &host, "0", lookup);
    assert_eq!(run.rows.as_ref().unwrap(), &expected);
    let bytes: usize = run.seen.iter().map(|seen| seen.body).sum();
    assert!(!run.seen.is_empty(), "the reader reads the file over HTTP");
    assert!(
        bytes < chain_rete.len(),
        "a selective read does not fetch the file"
    );
    put!(
        report,
        "== a {}-byte file, one lookup\n{} request(s), {bytes} body byte(s)\n",
        chain_rete.len(),
        run.seen.len()
    );
    for seen in &run.seen {
        put!(
            report,
            "  {} range={:?} conditional={:?} -> {} ({} bytes)\n",
            seen.method,
            seen.range,
            seen.conditional,
            seen.status,
            seen.body
        );
    }
    let chain_len = chain_rete.len();
    let host = Host::start(chain_rete, Mode::Ignore);
    let run = rete_query(&cli, &work, &host, "0", lookup);
    put!(
        report,
        "== the same lookup on a host that ignores Range: {:?}\n",
        run.rows
    );
    for seen in &run.seen {
        put!(
            report,
            "  {} range={:?} -> {} ({} bytes)\n",
            seen.method,
            seen.range,
            seen.status,
            seen.body
        );
    }
    for line in run.stderr.lines() {
        put!(report, "  stderr: {line}\n");
    }
    assert_eq!(run.rows.as_ref().unwrap(), &expected);
    assert_eq!(run.seen.len(), 1, "one request carries the whole file");
    assert_eq!(run.seen[0].status, 200);
    assert_eq!(run.seen[0].body, chain_len);
    std::fs::write(work.join("report.txt"), report).unwrap();
}

/// The shapes the document claims reach the reader and come back as PurRDF
/// reads them: literals typed other than `xsd:string`, language literals,
/// base directions, triple terms nested, reifiers with their annotations,
/// blank nodes and named graphs.
#[test]
#[ignore = "needs the pinned upstream reader named by PURRDF_RETE_CLI and a directory named by PURRDF_RETE_WORK"]
fn the_unmodified_upstream_reader_answers_each_advertised_shape_as_purrdf_does() {
    let cli = env_path("PURRDF_RETE_CLI");
    let work = env_path("PURRDF_RETE_WORK");
    let fixtures = [
        "directed.bin",
        "P3/project__reifier-annotation.bin",
        "P3/project__triple-term-nested.bin",
        "P3/project__language-case.bin",
        "P3/project__rich-fold.bin",
        "blank-nodes/source.bin",
    ];
    let queries = [
        "SELECT ?s ?p ?o WHERE { ?s ?p ?o }",
        "SELECT ?g ?s ?p ?o WHERE { GRAPH ?g { ?s ?p ?o } }",
    ];
    let mut report = String::new();
    let mut dumps = String::new();
    for (index, file) in fixtures.iter().enumerate() {
        let projection = fixture(file);
        let published = dataset_from_gts_v2_snapshot(&projection).unwrap();
        let oracle = dataset_from_gts_v2_fold(published.import()).unwrap();
        let dump = export_rete_dump(
            &published,
            &ReteExportRequest {
                selection: GraphSelection::All,
                policy: ReteLossPolicy::projecting([ReteLossClass::EmptyNamedGraph]),
                binding: ReteBinding {
                    gts_digest: *projection.dataset_digest(),
                    audience: "reader".to_owned(),
                },
                max_dump_bytes: 1 << 20,
            },
        )
        .unwrap();
        let dump_path = work.join(format!("shape-{index}.nq"));
        std::fs::write(&dump_path, dump.nquads()).unwrap();
        dumps.push_str(dump.nquads());
        let rete = build_rete(&cli, &dump_path, &work.join(format!("shape-{index}.rete")));
        let host = Host::start(rete, Mode::Honour);
        put!(report, "== {file}\n{}", dump.nquads());
        for query in queries {
            let run = rete_query(&cli, &work, &host, "0", query);
            let rows = run
                .rows
                .unwrap_or_else(|failure| panic!("{file}: {query}: {failure}\n{}", run.stderr));
            assert_eq!(rows, purrdf_query(&oracle, query), "{file}: {query}");
            put!(report, "{query}: {} row(s)\n", rows.len());
        }
    }
    for (shape, needle) in [
        ("a typed literal", "\"^^<"),
        ("a language literal", "\"@"),
        ("a base direction", "--ltr"),
        ("a reifier", "reifies>"),
        ("a nested triple term", "<<( <http://e/s> <http://e/p> <<("),
        ("a named graph", " <http://e/g> .\n"),
        ("a blank node", "_:b"),
    ] {
        assert!(dumps.contains(needle), "no fixture exercises {shape}");
    }

    // The reader keeps a language tag in the case it is written in, while PurRDF
    // reads the tag in lower case. The export writes the tag as PurRDF reads
    // it, so both answer alike above; a dump that kept the case would make the
    // reader answer a different term.
    let raw = work.join("tag-case.nq");
    std::fs::write(&raw, "<urn:s> <urn:p> \"x\"@EN-us .\n").unwrap();
    let rete = build_rete(&cli, &raw, &work.join("tag-case.rete"));
    let host = Host::start(rete, Mode::Honour);
    let run = rete_query(&cli, &work, &host, "0", "SELECT ?o WHERE { ?s ?p ?o }");
    put!(report, "== a tag written EN-us: {:?}\n", run.rows);
    assert_eq!(run.rows.unwrap(), [["\"x\"@EN-us".to_owned()]]);
    std::fs::write(work.join("report-shapes.txt"), report).unwrap();
}

/// A host that withholds a range, answers `416` or sends a short body makes
/// the reader fail and name the cause, never answer with fewer rows; a host
/// that serves every range gets the right count from the same file. A
/// withheld range the query never needs changes nothing.
#[test]
#[ignore = "needs the pinned upstream reader named by PURRDF_RETE_CLI and a directory named by PURRDF_RETE_WORK"]
fn the_unmodified_upstream_reader_fails_clearly_when_a_range_is_missing() {
    let cli = env_path("PURRDF_RETE_CLI");
    let work = env_path("PURRDF_RETE_WORK");
    let rete = chain_rete(&cli, &work);
    let lookup = "SELECT ?o WHERE { e:n31337 e:next ?o }";
    let count = "SELECT (COUNT(*) AS ?n) WHERE { ?s e:next ?o }";
    let mut report = String::new();
    let expected_lookup = [["<https://example.org/n31338>".to_owned()]];
    let expected_count = [[format!("\"60000\"^^<{XSD_INTEGER}>")]];
    // Each case: the host, the query, what the reader must answer when it can,
    // and the sentence its refusal carries when it cannot.
    let cases: [(Mode, &str, &[[String; 1]], &str); 7] = [
        (Mode::Honour, count, &expected_count, ""),
        (Mode::Withhold, lookup, &expected_lookup, ""),
        (Mode::Withhold, count, &[], "a range request failed"),
        (Mode::Unsatisfiable, lookup, &[], "HTTP 416"),
        (Mode::Unsatisfiable, count, &[], "HTTP 416"),
        (
            Mode::Short,
            lookup,
            &[],
            "closed before all bytes were read",
        ),
        (Mode::Short, count, &[], "closed before all bytes were read"),
    ];
    for (mode, query, answer, refusal) in cases {
        let host = Host::start(rete.clone(), mode);
        let run = rete_query(&cli, &work, &host, "0", query);
        put!(report, "== {mode:?}: {query}\n{:?}\n", run.rows);
        for seen in &run.seen {
            put!(
                report,
                "  {} range={:?} -> {} ({} bytes)\n",
                seen.method,
                seen.range,
                seen.status,
                seen.body
            );
        }
        for line in run.stderr.lines() {
            put!(report, "  stderr: {line}\n");
        }
        if refusal.is_empty() {
            assert_eq!(run.rows.unwrap(), answer, "{mode:?}: {query}");
        } else {
            assert!(run.rows.is_err(), "{mode:?}: {query}: no wrong answer");
            assert!(
                run.stderr.contains(refusal),
                "{mode:?}: {query}: the refusal names its cause: {}",
                run.stderr
            );
        }
    }
    std::fs::write(work.join("report-missing.txt"), report).unwrap();
}
