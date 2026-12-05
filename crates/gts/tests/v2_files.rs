// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The Files writer publishes only canonical folds and valid archive changes.

use std::borrow::Cow;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::{
    Binding, CanonicalForm, CompactionOutcome, FileEnd, FilePermission, FilesAppendError,
    FilesBlob, FilesCheck, FilesWriteProblem, Header, Item, Line, OrderedContent, Profile,
    ProfileCheck, RdfFold, RdfGraph, ReadFailure, ReadGraph, ReadLabellingLimits, ReadLimits,
    ReferenceFold, Referent, ResolvedLeaf, SegmentWriteError, SegmentWriter, Suppression, Term,
    TermId, TypedValue, ValueName, append_files_segment, compact, rdf_segment_bytes,
    read_with_limits,
};
use purrdf_iri::vocab::rdf;

const NS: &str = "https://w3id.org/gts/pf/files#";
const SOURCE: &str = "https://example.org/file/source";
const FALLBACK: &str = "https://example.org/file/fallback";
const ALIAS: &str = "https://example.org/file/alias";
const REPLACEMENT: &str = "https://example.org/file/replacement";
const BYTES: &[u8] = b"file bytes";

fn iri(fold: &mut RdfFold, name: &str) -> TermId {
    fold.intern_term(Term::Iri(Cow::Borrowed(name))).unwrap()
}

fn vocabulary(fold: &mut RdfFold, local: &str) -> TermId {
    iri(fold, &format!("{NS}{local}"))
}

fn blank(fold: &mut RdfFold, label: &[u8]) -> TermId {
    fold.intern_term(Term::Blank {
        segment: 0,
        label: Cow::Borrowed(label),
    })
    .unwrap()
}

fn mark_entry(fold: &mut RdfFold, name: &str, kind: &str) -> TermId {
    let term = iri(fold, name);
    let entry = vocabulary(fold, "Entry");
    let rdf_type = iri(fold, rdf::TYPE);
    fold.add_line(Line::Quad([term, rdf_type, entry], None))
        .unwrap();
    let property = vocabulary(fold, "kind");
    let kind = vocabulary(fold, kind);
    fold.add_line(Line::Quad([term, property, kind], None))
        .unwrap();
    term
}

fn property(fold: &mut RdfFold, term: TermId, name: &str, object: TermId) {
    let predicate = vocabulary(fold, name);
    fold.add_line(Line::Quad([term, predicate, object], None))
        .unwrap();
}

fn entry(fold: &mut RdfFold, name: &str, component: &[u8], kind: &str) -> TermId {
    let term = mark_entry(fold, name, kind);
    let nil = iri(fold, rdf::NIL);
    if component.is_empty() {
        property(fold, term, "path", nil);
    } else {
        let cell = blank(fold, component);
        property(fold, term, "path", cell);
        let first = iri(fold, rdf::FIRST);
        let rest = iri(fold, rdf::REST);
        let component = fold
            .intern_literal_value(TypedValue::Octets(component))
            .unwrap();
        fold.add_line(Line::Quad([cell, first, component], None))
            .unwrap();
        fold.add_line(Line::Quad([cell, rest, nil], None)).unwrap();
    }
    term
}

fn base() -> (Vec<u8>, [u8; 32]) {
    let mut fold = RdfFold::default();
    let target = entry(&mut fold, SOURCE, b"source", "RegularFile");
    let fallback = entry(&mut fold, FALLBACK, b"fallback", "RegularFile");
    let alias = entry(&mut fold, ALIAS, b"alias", "HardLink");
    property(&mut fold, alias, "hardLinkOf", target);
    let record = blank(&mut fold, b"record");
    property(&mut fold, target, "extendedAttribute", record);
    let name = fold
        .intern_literal_value(TypedValue::Octets(b"attribute"))
        .unwrap();
    let value = fold
        .intern_literal_value(TypedValue::Octets(b"value"))
        .unwrap();
    property(&mut fold, record, "attributeName", name);
    property(&mut fold, record, "attributeValue", value);
    let owner = fold.intern_literal_value(TypedValue::Unsigned(17)).unwrap();
    property(&mut fold, target, "ownerId", owner);
    let time = fold
        .intern_literal_value(TypedValue::Time {
            seconds: 0,
            nanoseconds: 25,
        })
        .unwrap();
    property(&mut fold, target, "modified", time);
    let mut references = ReferenceFold::default();
    for term in [target, fallback] {
        references.bindings.push(Binding {
            term: ResolvedLeaf::Named(term),
            referent: Referent::Blob(ValueName::of(BYTES).digest),
        });
    }
    let mut archive = Vec::new();
    let commit = append_files_segment(
        &mut archive,
        &fold,
        &references,
        &[FilesBlob {
            bytes: BYTES,
            media_type: None,
        }],
        ReadLimits::default(),
    )
    .unwrap();
    (archive, commit)
}

fn read(bytes: &[u8]) -> RdfGraph<'_> {
    let mut limits = ReadLimits::default();
    limits.labelling = Some(ReadLabellingLimits::default());
    let ReadGraph::Second(graph) = read_with_limits(bytes, limits).unwrap() else {
        panic!("the fixture uses generation 2");
    };
    graph
}

fn refusal(archive: &mut Vec<u8>, fold: &RdfFold, references: &ReferenceFold) -> FilesWriteProblem {
    let original = archive.clone();
    let error =
        append_files_segment(archive, fold, references, &[], ReadLimits::default()).unwrap_err();
    assert_eq!(
        *archive, original,
        "the failed append must restore the exact prefix"
    );
    let FilesAppendError::Write(SegmentWriteError::Files(problem)) = error else {
        panic!("expected Files authoring error, got {error:?}");
    };
    problem
}

fn record_label(archive: &[u8]) -> Vec<u8> {
    let graph = read(archive);
    let record = graph.rdf.lines().find_map(|line| {
        let Line::Quad([_, p, o], None) = line else { return None; };
        if matches!(graph.rdf.term(p), Some(Term::Iri(iri)) if iri.strip_prefix(NS) == Some("extendedAttribute"))
            && let Some(Term::Blank { label, .. }) = graph.rdf.term(o)
        {
            return Some(label.to_vec());
        }
        None
    });
    record.unwrap()
}

fn refuse_missing_rewrite_and_hidden_replacement(
    archive: &mut Vec<u8>,
    record: impl Fn() -> ResolvedLeaf,
) {
    let mut no_rewrite = RdfFold::default();
    let old_no_rewrite = iri(&mut no_rewrite, SOURCE);
    let mut no_rewrite_refs = ReferenceFold::default();
    no_rewrite_refs
        .add_suppression(Suppression::Term(ResolvedLeaf::Named(old_no_rewrite)))
        .unwrap();
    no_rewrite_refs
        .add_suppression(Suppression::Term(record()))
        .unwrap();
    assert_eq!(
        refusal(archive, &no_rewrite, &no_rewrite_refs),
        FilesWriteProblem::Profile {
            check: FilesCheck::PropertyCardinality,
            count: 1
        }
    );

    let mut reusing_hidden = RdfFold::default();
    mark_entry(&mut reusing_hidden, SOURCE, "Directory");
    let other_old = iri(&mut reusing_hidden, SOURCE);
    let other_alias = iri(&mut reusing_hidden, ALIAS);
    let other_target = iri(&mut reusing_hidden, FALLBACK);
    property(&mut reusing_hidden, other_alias, "hardLinkOf", other_target);
    let mut other_refs = ReferenceFold::default();
    other_refs
        .add_suppression(Suppression::Term(ResolvedLeaf::Named(other_old)))
        .unwrap();
    other_refs
        .add_suppression(Suppression::Term(record()))
        .unwrap();
    assert!(matches!(
        refusal(archive, &reusing_hidden, &other_refs),
        FilesWriteProblem::HiddenAuthoredEntry(_)
    ));
}

#[test]
fn committed_files_append_requires_complete_prefix_and_candidate() {
    let damaged = include_bytes!("fixtures/v2/P4/pack-member-digest.one-failing.bin");
    let prior = read(damaged);
    assert_eq!(prior.end, FileEnd::AtValidCommit);
    assert_eq!(prior.left_out, 0);
    let mut fold = RdfFold::default();
    entry(&mut fold, REPLACEMENT, b"new", "Directory");
    let references = ReferenceFold::default();
    let mut archive = damaged.to_vec();
    assert!(matches!(
        append_files_segment(&mut archive, &fold, &references, &[], ReadLimits::default()),
        Err(FilesAppendError::Read(error)) if matches!(error.failure, ReadFailure::BlobDigest)
    ));
    assert_eq!(archive, damaged);

    let external = ValueName::of(b"bytes deliberately not inline");
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_external_blob(external, None).unwrap();
    writer.add_commit().unwrap();
    let prior = writer.into_inner();
    let mut archive = prior.clone();
    let body = vec![7; (256 << 10) + 1];
    let blobs = [FilesBlob {
        bytes: &body,
        media_type: None,
    }];
    let mut refused = ReadLimits::default();
    refused.second_generation.rebuilt_bytes = 0;
    assert!(matches!(
        append_files_segment(&mut archive, &fold, &references, &blobs, refused),
        Err(FilesAppendError::Read(error))
            if matches!(error.failure, ReadFailure::RebuildCapacity(name) if name == ValueName::of(&body))
    ));
    assert_eq!(archive, prior);

    append_files_segment(
        &mut archive,
        &fold,
        &references,
        &blobs,
        ReadLimits::default(),
    )
    .unwrap();
    assert!(archive.starts_with(&prior));
    let graph = read(&archive);
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    assert!(
        graph
            .external_blobs
            .iter()
            .any(|blob| blob.name == external)
    );
    assert!(
        graph
            .blobs
            .iter()
            .any(|blob| blob.name == ValueName::of(&body))
    );
}

#[test]
fn file_record_references_are_counted_by_predicate() {
    let mut fold = RdfFold::default();
    let a = entry(&mut fold, SOURCE, b"a", "Directory");
    let b = entry(&mut fold, FALLBACK, b"b", "Directory");
    let record = blank(&mut fold, b"dual record");
    let name = fold
        .intern_literal_value(TypedValue::Octets(b"name"))
        .unwrap();
    let value = fold
        .intern_literal_value(TypedValue::Octets(b"value"))
        .unwrap();
    let string = iri(&mut fold, purrdf_xsd::datatype::XSD_STRING);
    let key = fold
        .intern_term(Term::Typed {
            lexical: Cow::Borrowed("key"),
            datatype: string,
        })
        .unwrap();
    property(&mut fold, a, "extendedAttribute", record);
    property(&mut fold, b, "archiveRecord", record);
    property(&mut fold, record, "attributeName", name);
    property(&mut fold, record, "attributeValue", value);
    property(&mut fold, record, "recordKey", key);
    property(&mut fold, record, "recordValue", value);
    let references = ReferenceFold::default();
    let mut accepted = Vec::new();
    append_files_segment(
        &mut accepted,
        &fold,
        &references,
        &[],
        ReadLimits::default(),
    )
    .unwrap();
    assert_eq!(read(&accepted).profile_violations.as_slice(), &[]);

    property(&mut fold, b, "extendedAttribute", record);
    let mut rejected = Vec::new();
    assert!(matches!(
        refusal(&mut rejected, &fold, &references),
        FilesWriteProblem::Profile {
            check: FilesCheck::PropertyDomain,
            count: 1
        }
    ));
}

#[test]
fn a_files_append_retires_entries_records_and_old_hard_link_targets() {
    let (mut archive, first_commit) = base();
    let record_label = record_label(&archive);
    let record = || ResolvedLeaf::blank_pair(first_commit, &record_label).unwrap();

    let mut patch = RdfFold::default();
    let old = iri(&mut patch, SOURCE);
    let mut references = ReferenceFold::default();
    references
        .add_suppression(Suppression::Term(ResolvedLeaf::Named(old)))
        .unwrap();

    let alias = iri(&mut patch, ALIAS);
    let fallback = iri(&mut patch, FALLBACK);
    property(&mut patch, alias, "hardLinkOf", fallback);

    // Hiding only the record's statements yields a valid visible fold, but
    // does not retire the record node required by the authoring contract.
    for (property, octets) in [
        ("attributeName", b"attribute".as_slice()),
        ("attributeValue", b"value"),
    ] {
        let predicate = vocabulary(&mut patch, property);
        let object = patch
            .intern_literal_value(TypedValue::Octets(octets))
            .unwrap();
        references
            .add_suppression(Suppression::Quad(
                [
                    record(),
                    ResolvedLeaf::Named(predicate),
                    ResolvedLeaf::Named(object),
                ],
                None,
            ))
            .unwrap();
    }
    assert!(matches!(
        refusal(&mut archive, &patch, &references),
        FilesWriteProblem::RecordNotHidden(_)
    ));
    references.suppressions.truncate(1);
    references
        .add_suppression(Suppression::Term(record()))
        .unwrap();

    refuse_missing_rewrite_and_hidden_replacement(&mut archive, record);

    entry(&mut patch, REPLACEMENT, b"source", "Directory");
    let original = archive.clone();
    append_files_segment(
        &mut archive,
        &patch,
        &references,
        &[],
        ReadLimits::default(),
    )
    .unwrap();
    assert!(archive.starts_with(&original));
    let graph = read(&archive);
    assert_eq!(graph.profile_violations, []);
    assert_eq!(graph.references.suppressions.len(), 2);
    let ordered = graph.ordered_content().unwrap().unwrap();
    let term_name = |term| match ordered.term(term).unwrap() {
        Term::Iri(name) => name.as_ref(),
        _ => panic!("entries in this fixture use IRIs"),
    };
    let files = ordered.files_entries().unwrap();
    assert_eq!(
        files
            .iter()
            .map(|entry| (term_name(entry.term), entry.path[0]))
            .collect::<Vec<_>>(),
        [
            (ALIAS, b"alias".as_slice()),
            (FALLBACK, b"fallback"),
            (REPLACEMENT, b"source")
        ]
    );
    assert!(graph.rdf.lines().any(|line| matches!(
        line, Line::Quad([subject, predicate, object], None)
        if matches!(graph.rdf.term(subject), Some(Term::Iri(name)) if name == ALIAS)
            && matches!(graph.rdf.term(predicate), Some(Term::Iri(name)) if name.strip_prefix(NS) == Some("hardLinkOf"))
            && term_name(object) == SOURCE
    )));
}

#[test]
fn a_valid_visible_tree_is_not_enough_to_allow_an_in_place_edit() {
    let (mut archive, _) = base();
    let mut patch = RdfFold::default();
    let old = iri(&mut patch, SOURCE);
    let name = patch
        .intern_literal_value(TypedValue::Octets(b"new owner"))
        .unwrap();
    property(&mut patch, old, "ownerName", name);
    assert!(matches!(
        refusal(&mut archive, &patch, &ReferenceFold::default()),
        FilesWriteProblem::ChangedEntry(_)
    ));

    let mut root = RdfFold::default();
    let root_name = "https://example.org/root";
    entry(&mut root, root_name, b"", "Directory");
    let mut archive = Vec::new();
    append_files_segment(
        &mut archive,
        &root,
        &ReferenceFold::default(),
        &[],
        ReadLimits::default(),
    )
    .unwrap();
    let mut suppressions = ReferenceFold::default();
    let mut removal = RdfFold::default();
    for line in root.lines() {
        let Line::Quad(terms, None) = line else {
            panic!("root only has default statements");
        };
        let leaves = terms.map(|id| {
            let Term::Iri(name) = root.term(id).unwrap() else {
                panic!("root uses only IRI terms");
            };
            ResolvedLeaf::Named(iri(&mut removal, name))
        });
        suppressions
            .add_suppression(Suppression::Quad(leaves, None))
            .unwrap();
    }
    assert!(matches!(
        refusal(&mut archive, &removal, &suppressions),
        FilesWriteProblem::EntryNotHidden(_)
    ));
    suppressions.suppressions.clear();
    let root = iri(&mut removal, root_name);
    suppressions
        .add_suppression(Suppression::Term(ResolvedLeaf::Named(root)))
        .unwrap();
    append_files_segment(
        &mut archive,
        &removal,
        &suppressions,
        &[],
        ReadLimits::default(),
    )
    .unwrap();
    assert!(
        read(&archive)
            .ordered_content()
            .unwrap()
            .unwrap()
            .files_entries()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn files_canonical_output_uses_the_same_core_writer_and_validates_before_output() {
    let (archive, _) = base();
    let source = read(&archive);
    let compacted = |profile| {
        let report = compact(
            &source,
            profile,
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            Vec::new(),
        )
        .unwrap();
        let CompactionOutcome::Written(bytes) = report.outcome else {
            panic!("the fixture is complete");
        };
        bytes
    };
    let plain = compacted(None);
    let files = compacted(Some(Profile::Files));
    assert_eq!(files, compacted(Some(Profile::Files)));
    let header = Header::decode(Item::first(&files).unwrap().unwrap()).unwrap();
    assert_eq!(header.profile().unwrap().get(), Profile::Files as u64);
    assert_eq!(header.registry_version().get(), 1);
    assert_eq!(header.canonical().unwrap().get(), CanonicalForm::V1 as u64);
    let plain = read(&plain);
    let files = read(&files);
    let layout = |graph: &RdfGraph<'_>| {
        graph
            .frame_wire
            .iter()
            .map(|frame| frame.frame_type)
            .collect::<Vec<_>>()
    };
    assert_eq!(layout(&files), layout(&plain));
    assert_eq!(files.profile_violations, []);

    let mut invalid = RdfFold::default();
    entry(&mut invalid, SOURCE, b"..", "Directory");
    let bytes = rdf_segment_bytes(&invalid).unwrap();
    let graph = read(&bytes);
    let mut sink = Vec::new();
    let error = compact(
        &graph,
        Some(Profile::Files),
        Limit::new(0),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        &mut sink,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        SegmentWriteError::Files(FilesWriteProblem::Profile {
            check: FilesCheck::Component,
            count: 1
        })
    ));
    assert_eq!(sink, [] as [u8; 0]);
}

#[test]
fn refused_labelling_orders_equal_record_keys_by_source_blank_place() {
    let bytes = include_bytes!("fixtures/v2/PF-files/files-set-order-refused.bin");
    let mut limits = ReadLimits::default();
    // The frozen fixture uses the standard whole-read capacity with one
    // admitted labelled line, leaving the dictionary in source blank order.
    limits.labelling = Some(ReadLabellingLimits {
        lines_per_fold: 1,
        ..ReadLabellingLimits::default()
    });
    let ReadGraph::Second(graph) = read_with_limits(bytes, limits).unwrap() else {
        panic!("the fixture uses generation 2");
    };
    assert!(graph.read_labelling().unwrap().file.is_err());
    let order = graph.ordered_content().unwrap().unwrap();
    let files = order.files_entries().unwrap();
    let [entry] = files.as_slice() else {
        panic!("fixture has one Files entry");
    };
    // This fixture isolates the record ties and declares no permissions.
    assert_eq!(entry.permissions, [] as [FilePermission; 0]);
    let labels = |terms: &[TermId]| {
        terms
            .iter()
            .map(|&term| match order.term(term).unwrap() {
                Term::Blank { segment: 0, label } => label.as_ref(),
                _ => panic!("record tie fixture uses local blank nodes"),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(labels(&entry.extended_attributes), [b"rx", b"ry"]);
    assert_eq!(labels(&entry.archive_records), [b"ax", b"ay"]);
}

macro_rules! vector {
    ($case:literal) => {
        include_bytes!(concat!("fixtures/v2/PF-files/files-", $case, ".bin"))
    };
}

fn read_archive(input: &[u8], lines_per_fold: u64) -> RdfGraph<'_> {
    let mut limits = ReadLimits::default();
    limits.labelling = Some(ReadLabellingLimits {
        lines_per_fold,
        ..ReadLabellingLimits::default()
    });
    let ReadGraph::Second(graph) = read_with_limits(input, limits).unwrap() else {
        panic!("generation 2 archive")
    };
    graph
}

// These vectors use ASCII blank labels and place IRIs in two fixed namespaces.
fn term_name<'a>(order: &OrderedContent<'a, '_>, id: TermId) -> &'a str {
    match order.term(id).unwrap() {
        Term::Iri(iri) => iri
            .strip_prefix("http://ex.example/e/")
            .or_else(|| iri.strip_prefix("https://w3id.org/gts/pf/files#"))
            .unwrap(),
        Term::Blank { label, .. } => std::str::from_utf8(label).unwrap(),
        _ => panic!("entry or record handle"),
    }
}

/// The visible fold, not any one segment, decides the file-tree findings, and the listing
/// follows unsigned component order with the term place breaking ties.
#[test]
fn visible_paths_decide_findings_and_listing_across_segments() {
    let graph = read_archive(vector!("entry-order"), 1 << 26);
    let findings: Vec<_> = graph
        .profile_violations
        .iter()
        .map(|v| {
            assert_eq!((v.position, v.offset, v.length), (None, None, None));
            (v.segment, v.check, v.count)
        })
        .collect();
    assert_eq!(
        findings,
        [
            FilesCheck::EntryPath,
            FilesCheck::Component,
            FilesCheck::DuplicatePath
        ]
        .into_iter()
        .zip([1, 1, 3])
        .map(|(check, count)| (1, ProfileCheck::Files(check), Some(count)))
        .collect::<Vec<_>>()
    );
    assert!(
        graph
            .profile_capabilities
            .iter()
            .any(|v| v.profile == Profile::Files && v.checks == 11)
    );
    let order = graph.ordered_content().unwrap().unwrap();
    let entries = order.files_entries().unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| term_name(&order, entry.term))
            .collect::<Vec<_>>(),
        [
            "docs", "pa", "pax", "a", "pab", "dup0", "dup1", "dupb", "hard", "link", "null", "x",
            "ff41"
        ]
    );
}

/// Permissions follow profile order, and attribute and archive records follow their key
/// order, with term place breaking ties, when labelling is admitted.
#[test]
fn permissions_and_record_keys_drive_set_order_with_term_place_for_ties() {
    let graph = read_archive(vector!("set-order"), 1 << 26);
    assert!(
        graph
            .profile_violations
            .iter()
            .all(|v| v.check != ProfileCheck::Files(FilesCheck::Record))
    );
    let order = graph.ordered_content().unwrap().unwrap();
    let files = order.files_entries().unwrap();
    let [entry] = files.as_slice() else {
        panic!("one file entry")
    };
    assert_eq!(
        entry.permissions,
        [
            FilePermission::OwnerRead,
            FilePermission::GroupWrite,
            FilePermission::OtherRead,
            FilePermission::Sticky
        ]
    );
    let names = |ids: &[TermId]| {
        ids.iter()
            .map(|&id| term_name(&order, id))
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&entry.extended_attributes), ["z-rec", "a-rec"]);
    assert_eq!(names(&entry.archive_records), ["y-rec", "b-rec"]);
}
