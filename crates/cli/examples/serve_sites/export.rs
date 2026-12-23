// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Authorize distinct public and private snapshots on live sites, compare the
//! original reader with the selected fold and withdraw both representations.

use purrdf_core::{RdfDataset, SparqlResult, TermValue};
use purrdf_gts::fixture::visible_snapshot_projection;
use purrdf_gts::v2::{Line, RdfFold, SegmentWriter, Term, snapshot::native::NativePacking};
use purrdf_hash::{blake3, hex, sha2::Sha256};
use purrdf_lex::json::{self, Value};
use purrdf_rdf::{
    gts::{dataset_from_gts_v2_fold, dataset_from_gts_v2_snapshot},
    projections::GraphSelection,
    rete_export::{ReteBinding, ReteExportRequest, ReteLossPolicy, ReteMetadata, export_rete_dump},
};
use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::net::UnixStream,
    path::Path,
    process::Command,
};

const STATE: &str = "e1ee70b3e4998803c4da4c160166ea2863247382c3044283822de594ccd494a5";
const NEIGHBOUR: &str = "GRAPH e:private { ?s ?p ?o }";

fn digest(bytes: &[u8]) -> String {
    hex::encode(blake3::hash(bytes).as_bytes())
}

fn build(
    dir: &Path,
    cli: &Path,
    source: &[u8],
    state: &str,
    authority: &str,
    audience: &str,
) -> (Value, ReteMetadata, std::sync::Arc<RdfDataset>) {
    let source_file = dir.join(format!("{audience}.gts"));
    let dump_file = dir.join(format!("{audience}.nq"));
    let output_file = dir.join(format!("{audience}.rete"));
    fs::write(&source_file, source).unwrap();
    let projection = visible_snapshot_projection(source, state);
    let (reference, _) = projection
        .standalone(
            NativePacking {
                inline: false,
                ..NativePacking::default()
            },
            &[],
            1 << 20,
            1 << 20,
        )
        .unwrap();
    let dataset = dataset_from_gts_v2_snapshot(&projection).unwrap();
    let oracle = dataset_from_gts_v2_fold(dataset.import()).unwrap();
    let dump = export_rete_dump(
        &dataset,
        &ReteExportRequest {
            selection: GraphSelection::All,
            policy: ReteLossPolicy::lossless(),
            binding: ReteBinding {
                gts_digest: *blake3::hash(&reference).as_bytes(),
                audience: audience.into(),
            },
            max_dump_bytes: 4096,
        },
    )
    .unwrap();
    fs::write(&dump_file, dump.nquads()).unwrap();
    assert!(
        Command::new(cli)
            .arg("build")
            .arg(&dump_file)
            .arg("-o")
            .arg(&output_file)
            .status()
            .unwrap()
            .success()
    );
    let bytes = fs::read(&output_file).unwrap();
    let receipt = dump.metadata(&bytes).unwrap();
    let export = Value::object([
        ("source", Value::from(source_file.to_str().unwrap())),
        ("authority", authority.into()),
        ("audience", audience.into()),
        ("source_sha256", hex::encode(&Sha256::digest(source)).into()),
        ("state", state.into()),
        ("variant", "visible".into()),
        ("dataset", hex::encode(projection.dataset_digest()).into()),
        ("descriptors", Value::Array(Vec::new())),
        ("max_bytes", 1_048_576.into()),
        (
            "rete",
            Value::object([
                ("path", Value::from(output_file.to_str().unwrap())),
                ("output_digest", receipt.output_digest.as_str().into()),
                ("dump_digest", receipt.dump_digest.as_str().into()),
                ("mapping_version", receipt.mapping_version.as_str().into()),
            ]),
        ),
    ]);
    (export, receipt, oracle)
}

pub(super) fn verify(dir: &Path, addr: &str, mut reload: impl FnMut(Vec<Value>) -> String) {
    let cli = std::path::PathBuf::from(
        std::env::var_os("PURRDF_RETE_CLI").expect("qualified Rete binary"),
    );
    let original = fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../gts/tests/golden/snapshot/publication.bin"),
    )
    .unwrap();
    let (source, reference) = original.split_at(386);
    let (export, receipt, oracle) = build(dir, &cli, source, STATE, "a.example", "public");
    let mut fold = RdfFold::default();
    let [s, p, o, g] = ["z", "p", "draft", "private"].map(|name| {
        fold.intern_term(Term::Iri(format!("https://example.org/{name}").into()))
            .unwrap()
    });
    fold.add_line(Line::Quad([s, p, o], Some(g))).unwrap();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&fold).unwrap();
    let state = hex::encode(&writer.add_commit().unwrap());
    let (restricted, private, private_oracle) = build(
        dir,
        &cli,
        &writer.into_inner(),
        &state,
        "edit.example",
        "editor",
    );
    assert_eq!(reload(vec![export, restricted]), "site release active");
    let get = |host: &str, path: &str, headers: &str, code: u16| {
        super::unix::get(TcpStream::connect(addr).unwrap(), host, path, headers, code)
    };
    let current = format!("/published/{STATE}.visible.current.json");
    let private_current = format!("/published/{state}.visible.current.json");
    let editor = || UnixStream::connect(dir.join("editor")).unwrap();
    let private_get = |path: &str| super::unix::get(editor(), "edit", path, "", 200);
    let private_pins = json::record::read_document(&private_get(&private_current)).unwrap();
    let private_gts = format!("/published/{}.gts", private.gts_digest);
    let private_rete = format!("/published/{}.rete", private.output_digest);
    let private_sidecar = format!(
        "/published/{}.json",
        private_pins["metadata"].as_str().unwrap()
    );
    for path in [
        &private_current,
        &private_gts,
        &private_sidecar,
        &private_rete,
    ] {
        for host in ["edit", "a"] {
            assert_eq!(get(host, path, "Range: bytes=0-3\r\n", 404), [] as [u8; 0]);
        }
    }
    assert_eq!(digest(&private_get(&private_gts)), private.gts_digest);
    assert_eq!(digest(&private_get(&private_rete)), private.output_digest);
    let metadata = json::record::read_document(&private_get(&private_sidecar)).unwrap();
    assert_eq!(metadata["audience"].as_str(), Some("editor"));
    let pins = json::record::read_document(&get("a", &current, "", 200)).unwrap();
    assert_eq!(pins["gts"].as_str().unwrap(), receipt.gts_digest);
    let metadata = pins["metadata"].as_str().unwrap();
    let sidecar = format!("/published/{metadata}.json");
    let response = get("a", &sidecar, "", 200);
    assert_eq!(digest(&response), metadata);
    let record = json::record::read_document(&response).unwrap();
    assert_eq!(
        record["output_digest"].as_str().unwrap(),
        receipt.output_digest
    );
    assert_eq!(record["audience"].as_str(), Some("public"));
    let gts = format!("/published/{}.gts", receipt.gts_digest);
    let rete = format!("/published/{}.rete", receipt.output_digest);
    for path in [&current, &gts, &sidecar, &rete] {
        assert_eq!(get("b", path, "If-None-Match: *\r\n", 404), [] as [u8; 0]);
    }
    assert_eq!(
        get("a", &gts, "If-Match: \"stale\"\r\n", 412),
        [] as [u8; 0]
    );
    assert_eq!(
        get(
            "a",
            &gts,
            "Range: bytes=0-9\r\nIf-Range: \"stale\"\r\n",
            200
        ),
        reference
    );
    assert_eq!(get("a", &gts, "Range: bytes=1811-\r\n", 416), [] as [u8; 0]);
    let reader = std::env::var_os("PURRDF_GTS_READER").expect("gts_snapshot_http example");
    assert!(
        Command::new(reader)
            .args(["site", addr])
            .status()
            .unwrap()
            .success()
    );
    let engine = NativeSparqlEngine::new();
    let public_origin = || (TcpStream::connect(addr).unwrap(), "a.example");
    for (index, pattern) in [
        "e:z e:p ?o",
        "e:z e:p e:p . e:z e:p ?o",
        "e:z e:p ?o . ?s e:p ?o",
        NEIGHBOUR,
    ]
    .iter()
    .enumerate()
    {
        let text = format!("PREFIX e: <https://example.org/> SELECT ?o WHERE {{ {pattern} }}");
        let plan = engine.prepare_query(&text, None).unwrap();
        let SparqlResult::Solutions { rows, .. } = engine
            .query_prepared(&oracle, &plan, &[], &QueryOptions::EMPTY)
            .unwrap()
        else {
            panic!("expected SELECT")
        };
        let cache = dir.join(format!("cache-{index}"));
        fs::create_dir(&cache).unwrap();
        let answer = observe(
            &cli,
            &cache,
            &text,
            public_origin,
            &rete,
            &receipt.output_digest,
            false,
        )
        .unwrap();
        if index == 0 {
            let cold = dir.join("cache-withheld");
            fs::create_dir(&cold).unwrap();
            assert!(
                observe(
                    &cli,
                    &cold,
                    &text,
                    public_origin,
                    &rete,
                    &receipt.output_digest,
                    true
                )
                .is_none()
            );
        }
        let result = answer["results"]["bindings"].as_array().unwrap();
        assert_eq!(rows.len(), result.len());
        if *pattern == NEIGHBOUR {
            assert_eq!(result.len(), 0);
            let SparqlResult::Solutions { rows, .. } = engine
                .query_prepared(&private_oracle, &plan, &[], &QueryOptions::EMPTY)
                .unwrap()
            else {
                panic!("expected SELECT")
            };
            assert_eq!(rows.len(), 1);
            let private_cache = dir.join("cache-private");
            fs::create_dir(&private_cache).unwrap();
            let answer = observe(
                &cli,
                &private_cache,
                &text,
                || (editor(), "edit.example"),
                &private_rete,
                &private.output_digest,
                false,
            )
            .unwrap();
            let bindings = answer["results"]["bindings"].as_array().unwrap();
            assert_eq!(bindings.len(), 1);
            assert_eq!(
                bindings[0]["o"]["value"].as_str(),
                Some("https://example.org/draft")
            );
            eprintln!("verified editor neighbour rows=1");
        }
        for (expected, actual) in rows.iter().zip(result) {
            let Some(TermValue::Iri(iri)) = &expected[0] else {
                panic!("expected IRI")
            };
            assert_eq!(actual["o"]["value"].as_str().unwrap(), iri.as_str());
        }
        eprintln!("verified {text} rows={}", rows.len());
    }
    // Start a request before the checkpoint and finish its headers only
    // after withdrawal. An open connection cannot carry the old grant.
    let mut pending = TcpStream::connect(addr).unwrap();
    write!(pending, "GET {gts} HTTP/1.1\r\nHost: a.example\r\n").unwrap();
    assert_eq!(reload(Vec::new()), "site release active");
    pending.write_all(b"Range: bytes=0-3\r\n\r\n").unwrap();
    let mut denied = String::new();
    pending.read_to_string(&mut denied).unwrap();
    assert!(denied.starts_with("HTTP/1.1 404 "));
    assert!(!denied.contains("ETag:"));
    assert!(denied.ends_with("\r\n\r\n"));
    for path in [&current, &gts, &sidecar, &rete] {
        assert_eq!(get("a", path, "Range: bytes=0-3\r\n", 404), [] as [u8; 0]);
    }
    super::pages::verify(dir, addr, reload);
}

// The recorder maps the local URL to the configured virtual host. All
// validators, range decisions and response bytes come from the real command.
fn observe<T: Read + Write>(
    cli: &Path,
    cache: &Path,
    query: &str,
    origin: impl Fn() -> (T, &'static str),
    path: &str,
    digest: &str,
    withhold: bool,
) -> Option<Value> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = listener.local_addr().unwrap();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let result = Command::new(cli)
                .args([
                    "sparql-url",
                    &format!("http://{proxy}{path}"),
                    query,
                    "--json",
                ])
                .env("HOME", cache)
                .env("XDG_CACHE_HOME", cache)
                .env("RETE_HTTP_WHOLE_MB", "0")
                .output();
            TcpStream::connect(proxy)
                .unwrap()
                .write_all(b"done\r\n")
                .unwrap();
            result.unwrap()
        });
        let mut ranges = 0;
        for stream in listener.incoming() {
            let mut client = BufReader::new(stream.unwrap());
            let mut line = String::new();
            client.read_line(&mut line).unwrap();
            if line == "done\r\n" {
                break;
            }
            assert!(
                line.starts_with(&format!("GET {path} "))
                    || line.starts_with(&format!("HEAD {path} "))
            );
            let (mut host, authority) = origin();
            host.write_all(line.as_bytes()).unwrap();
            write!(host, "Host: {authority}\r\n").unwrap();
            let mut ranged = false;
            loop {
                line.clear();
                assert!(client.read_line(&mut line).unwrap() > 0);
                if !line.to_ascii_lowercase().starts_with("host:") {
                    if line.to_ascii_lowercase().starts_with("range:") {
                        ranged = true;
                        ranges += 1;
                        eprint!("{line}");
                    }
                    host.write_all(line.as_bytes()).unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut response = Vec::new();
            host.read_to_end(&mut response).unwrap();
            let end = response.windows(4).position(|x| x == b"\r\n\r\n").unwrap() + 4;
            let headers = str::from_utf8(&response[..end]).unwrap();
            if ranged {
                assert!(headers.starts_with("HTTP/1.1 206 "), "{headers}");
            }
            assert!(headers.contains(&format!("ETag: \"{digest}\"")));
            eprintln!("{headers}bytes={}", response.len() - end);
            if withhold && ranged {
                eprintln!("withheld upstream range");
                client.get_mut().write_all(b"HTTP/1.1 503 Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").unwrap();
            } else {
                client.get_mut().write_all(&response).unwrap();
            }
        }
        let result = reader.join().unwrap();
        assert!(ranges > 0, "{result:?}");
        if withhold {
            eprintln!("withheld result {result:?}");
            assert_eq!(result.status.code(), Some(1));
            assert_eq!(result.stdout, [] as [u8; 0]);
            assert!(result.stderr.starts_with(b"Error: HTTP 503 for bytes "));
            assert_eq!(ranges, 3);
            return None;
        }
        assert!(result.status.success(), "{result:?}");
        Some(json::record::read_document(&result.stdout).unwrap())
    })
}
