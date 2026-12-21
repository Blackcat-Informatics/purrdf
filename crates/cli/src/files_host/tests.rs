// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exercise real Linux directory handles and both orientations of replacement.

use super::{
    ALGORITHM, Custody, DirectoryId, ExchangePlan, Extraction, File, LinuxExchange, Outcome, id,
    inspect, io, walk,
};
use purrdf_core::collections::{ListVocab, build_rdf_list};
use purrdf_gts::v2::{
    Binding, FilesBlob, Line, RdfFold, ReadLimits, ReferenceFold, Referent, ResolvedLeaf, Term,
    TypedValue, ValueName, append_files_segment,
    extraction::{Archive, Mapping},
    publication::{Orientation, Publication, RecoveryGrant, ReplacementGrant},
};
use purrdf_iri::vocab::rdf;
use std::{
    borrow::Cow,
    cell::Cell,
    fs,
    io::{Read as _, Write as _},
};

fn archive(data: &[u8]) -> Vec<u8> {
    let mut fold = RdfFold::default();
    let iri =
        |fold: &mut RdfFold, name: &str| fold.intern_term(Term::Iri(Cow::Borrowed(name))).unwrap();
    let vocabulary = |fold: &mut RdfFold, local: &str| {
        iri(fold, &format!("https://w3id.org/gts/pf/files#{local}"))
    };
    let property =
        |fold: &mut RdfFold, s, p, o| fold.add_line(Line::Quad([s, p, o], None)).unwrap();
    let entry = vocabulary(&mut fold, "Entry");
    let kind = vocabulary(&mut fold, "kind");
    let path = vocabulary(&mut fold, "path");
    let rdf_type = iri(&mut fold, rdf::TYPE);
    let lists = ListVocab {
        first: iri(&mut fold, rdf::FIRST),
        rest: iri(&mut fold, rdf::REST),
        nil: iri(&mut fold, rdf::NIL),
    };
    let source = iri(&mut fold, "https://example.org/state.gts");
    for (name, role) in [
        ("docs", "Directory"),
        ("state.gts", "RegularFile"),
        ("alias", "HardLink"),
        ("current", "SymbolicLink"),
    ] {
        let subject = iri(&mut fold, &format!("https://example.org/{name}"));
        let class = vocabulary(&mut fold, role);
        property(&mut fold, subject, rdf_type, entry);
        property(&mut fold, subject, kind, class);
        if matches!(role, "RegularFile" | "HardLink") {
            let modified = vocabulary(&mut fold, "modified");
            let time = fold
                .intern_literal_value(TypedValue::Time {
                    seconds: 42,
                    nanoseconds: 123_456_789,
                })
                .unwrap();
            property(&mut fold, subject, modified, time);
        }
        if role != "SymbolicLink" {
            let permission = vocabulary(&mut fold, "permission");
            for part in ["OwnerRead", "OwnerWrite", "OwnerExecute"]
                .into_iter()
                .take(if role == "Directory" { 3 } else { 2 })
            {
                let value = vocabulary(&mut fold, part);
                property(&mut fold, subject, permission, value);
            }
        }
        let mut members = Vec::new();
        let mut cells = Vec::new();
        for part in ["docs", name]
            .into_iter()
            .take(if name == "docs" { 1 } else { 2 })
        {
            let label = format!("{name}-{part}");
            let cell = fold
                .intern_term(Term::Blank {
                    segment: 0,
                    label: Cow::Borrowed(label.as_bytes()),
                })
                .unwrap();
            let value = fold
                .intern_literal_value(TypedValue::Octets(part.as_bytes()))
                .unwrap();
            cells.push(cell);
            members.push(value);
        }
        let head = build_rdf_list(
            members,
            &lists,
            |index| cells[index],
            |s, p, o| {
                property(&mut fold, s, p, o);
            },
        );
        property(&mut fold, subject, path, head);
        if role == "HardLink" {
            let key = vocabulary(&mut fold, "hardLinkOf");
            property(&mut fold, subject, key, source);
        } else if role == "SymbolicLink" {
            let key = vocabulary(&mut fold, "linkTarget");
            let value = fold
                .intern_literal_value(TypedValue::Octets(b"state.gts"))
                .unwrap();
            property(&mut fold, subject, key, value);
        }
    }
    let mut refs = ReferenceFold::default();
    refs.bindings.push(Binding {
        term: ResolvedLeaf::Named(source),
        referent: Referent::Blob(ValueName::of(data).digest),
    });
    let mut bytes = Vec::new();
    append_files_segment(
        &mut bytes,
        &fold,
        &refs,
        &[FilesBlob {
            bytes: data,
            media_type: None,
        }],
        ReadLimits::default(),
    )
    .unwrap();
    bytes
}

#[derive(Debug)]
struct Private<'a> {
    parent: DirectoryId,
    journal: &'a std::path::Path,
    lost: Cell<Option<DirectoryId>>,
    supported: bool,
    race: Cell<Option<&'a str>>,
}

impl Custody for Private<'_> {
    fn support(&self, _: &File, _: bool) -> io::Result<()> {
        if self.supported {
            Ok(())
        } else {
            Err(io::ErrorKind::Unsupported.into())
        }
    }
    fn check(&self, parent: &File) -> io::Result<()> {
        assert_eq!(id(parent)?, self.parent);
        if let Some(staging) = self.race.get()
            && walk::directory(parent, staging).is_ok()
        {
            self.race.set(None);
            super::construct::mkdir(parent, "competing")?;
        }
        if let Some(pin) = self.lost.get()
            && id(&walk::directory(parent, "destination")?)? == pin
        {
            self.lost.set(None);
            return Err(io::Error::other("exchange acknowledgement lost"));
        }
        Ok(())
    }
    fn journal(&mut self, plan: ExchangePlan<'_>, reopening: bool) -> io::Result<()> {
        let expected = format!("{plan:?}");
        if reopening {
            let mut bytes = String::new();
            File::open(self.journal)?.read_to_string(&mut bytes)?;
            assert_eq!(bytes, expected);
        } else {
            let mut record = File::create_new(self.journal)?;
            record.write_all(expected.as_bytes())?;
            record.sync_all()?;
            File::open(self.journal.parent().unwrap())?.sync_all()?;
            self.lost.set(Some(plan.planned.root));
        }
        Ok(())
    }
}

fn handoff(old: &[u8], new: &[u8]) {
    let before = archive(old);
    let after = archive(new);
    let before = Archive::read(&before, ReadLimits::default()).unwrap();
    let after = Archive::read(&after, ReadLimits::default()).unwrap();
    assert!(before.plan(Mapping::Exact, &[], false).is_err());
    assert!(before.plan(Mapping::Reversible, &[], true).is_err());
    let before = before.plan(Mapping::Exact, &[], true).unwrap();
    let after = after.plan(Mapping::Exact, &[], true).unwrap();
    let destination = "destination";
    let initial = Extraction::new(&before, destination).unwrap();
    let request = Extraction::new(&after, destination).unwrap();
    let temp = purrdf_testkit::TempDir::for_unit_test().unwrap();
    let journal = temp.path().join("recovery");
    let open = || File::open(temp.path()).unwrap();
    let parent = id(&open()).unwrap();
    let lease = |supported| Private {
        parent,
        journal: &journal,
        lost: Cell::new(None),
        supported,
        race: Cell::new(None),
    };
    let denied = initial.run(open(), lease(false), None).unwrap_err();
    assert!(!denied.staged);
    assert_eq!(denied.cause.kind(), io::ErrorKind::Unsupported);
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    let contested = Extraction::new(&before, "competing").unwrap();
    let contender = lease(true);
    contender.race.set(Some(contested.staging()));
    let race = contested.run(open(), contender, None).unwrap_err();
    assert!(race.staged);
    assert_eq!(race.cause.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read_dir(temp.path().join("competing")).unwrap().count(),
        0
    );
    let Outcome::Fresh {
        destination: original,
        ..
    } = initial.run(open(), lease(true), None).unwrap()
    else {
        panic!("fresh tree")
    };
    assert_eq!(original.digest, before.digest());
    assert_ne!(original.digest, after.digest());
    let denied = request.run(open(), lease(true), None).unwrap_err();
    assert!(!denied.staged);
    assert_eq!(denied.cause.kind(), io::ErrorKind::AlreadyExists);
    let grant = ReplacementGrant {
        parent,
        destination,
        algorithm: ALGORITHM,
        original,
    };
    let mut stale = grant;
    stale.original.digest[0] ^= 1;
    let denied = request.run(open(), lease(true), Some(stale)).unwrap_err();
    assert!(!denied.staged);
    assert_eq!(denied.cause.kind(), io::ErrorKind::InvalidData);
    assert!(!journal.try_exists().unwrap());
    assert!(!temp.path().join(request.staging()).try_exists().unwrap());
    assert_eq!(
        inspect(&open(), destination, &lease(true)).unwrap(),
        original
    );
    let Outcome::Replacement(plan, Publication::Indeterminate(pending)) =
        request.run(open(), lease(true), Some(grant)).unwrap()
    else {
        panic!("lost reply must withhold success")
    };
    assert_eq!(pending.plan(), plan);
    assert!(pending.evidence().after.is_none());
    assert_eq!(
        inspect(&open(), request.staging(), &lease(true)).unwrap(),
        original
    );
    let grant_new = RecoveryGrant {
        plan,
        orientation: Orientation::Replaced,
    };
    let Publication::Indeterminate(pending) = pending.recover(Some(grant_new), None) else {
        panic!("replacement grant required")
    };
    drop(pending);
    // Reopen after interruption. No write or cleanup is authorized by recovery.
    let pending = LinuxExchange::resume(open(), lease(true), plan);
    let wrong = RecoveryGrant {
        plan,
        orientation: Orientation::Original,
    };
    let Publication::Indeterminate(pending) = pending.recover(Some(wrong), Some(grant)) else {
        panic!("wrong orientation")
    };
    let Publication::Published(host, evidence) = pending.recover(Some(grant_new), Some(grant))
    else {
        panic!("both trees must verify")
    };
    let (parent_handle, displaced, published, _) = host.into_parts();
    assert_eq!(id(&parent_handle).unwrap(), parent);
    assert_eq!(id(&displaced.unwrap()).unwrap(), original.root);
    assert_eq!(id(&published.unwrap()).unwrap(), plan.planned.root);
    let observed = evidence.recovery.unwrap().unwrap();
    assert_eq!(
        observed.destination.unwrap().digest.unwrap(),
        after.digest()
    );
    assert_eq!(observed.staging.unwrap().digest.unwrap(), original.digest);
    assert_eq!(
        inspect(&open(), request.staging(), &lease(true)).unwrap(),
        original
    );
    let docs = temp.path().join(destination).join("docs");
    assert_eq!(fs::read(docs.join("alias")).unwrap(), new);
    assert_eq!(
        fs::read_link(docs.join("current")).unwrap().as_os_str(),
        "state.gts"
    );
    assert_eq!(
        fs::read(temp.path().join(request.staging()).join("docs/state.gts")).unwrap(),
        old
    );
    let directory = File::open(&docs).unwrap();
    let modified = directory.metadata().unwrap().modified().unwrap();
    File::create_new(docs.join("extra")).unwrap();
    directory.set_modified(modified).unwrap();
    assert_eq!(directory.metadata().unwrap().modified().unwrap(), modified);
    assert_ne!(
        inspect(&open(), destination, &lease(true)).unwrap().digest,
        after.digest()
    );
    // Inspection pins the old tree without resolving its symbolic links.
    let outside = temp.path().join("outside");
    std::os::unix::fs::symlink("../../outside", docs.join("outward")).unwrap();
    let pin = inspect(&open(), destination, &lease(true)).unwrap();
    fs::write(outside, b"outside the displaced tree").unwrap();
    assert_eq!(inspect(&open(), destination, &lease(true)).unwrap(), pin);
}

#[test]
fn interrupted_replacement_retains_the_displaced_tree_until_authorized_recovery() {
    handoff(b"source", b"successor");
}

#[test]
#[ignore = "requires the frozen P12 handoff pair as opaque file contents"]
fn interrupted_opaque_handoff() {
    use purrdf_hash::{hex, sha2::Sha256};
    let dir =
        std::path::PathBuf::from(std::env::var_os("PURRDF_GTS_QUALIFICATION_VECTORS").unwrap())
            .join("P12/working-state-handoff");
    let load = |file: &str, digest: &str| {
        let bytes = fs::read(dir.join(file)).unwrap();
        assert_eq!(hex::encode(&Sha256::digest(&bytes)), digest);
        bytes
    };
    let old = load(
        "source.gts",
        "bc00248a0a298359194f92a0dd04587745707a7dc34072101aa9f458697cc5a4",
    );
    let new = load(
        "successor.gts",
        "5281350631311f0ce2a85d7cd4d4137e3e461d9b8a6466e051b2ea086380d405",
    );
    handoff(&old, &new);
}
