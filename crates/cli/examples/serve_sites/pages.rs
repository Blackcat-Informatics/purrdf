// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exercise split token postings and inverse maps over authorized range reads.

use super::unix::{get, response};
use purrdf_gts::fixture::visible_snapshot_projection;
use purrdf_gts::v2::snapshot::{
    BootstrapRead, DescriptorEffect, DescriptorFinding, DescriptorInspection, DescriptorInvocation,
    DescriptorLimits, DescriptorOutcome, DescriptorQuery, HttpRangeResponse, HttpSnapshot,
    PageFamily, PageFilter, QueryClass, SnapshotBounds, SnapshotProjection, SnapshotRole,
    native::{NativeAnswerGrade, NativePattern, NativeShardSet, QuadOrder, ShardMember},
};
use purrdf_gts::v2::{Line, RdfFold, SegmentWriter, Term};
use purrdf_hash::{hex, sha2::Sha256};
use purrdf_lex::json::{Value, record::read_document};
use std::{
    cell::RefCell,
    fs,
    io::{self, Cursor, Read},
    net::TcpStream,
    num::NonZeroU64,
    os::unix::net::UnixStream,
    path::Path,
};

struct Reply {
    status: u16,
    head: String,
    body: Cursor<Vec<u8>>,
}
impl Read for Reply {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.body.read(dst)
    }
}
impl HttpRangeResponse for Reply {
    fn status(&self) -> u16 {
        self.status
    }
    fn headers(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.head.lines().skip(1).map(|field| {
            let (k, v) = field.split_once(':').unwrap();
            (k.as_bytes(), v.trim().as_bytes())
        })
    }
}

struct Object {
    path: String,
    tag: String,
    extent: u64,
    pin: [u8; 32],
    source: SnapshotProjection,
}
impl Object {
    fn new(record: &Value, source: SnapshotProjection) -> Self {
        let digest = record["gts"].as_str().unwrap();
        assert_eq!(
            record["state"].as_str().unwrap(),
            hex::encode(source.state())
        );
        Self {
            path: format!("/published/{digest}.gts"),
            tag: format!("\"{digest}\""),
            extent: record["length"].as_u64().unwrap(),
            pin: hex::decode_32(record["publication"].as_str().unwrap()).unwrap(),
            source,
        }
    }
    fn fetch(&self, addr: &str, first: u64, last: u64) -> io::Result<Reply> {
        let headers = format!(
            "Range: bytes={first}-{last}\r\nIf-Match: {}\r\nAccept-Encoding: identity\r\n",
            self.tag
        );
        let (head, body) = response(TcpStream::connect(addr)?, "a", &self.path, &headers, 206);
        assert!(head.contains(&format!("ETag: {}", self.tag)));
        assert!(head.contains(&format!(
            "Content-Range: bytes {first}-{last}/{}",
            self.extent
        )));
        assert_eq!(body.len() as u64, last - first + 1);
        eprintln!("{headers}{head}");
        Ok(Reply {
            status: 206,
            head,
            body: Cursor::new(body),
        })
    }
}

fn ranks(items: &[u64]) -> Value {
    Value::Array(items.iter().copied().map(Value::from).collect())
}

fn labels(dir: &Path) -> SnapshotProjection {
    let mut fold = RdfFold::default();
    let [label, string] = [
        purrdf_iri::vocab::rdfs::LABEL,
        purrdf::xsd::datatype::XSD_STRING,
    ]
    .map(|iri| fold.intern_term(Term::Iri(iri.into())).unwrap());
    let yak = fold
        .intern_term(Term::Typed {
            lexical: "Yak".into(),
            datatype: string,
        })
        .unwrap();
    for iri in ["urn:a", "urn:b"] {
        let id = fold.intern_term(Term::Iri(iri.into())).unwrap();
        fold.add_line(Line::Quad([id, label, yak], None)).unwrap();
    }
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&fold).unwrap();
    let state = hex::encode(&writer.add_commit().unwrap());
    let data = writer.into_inner();
    fs::write(dir.join("tokens.bin"), &data).unwrap();
    visible_snapshot_projection(&data, &state)
}

pub(super) fn verify(dir: &Path, addr: &str, mut reload: impl FnMut(Vec<Value>) -> String) {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../gts/tests/golden/snapshot");
    let fixtures = read_document(
        &fs::read(folder.join("../../../../rdf/tests/gts_shard_hosts.json")).unwrap(),
    )
    .unwrap();
    let source = |i: usize| {
        let file = format!("{}.bin", fixtures[i]["source"].as_str().unwrap());
        let path = folder.join(&file);
        let data = fs::read(path).unwrap();
        fs::write(dir.join(&file), &data).unwrap();
        visible_snapshot_projection(&data, fixtures[i]["state"].as_str().unwrap())
    };
    let mut previous = Vec::<String>::new();
    for required in [None, Some(false), Some(true)] {
        let (global, file, parts) = if required.is_some() {
            (
                labels(dir),
                "tokens",
                vec![("tokens", labels(dir), vec![], vec![])],
            )
        } else {
            (
                source(0),
                "source",
                vec![
                    ("left-source", source(2), vec![1, 7, 12, 5], vec![0, 0]),
                    ("right-source", source(1), vec![], vec![0, 1, 1, 0]),
                ],
            )
        };
        let path = |name: &str| dir.join(format!("{name}.bin"));
        let digest =
            |name: &str| Value::from(hex::encode(&Sha256::digest(&fs::read(path(name)).unwrap())));
        let partitions = parts
            .iter()
            .map(|(name, local, upper, map)| {
                Value::object([
                    ("source", Value::from(path(name).to_str().unwrap())),
                    ("source_sha256", digest(name)),
                    ("state", hex::encode(local.state()).into()),
                    ("upper", ranks(upper)),
                    ("blank_map", ranks(map)),
                ])
            })
            .collect();
        let state = hex::encode(global.state());
        let export = Value::object([
            ("authority", Value::from("a.example")),
            ("audience", "public".into()),
            ("variant", "visible".into()),
            ("source", path(file).to_str().unwrap().into()),
            ("source_sha256", digest(file)),
            ("state", state.as_str().into()),
            ("dataset", hex::encode(global.dataset_digest()).into()),
            ("max_bytes", 1_048_576.into()),
            ("required", required.unwrap_or(false).into()),
            (
                "descriptors",
                ranks(if required.is_some() {
                    &[2, 0, 0, 0]
                } else {
                    &[]
                }),
            ),
            (
                "shards",
                Value::object([
                    ("page_records", Value::from(1)),
                    ("partitions", Value::Array(partitions)),
                ]),
            ),
        ]);
        if required.is_none() {
            let mut private = export.clone();
            private["authority"] = "edit.example".into();
            private["audience"] = "editor".into();
            let refusal = reload(vec![private]);
            assert_eq!(
                refusal,
                "site release rejected: shard sets require a public grant"
            );
            eprintln!("{refusal}");
        }
        assert_eq!(reload(vec![export]), "site release active");
        let discovery = format!("/published/{state}.visible.current.json");
        let record = read_document(&get(
            TcpStream::connect(addr).unwrap(),
            "a",
            &discovery,
            "",
            200,
        ))
        .unwrap();
        let root = Object::new(&record, global);
        let pins = record["members"].as_array().unwrap();
        assert_eq!(pins.len(), parts.len());
        let members: Vec<_> = parts
            .into_iter()
            .zip(pins)
            .map(|((_, projection, _, _), pin)| Object::new(pin, projection))
            .collect();
        let paths = || {
            std::iter::once(discovery.as_str()).chain(
                std::iter::once(&root)
                    .chain(&members)
                    .map(|o| o.path.as_str()),
            )
        };
        for path in &previous {
            if !paths().any(|p| p == path) {
                get(
                    TcpStream::connect(addr).unwrap(),
                    "a",
                    path,
                    "Range: bytes=0-3\r\n",
                    404,
                );
            }
        }
        for path in paths() {
            get(TcpStream::connect(addr).unwrap(), "b", path, "", 404);
            get(
                UnixStream::connect(dir.join("editor")).unwrap(),
                "edit",
                path,
                "",
                404,
            );
        }
        query(addr, &root, &members, required);
        previous = paths().map(str::to_owned).collect();
    }
    assert_eq!(reload(Vec::new()), "site release active");
    for path in &previous {
        get(
            TcpStream::connect(addr).unwrap(),
            "a",
            path,
            "Range: bytes=0-3\r\n",
            404,
        );
    }
}

fn query(addr: &str, root: &Object, members: &[Object], required: Option<bool>) {
    let requests = RefCell::new(Vec::new());
    let cold = |deny| {
        let requests = &requests;
        HttpSnapshot::reader(
            root.extent,
            root.tag.as_bytes(),
            SnapshotBounds {
                blocks: 8192,
                requests: 8192,
                physical: 2_000_000,
                decoded: 2_000_000,
                per_frame: 4096,
                per_encoded_frame: 4096,
                per_request: 4096,
                range_output: 4096,
            },
            move |request| {
                if deny == Some(request.first) {
                    eprintln!(
                        "withheld before fetch bytes={}-{} tag={}",
                        request.first, request.last, root.tag
                    );
                    requests
                        .borrow_mut()
                        .push((request.first, request.last, false));
                    return Ok(Reply {
                        status: 503,
                        head: String::new(),
                        body: Cursor::new(Vec::new()),
                    });
                }
                let reply = root.fetch(addr, request.first, request.last)?;
                let pair = reply
                    .body
                    .get_ref()
                    .windows(9)
                    .any(|w| w == [0x82, 2, 0x83, 3, 0, 0x81, 0x82, 0, 1]);
                requests
                    .borrow_mut()
                    .push((request.first, request.last, pair));
                Ok(reply)
            },
        )
        .unwrap()
    };
    let member = |m: &ShardMember| -> Result<_, purrdf_gts::v2::snapshot::SnapshotError> {
        let object = members.iter().find(|o| o.pin == m.publication).unwrap();
        let (extent, input) =
            HttpSnapshot::bind(object.extent, object.tag.as_bytes(), move |request| {
                object.fetch(addr, request.first, request.last)
            })?;
        Ok(Some((extent, input, &object.source)))
    };
    let ranges = |m: &ShardMember| member(m).map(|result| result.map(|(n, input, _)| (n, input)));
    let mut full = cold(None);
    let catalog = full.open(BootstrapRead::Exact, Some(root.pin)).unwrap();
    let selection = full.select(&catalog, None).unwrap().unwrap();
    let set = NativeShardSet::open(&selection, [77; 32]).unwrap();
    let certified = set
        .reconstruct(&mut full, &root.source, member)
        .unwrap()
        .unwrap();
    let Some(required) = required else {
        let leaves: Vec<_> = requests
            .borrow()
            .iter()
            .filter_map(|&(at, _, pair)| pair.then_some(at))
            .collect();
        let [forward, inverse] = leaves[..] else {
            panic!("expected both blank trees, got {leaves:?}")
        };
        for (rank, rows) in [
            (10, &[[1, 7, 10, 0], [2, 7, 10, 0]][..]),
            (12, &[[1, 7, 12, 5]][..]),
        ] {
            let pattern = NativePattern {
                slots: [None, None, NonZeroU64::new(rank)],
                ..NativePattern::default()
            };
            requests.borrow_mut().clear();
            let exact = set
                .scan(
                    &mut cold(Some(forward)),
                    &certified,
                    pattern,
                    QuadOrder::Ospg,
                    10,
                    ranges,
                )
                .unwrap();
            assert_eq!(exact.grade, NativeAnswerGrade::Exact);
            assert_eq!(exact.rows, rows);
            assert!(!requests.borrow().iter().any(|r| r.0 == forward));
            let partial = set
                .scan(
                    &mut cold(Some(inverse)),
                    &certified,
                    pattern,
                    QuadOrder::Ospg,
                    10,
                    ranges,
                )
                .unwrap();
            assert_eq!(partial.grade, NativeAnswerGrade::Incomplete);
            assert_eq!(partial.rows, &rows[..rows.len() - 1]);
            assert_eq!(partial.missing.len(), 1);
            let missing = partial.missing[0].block.unwrap();
            assert_eq!(missing.start, inverse);
            cold(None).read_block(missing, SnapshotRole::Block).unwrap();
            eprintln!(
                "inverse rank={rank} withheld={missing:?} rows={:?}",
                partial.rows
            );
        }
        return;
    };
    let (_, catalog) = selection.descriptor_catalog().unwrap();
    let core = set
        .scan(
            &mut cold(Some(catalog.start)),
            &certified,
            NativePattern::default(),
            QuadOrder::Spog,
            10,
            ranges,
        )
        .unwrap();
    assert_eq!(core.grade, NativeAnswerGrade::Exact);
    assert_eq!(core.rows.len(), 2);
    assert!(
        requests
            .borrow()
            .iter()
            .all(|&(first, last, _)| last < catalog.start
                || first >= catalog.start + catalog.encoded)
    );
    eprintln!("core and reconstruction skipped catalog {catalog:?}");
    let proof = selection
        .certify_pages(&mut full, &root.source, PageFamily::Tokens)
        .unwrap()
        .unwrap();
    let entries = [proof.entry()];
    let block = entries[0].descriptor.read_payload(&mut full).unwrap();
    requests.borrow_mut().clear();
    let results = proof
        .scan(&mut cold(None), &block, PageFilter::Token("yak"), 2)
        .unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(requests.borrow().len(), 3);
    let (first, last, _) = requests.borrow()[2];
    let invocation = if required {
        DescriptorInvocation::Required {
            limits: DescriptorLimits {
                primaries: 6,
                matches: 1,
            },
            certificate: None,
        }
    } else {
        DescriptorInvocation::Accelerator(&entries)
    };
    for mode in [DescriptorInvocation::CoreOnly, invocation] {
        requests.borrow_mut().clear();
        let mut effects = Vec::new();
        let decision = selection
            .judge_descriptors(
                &mut cold(Some(first)),
                &core,
                DescriptorQuery {
                    class: QueryClass::Text,
                    audience: 1,
                    invocation: mode,
                },
                |reader, _, root_block| {
                    proof.scan(reader, root_block, PageFilter::Token("yak"), 2)?;
                    Ok(DescriptorInspection::Candidates(proof.scope()))
                },
                |_, effect| effects.push(effect),
            )
            .unwrap();
        if matches!(mode, DescriptorInvocation::CoreOnly) {
            assert!(requests.borrow().is_empty());
            assert_eq!(effects, [] as [DescriptorEffect; 0]);
            assert_eq!(decision.outcome, DescriptorOutcome::Exact);
            eprintln!("core only, no catalog requests");
        } else {
            let [DescriptorEffect::Finding(DescriptorFinding::Withheld(at))] = effects.as_slice()
            else {
                panic!("expected missing posting leaf, got {effects:?}")
            };
            assert_eq!((at.start, at.encoded), (first, last - first + 1));
            cold(None).read_block(*at, SnapshotRole::Block).unwrap();
            assert_eq!(
                decision.outcome,
                if required {
                    DescriptorOutcome::Incomplete
                } else {
                    DescriptorOutcome::Exact
                }
            );
            eprintln!(
                "required={required} withheld={at:?} outcome={:?} core={:?}",
                decision.outcome, core.rows
            );
        }
    }
}
