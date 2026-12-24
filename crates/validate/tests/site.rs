// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A Files release built and signed in memory, with independent site grants.

use purrdf_gts::{
    cose::SigningKeyRef,
    fixture::{fixed_composite_key, visible_snapshot_projection},
    v2::{
        Binding, CompositeSigning, FilesBlob, HeldKey, Line, RdfFold, ReadLimits, ReferenceFold,
        Referent, ResolvedLeaf, Term, TermId, TypedValue, ValueName,
        append_cosigned_commit_with_mode, append_files_segment, snapshot::HttpRead,
    },
};
use purrdf_hash::{hex, sha2::Sha256};
use purrdf_iri::vocab::rdf;
use purrdf_validate::site::{Asset, Mount, Pin, Policy, Publication, Refusal, Release, Vocabulary};

const FILES: &str = "https://w3id.org/gts/pf/files#";

#[derive(Default)]
struct Tree {
    fold: RdfFold,
    refs: ReferenceFold,
}

impl Tree {
    fn iri(&mut self, iri: &str) -> TermId {
        self.fold.intern_term(Term::Iri(iri.into())).unwrap()
    }
    fn triple(&mut self, s: TermId, p: &str, o: TermId) {
        let id = self.iri(p);
        self.fold.add_line(Line::Quad([s, id, o], None)).unwrap();
    }
    fn link(&mut self, s: TermId, p: &str, name: &str) {
        let o = self.iri(name);
        self.triple(s, p, o);
    }
    fn string(&mut self, s: TermId, p: &str, text: &str) {
        let datatype = self.iri(purrdf_xsd::datatype::XSD_STRING);
        let o = self
            .fold
            .intern_term(Term::Typed {
                lexical: text.into(),
                datatype,
            })
            .unwrap();
        self.triple(s, p, o);
    }
    fn entry(&mut self, name: &str, kind: &str, path: &[&str]) {
        let id = self.iri(name);
        self.link(id, rdf::TYPE, &format!("{FILES}Entry"));
        self.link(id, &format!("{FILES}kind"), &format!("{FILES}{kind}"));
        let mut tail = self.iri(rdf::NIL);
        for (i, component) in path.iter().enumerate().rev() {
            let cell = self
                .fold
                .intern_term(Term::Blank {
                    segment: 0,
                    label: format!("{name}-{i}").into_bytes().into(),
                })
                .unwrap();
            let part = self
                .fold
                .intern_literal_value(TypedValue::Octets(component.as_bytes()))
                .unwrap();
            self.triple(cell, rdf::FIRST, part);
            self.triple(cell, rdf::REST, tail);
            tail = cell;
        }
        self.triple(id, &format!("{FILES}path"), tail);
    }
    fn pin(&mut self, name: &str, media: &str, body: &[u8]) -> Pin {
        let id = self.iri(name);
        self.string(id, "urn:media", media);
        let value = ValueName::of(body);
        for (p, field) in [
            ("urn:algorithm", TypedValue::Unsigned(1)),
            ("urn:digest", TypedValue::Octets(&value.digest)),
            ("urn:length", TypedValue::Unsigned(value.length)),
        ] {
            let obj = self.fold.intern_literal_value(field).unwrap();
            self.triple(id, p, obj);
        }
        self.refs.bindings.push(Binding {
            term: ResolvedLeaf::Named(id),
            referent: Referent::Blob(value.digest),
        });
        Pin {
            iri: name.into(),
            media: media.into(),
            name: value,
        }
    }
}

fn sites(second_origin: &str) -> (Tree, Vec<Mount>, Pin) {
    let mut tree = Tree::default();
    let release = tree.iri("urn:release");
    let client = tree.pin("urn:client", "application/octet-stream", b"static");
    let mut mounts = Vec::new();
    for (origin, body) in [("a", b"A"), ("b", b"B")] {
        let iri = format!("urn:mount:{origin}");
        let root = format!("urn:root:{origin}");
        let entry = format!("urn:file:{origin}");
        tree.entry(&root, "Directory", &[origin]);
        tree.entry(&entry, "RegularFile", &[origin, "index.html"]);
        let mount = tree.iri(&iri);
        tree.triple(release, "urn:mount", mount);
        tree.string(
            mount,
            "urn:origin",
            if origin == "b" { second_origin } else { origin },
        );
        tree.string(mount, "urn:request", "public");
        tree.link(mount, "urn:root", &root);
        tree.link(mount, "urn:entry", &entry);
        tree.link(mount, "urn:file", &entry);
        tree.link(mount, "urn:client", &client.iri);
        let pin = tree.pin(&entry, "text/html", body);
        mounts.push(Mount {
            iri,
            root,
            entry,
            origin: origin.into(),
            request: "public".into(),
            authority: Some(format!("{origin}.example")),
            default_document: origin == "a",
            static_only: true,
            client: Pin {
                iri: client.iri.clone(),
                name: client.name,
                media: client.media.clone(),
            },
            files: vec![Asset {
                leaf: "index.html".into(),
                pin,
            }],
        });
    }
    (tree, mounts, client)
}

#[test]
fn signed_origins_require_every_grant_before_publication() {
    let (mut tree, mounts, client) = sites("b");
    let limits = ReadLimits::default();
    let blobs = [b"A".as_slice(), b"B", b"static"].map(|bytes| FilesBlob {
        bytes,
        media_type: None,
    });
    let signing = fixed_composite_key(29);
    let signed = |tree: &Tree| {
        let mut file = Vec::new();
        append_files_segment(&mut file, &tree.fold, &tree.refs, &blobs, limits).unwrap();
        let commit = append_cosigned_commit_with_mode(
            &mut file,
            &[SigningKeyRef::Composite(&signing)],
            CompositeSigning::Deterministic,
        )
        .unwrap();
        (file, commit)
    };
    let (file, commit) = signed(&tree);
    let key = signing.verifying_key().to_bytes();
    let publisher = HeldKey::composite(&key);
    let vocabulary = Vocabulary {
        mount: "urn:mount".into(),
        origin: "urn:origin".into(),
        request: "urn:request".into(),
        root: "urn:root".into(),
        entry: "urn:entry".into(),
        file: "urn:file".into(),
        client: "urn:client".into(),
        media: "urn:media".into(),
        algorithm: "urn:algorithm".into(),
        digest: "urn:digest".into(),
        length: "urn:length".into(),
    };
    let mut policy = Policy {
        release: "urn:release".into(),
        publisher: publisher.key_id,
        commit,
        sha256: Sha256::digest(&file),
        max_archive: file.len(),
        max_staged: 8,
        mounts,
        vocabulary,
    };
    let shapes=purrdf_shapes::engine::parse_shapes(r"@prefix sh: <http://www.w3.org/ns/shacl#> .
      <urn:shape> a sh:NodeShape; sh:targetNode <urn:release>; sh:property [sh:path <urn:mount>; sh:minCount 2].",None).unwrap();
    let admit = |policy: &Policy| Release::admit(&file, policy, &shapes, publisher, None, limits);
    let active = admit(&policy).unwrap();
    let get = |host, path, role| {
        active
            .plan(host, path, role, HttpRead::default(), None, 1)
            .map(|response| response.reply.body)
    };
    assert_eq!(get("a.example", "/", "public"), Some(b"A".as_slice()));
    assert_eq!(get("b.example", "/", "public"), None);
    assert_eq!(
        get("b.example", "/index.html", "public"),
        Some(b"B".as_slice())
    );
    assert_eq!(get("a.example", "/index.html", "admin"), None);
    assert_eq!(get("a.example", "/../index.html", "public"), None);
    policy.max_staged -= 1;
    assert!(matches!(
        admit(&policy),
        Err(Refusal::PayloadLimit {
            attempted: 8,
            limit: 7
        })
    ));
    policy.max_staged += 1;
    policy.mounts[1].authority = Some("a.example".into());
    assert!(matches!(admit(&policy), Err(Refusal::Conflict)));
    for host in ["site.xn--x", "Site.xn--p1ai", "127.0.0.1", "a.example."] {
        policy.mounts[1].authority = Some(host.into());
        assert!(matches!(admit(&policy), Err(Refusal::Path)), "{host}");
    }
    policy.mounts[1].authority = Some("site.xn--p1ai".into());
    assert!(
        admit(&policy)
            .unwrap()
            .plan(
                "site.xn--p1ai",
                "/index.html",
                "public",
                HttpRead::default(),
                None,
                1
            )
            .is_some()
    );
    policy.mounts[1].authority = Some("b.example".into());
    policy.mounts[1].static_only = false;
    assert!(matches!(admit(&policy), Err(Refusal::Conflict)));
    policy.mounts[1].static_only = true;
    policy.mounts[1].files[0].pin.name.length += 1;
    assert!(matches!(
        admit(&policy),
        Err(Refusal::Length {
            expected: 2,
            observed: 1
        })
    ));
    policy.mounts[1].files[0].pin.name.length -= 1;
    policy.max_archive = file.len() - 1;
    assert!(
        matches!(admit(&policy),Err(Refusal::ArchiveLimit{attempted,limit}) if attempted==file.len() && limit==file.len()-1)
    );
    policy.max_archive = file.len();
    policy.sha256 = Sha256::digest(&[]);
    assert!(
        matches!(Release::admit(&[],&policy,&shapes,publisher,None,limits), Err(Refusal::Unopened(details)) if details.finding==purrdf_gts::v2::FileFinding::EmptyInput)
    );
    policy.sha256 = Sha256::digest(&file);
    verify_public_partition(|| admit(&policy).unwrap());
    let mut changed = |tree: &Tree| {
        let (file, commit) = signed(tree);
        policy.commit = commit;
        policy.sha256 = Sha256::digest(&file);
        policy.max_archive = file.len();
        Release::admit(&file, &policy, &shapes, publisher, None, limits)
    };
    assert!(matches!(
        changed(&sites("a").0),
        Err(Refusal::ConflictingMount { first, second, origin })
            if origin == "a" && [first.as_str(), second.as_str()].contains(&"urn:mount:a")
                && [first.as_str(), second.as_str()].contains(&"urn:mount:b")
    ));
    let client_binding = tree.refs.bindings.remove(0);
    assert!(matches!(changed(&tree), Err(Refusal::MissingBinding)));
    tree.refs.bindings.push(client_binding);
    let client_term = tree.iri(&client.iri);
    tree.refs
        .add_suppression(purrdf_gts::v2::Suppression::Binding(Binding {
            term: ResolvedLeaf::Named(client_term),
            referent: Referent::Blob(client.name.digest),
        }))
        .unwrap();
    assert!(matches!(changed(&tree), Err(Refusal::HiddenBinding)));
    assert_eq!(
        get("a.example", "/index.html", "public"),
        Some(b"A".as_slice())
    );
    verify_standalone(active);
}

const STATE: &str = "e1ee70b3e4998803c4da4c160166ea2863247382c3044283822de594ccd494a5";
fn publication() -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../gts/tests/golden/snapshot/publication.bin"),
    )
    .unwrap()
}

fn verify_public_partition(admit: impl Fn() -> Release) {
    use purrdf_gts::v2::snapshot::{SnapshotError, native::ShardBound};
    use purrdf_validate::site::{Partition, ShardLayout};
    let file = publication();
    let source = &file[..386];
    let state = STATE;
    let projection = visible_snapshot_projection(source, state);
    let mut writer = purrdf_gts::v2::SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&RdfFold::default()).unwrap();
    let empty_state = hex::encode(&writer.add_commit().unwrap());
    let empty_bytes = writer.into_inner();
    let empty = || visible_snapshot_projection(&empty_bytes, &empty_state);
    let publish = |release: Release, upper, max_bytes| {
        release.publish(Publication {
            authority: "a.example",
            audience: "public",
            projection: &projection,
            dataset: *projection.dataset_digest(),
            descriptors: &[],
            shards: Some(ShardLayout {
                page_records: 1,
                partitions: vec![
                    Partition {
                        projection: empty(),
                        upper: ShardBound::Key([1, 1, 1, 0]),
                        blank_map: vec![],
                    },
                    Partition {
                        projection: empty(),
                        upper: ShardBound::Key([1, 1, 2, 0]),
                        blank_map: vec![],
                    },
                    Partition {
                        projection: visible_snapshot_projection(source, state),
                        upper,
                        blank_map: vec![],
                    },
                ],
            }),
            max_bytes,
            rete: None,
        })
    };
    assert!(matches!(
        publish(admit(), ShardBound::Key([1, 1, 3, 0]), 1 << 20),
        Err(Refusal::Publication(
            SnapshotError::Selector | SnapshotError::Structure
        ))
    ));
    let (release, _) = publish(admit(), ShardBound::End, 1 << 20).unwrap();
    let current = format!("/published/{state}.visible.current.json");
    let discovery = release
        .plan(
            "a.example",
            &current,
            "public",
            HttpRead::default(),
            None,
            4096,
        )
        .unwrap()
        .reply;
    let record = purrdf_lex::json::record::read_document(discovery.body).unwrap();
    let members = record["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    let member = &members[1];
    let exact = discovery.body.len()
        + std::iter::once(&record)
            .chain(members)
            .map(|object| usize::try_from(object["length"].as_u64().unwrap()).unwrap())
            .sum::<usize>();
    // A pre-existing approved route still counts once in this export.
    let shared = || {
        let empty = empty();
        let (ready, pins) = admit()
            .publish(Publication {
                authority: "a.example",
                audience: "public",
                projection: &empty,
                dataset: *empty.dataset_digest(),
                descriptors: &[],
                shards: None,
                max_bytes: 1 << 20,
                rete: None,
            })
            .unwrap();
        assert_eq!(members[0]["gts"].as_str().unwrap(), hex::encode(&pins.gts));
        ready
    };
    assert!(
        matches!(publish(shared(),ShardBound::End,exact-1),Err(Refusal::PayloadLimit{attempted,limit}) if attempted==exact as u128 && limit==exact-1)
    );
    let (again, _) = publish(shared(), ShardBound::End, exact).unwrap();
    assert!(matches!(
        publish(again, ShardBound::End, exact),
        Err(Refusal::Conflict)
    ));
    let path = format!("/published/{}.gts", member["gts"].as_str().unwrap());
    let bytes = release
        .plan(
            "a.example",
            &path,
            "public",
            HttpRead::default(),
            None,
            1 << 20,
        )
        .unwrap()
        .reply;
    assert_eq!(Some(bytes.body.len() as u64), member["length"].as_u64());
    assert!(
        release
            .plan(
                "b.example",
                &path,
                "public",
                HttpRead::default(),
                None,
                1 << 20
            )
            .is_none()
    );
}

fn verify_standalone(active: Release) {
    let file = publication();
    let (source, standalone) = file.split_at(386);
    let state = STATE;
    let projection = visible_snapshot_projection(source, state);
    let (published, pins) = active
        .publish(Publication {
            authority: "a.example",
            audience: "public",
            projection: &projection,
            dataset: *projection.dataset_digest(),
            descriptors: &[],
            shards: None,
            max_bytes: 4096,
            rete: None,
        })
        .unwrap();
    let path = format!("/published/{}.gts", hex::Lower(&pins.gts));
    let current = format!("/published/{state}.visible.current.json");
    for target in [&path, &current] {
        for (host, role) in [("a.example", "editor"), ("b.example", "public")] {
            assert!(
                published
                    .plan(host, target, role, HttpRead::default(), Some("*"), 4096)
                    .is_none()
            );
        }
    }
    let discovery = published
        .plan(
            "a.example",
            &current,
            "public",
            HttpRead::default(),
            None,
            4096,
        )
        .unwrap()
        .reply;
    let record = purrdf_lex::json::record::read_document(discovery.body).unwrap();
    assert_eq!(record["gts"].as_str().unwrap(), hex::encode(&pins.gts));
    assert_eq!(
        record["publication"].as_str().unwrap(),
        hex::encode(&pins.publication)
    );
    let authorized = |read| {
        published
            .plan("a.example", &path, "public", read, None, 4096)
            .unwrap()
            .reply
    };
    let response = authorized(HttpRead::default());
    assert_eq!(response.body, standalone);
    let slice = authorized(HttpRead {
        range: Some("bytes=0-9"),
        if_match: response.etag,
        ..HttpRead::default()
    });
    assert_eq!(slice.status, 206);
    assert_eq!(slice.body, &standalone[..10]);
}
