// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 §§7–9 logical operations over the independently published projection.
//! The supplier segment ends at the catalog. The local publication binds
//! that sequence to a native layout and a selected public state.

mod folds;
use super::{Json, array, cbor, descriptors::BOUNDS, text, uint};
use crate::v2::{
    Line, RdfFold, ReadCapacity, ReadGraph, ReferenceFold, SegmentWriter, SignatureInputs, Term,
    TermId, read,
    snapshot::{
        AcceptedSnapshot, BootstrapRead, CertifiedPages, Decision, DerivationScope,
        DescriptorBlock, DescriptorEffect, DescriptorFinding, DescriptorInspection,
        DescriptorInvocation, DescriptorLimits, DescriptorOutcome, DescriptorQuery, PageFamily,
        PageFilter, PageKey, PageRequest, ProjectionVariant, QueryClass, SelectedSnapshot,
        SnapshotBinding, SnapshotOffer, SnapshotProjection, SnapshotRangeInput, SnapshotReader,
        SnapshotSelection, SnapshotWriter, check_derivation,
        native::{
            NativeAnswer, NativeAnswerGrade, NativeGraphScope, NativeManifest, NativePacking,
            NativePattern,
        },
    },
    summary::{Typed, ordered_key},
};
use core::num::NonZeroU64;
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use std::cell::RefCell;

pub(super) const ENTRY: &str = "P10/paged-descriptors.json";

// Text keys use the scalar properties of the wire revision even on a
// compiler whose standard library has advanced to another Unicode release.
pub(super) fn check_unicode(frozen: &super::Frozen) {
    use purrdf_lex::{terminals::is_unicode_white_space, unicode};
    let table = frozen.description("P10/snapshot-descriptors/ucd-17.0.0.json");
    assert_eq!(text(&table["unicode"]), "17.0.0");
    let mut properties = vec![0_u8; 0x11_0000];
    for (name, mask) in [("alphabetic", 1), ("number", 1), ("white_space", 2)] {
        for span in array(&table[name]) {
            let [start, end] = [0, 1].map(|i| usize::try_from(uint(&span[i])).unwrap());
            for bits in &mut properties[start..=end] {
                *bits |= mask;
            }
        }
    }
    let mut lower = array(&table["lower"]).iter().peekable();
    let mut buf = [0; 4];
    for (point, flags) in properties.into_iter().enumerate() {
        let Some(c) = char::from_u32(u32::try_from(point).unwrap()) else {
            continue;
        };
        assert_eq!(unicode::is_alphanumeric(c), flags & 1 != 0, "{c:?}");
        assert_eq!(is_unicode_white_space(c), flags & 2 != 0, "{c:?}");
        let actual = unicode::lowercase(c.encode_utf8(&mut buf));
        if let Some(row) = lower.next_if(|row| uint(&row[0]) == point as u64) {
            assert!(
                actual.map(u64::from).eq(array(&row[1]).iter().map(uint)),
                "{c:?}"
            );
        } else {
            assert!(actual.eq([c]), "{c:?}");
        }
    }
    assert!(lower.next().is_none());
}

fn list(numbers: impl IntoIterator<Item = u64>) -> Json {
    Json::array(numbers.into_iter().map(Json::from))
}

fn terms(fold: &mut RdfFold, projection: &Json) -> Vec<TermId> {
    dictionary(projection, |term| Some(fold.intern_term(term).unwrap()))
        .into_iter()
        .map(Option::unwrap)
        .collect()
}

// A visible projection can renumber both the literal and its datatype.
// Resolve the datatype in the same fold as the outer term.
fn dictionary(
    projection: &Json,
    mut resolve: impl FnMut(Term<'_>) -> Option<TermId>,
) -> Vec<Option<TermId>> {
    array(&projection["dictionary"])
        .iter()
        .map(|row| {
            let value = text(&row[1]);
            let term = match uint(&row[0]) {
                1 => Term::Iri(value.into()),
                2 if uint(&row[2]) == 1 => Term::Typed {
                    lexical: value.into(),
                    datatype: resolve(Term::Iri(text(&row[3]).into()))?,
                },
                _ => panic!("unknown projection term"),
            };
            resolve(term)
        })
        .collect()
}

fn triple(ids: &[TermId], row: &Json) -> [TermId; 3] {
    assert_eq!(uint(&row[3]), 0, "default graph");
    [0, 1, 2].map(|i| ids[usize::try_from(uint(&row[i]) - 1).unwrap()])
}

fn project(
    fold: &RdfFold,
    refs: &ReferenceFold,
    variant: ProjectionVariant,
) -> (SnapshotProjection, [u8; 32]) {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf_with_references(fold, refs).unwrap();
    let state = writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("expected generation 2");
    };
    let projection = graph
        .snapshot_projection(
            state,
            variant,
            Limit::new(1 << 24),
            &mut LabellingCapacity::new(1 << 24, 1 << 26),
        )
        .unwrap();
    let digest = graph
        .label_content(
            Limit::new(1 << 24),
            &mut LabellingCapacity::new(1 << 24, 1 << 26),
        )
        .unwrap()
        .expect("readable source fold")
        .content_digest
        .expect("complete source fold");
    (projection, digest)
}

fn source(projection: &Json, skip: Option<usize>) -> SnapshotProjection {
    let mut fold = RdfFold::default();
    let ids = terms(&mut fold, projection);
    let labels = fold
        .find_term(&Term::Iri(purrdf_iri::vocab::rdfs::LABEL.into()))
        .unwrap();
    let mut label = 0;
    for row in array(&projection["quads"]) {
        let slots = triple(&ids, row);
        if slots[1] == labels {
            let omit = Some(label) == skip;
            label += 1;
            if omit {
                continue;
            }
        }
        fold.add_line(Line::Quad(slots, None)).unwrap();
    }
    project(&fold, &ReferenceFold::default(), ProjectionVariant::Visible).0
}

const FAMILIES: [PageFamily; 6] = [
    PageFamily::Labels,
    PageFamily::Tokens,
    PageFamily::Statistics(0, 5, 2),
    PageFamily::Domains(0, 5),
    PageFamily::Values(0, 6, 3),
    PageFamily::Paths(0, 5),
];

fn publish(source: &SnapshotProjection, required: bool) -> Vec<u8> {
    let mut writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let manifest = writer
        .write_native_with_pages(
            source,
            NativePacking {
                page_records: 1,
                ..NativePacking::default()
            },
            &[],
            &FAMILIES.map(|family| PageRequest { family, required }),
        )
        .unwrap();
    writer
        .publish(&[SnapshotOffer {
            binding: SnapshotBinding {
                state: *source.state(),
                variant: source.variant(),
                manifest,
                authority: None,
            },
            dataset: *source.dataset_digest(),
            position: (0, 1),
        }])
        .unwrap()
        .0
}

fn reader<'a>(
    bytes: &'a [u8],
    deny: Option<u64>,
    log: &'a RefCell<Vec<u64>>,
) -> SnapshotReader<impl SnapshotRangeInput + 'a> {
    SnapshotReader::new(
        bytes.len() as u64,
        crate::v2::snapshot::SnapshotBounds {
            blocks: 1024,
            requests: 1024,
            ..BOUNDS
        },
        move |at: u64, out: &mut [u8]| {
            log.borrow_mut().push(at);
            if deny == Some(at) {
                return Ok(None);
            }
            let start = usize::try_from(at).unwrap();
            out.copy_from_slice(&bytes[start..start + out.len()]);
            Ok(Some(out.len()))
        },
    )
}

fn select(bytes: &[u8]) -> SnapshotSelection {
    let log = RefCell::default();
    let mut io = reader(bytes, None, &log);
    let catalog = io.open(BootstrapRead::Exact, None).unwrap();
    io.select(&catalog, None).unwrap().unwrap()
}

fn authority(
    layout: &NativeManifest<'_>,
    source: &SnapshotProjection,
    bytes: &[u8],
) -> AcceptedSnapshot<'static> {
    let selected = layout.selection();
    let expected = SelectedSnapshot {
        scope: DerivationScope {
            history: *source.state(),
            projection: source.variant(),
            layout_revision: 1,
            families: &[0, 1, 2, 3, 4, 5],
        },
        state: *source.state(),
        manifest: selected.binding().manifest.digest,
        dataset: *source.dataset_digest(),
        quad_count: source.quad_count() as u64,
    };
    let rebuilt = layout
        .reconstruct(
            &mut reader(bytes, None, &RefCell::default()),
            expected,
            source,
        )
        .unwrap();
    check_derivation(
        expected,
        Some(selected.manifest().payload()),
        4096,
        None,
        &SignatureInputs::default(),
        &[],
        Some(&rebuilt),
    )
    .unwrap()
    .accepted()
    .unwrap()
}

pub(super) fn observe(projection: &Json, input: &Json, frozen: &[u8]) -> Json {
    let ReadGraph::Second(graph) = read(frozen, ReadCapacity::default()).unwrap() else {
        panic!("descriptor segment")
    };
    graph.require_current_registry().unwrap();
    assert!(graph.frame_failures.is_empty() && graph.framing_tail.is_none());
    if input.get("kind").is_none() && input.get("drivers").is_none() {
        return folds::observe(projection, input);
    }
    let source = source(projection, None);
    let required = input
        .get("requirement")
        .is_some_and(|v| text(v) == "required");
    let wire = publish(&source, required);
    let selected = select(&wire);
    if !required {
        let (_, catalog) = selected.descriptor_catalog().unwrap();
        let end = usize::try_from(catalog.start + catalog.encoded).unwrap();
        assert_eq!(
            &wire[..end],
            &frozen[..end],
            "every descriptor and catalog byte"
        );
    }
    let Some(kind) = input.get("kind") else {
        return drivers(input, &source, &wire, &selected);
    };
    let family = FAMILIES
        .into_iter()
        .find(|f| u64::from(f.codes().0) == uint(kind))
        .unwrap();
    let log = RefCell::default();
    let mut io = reader(&wire, None, &log);
    let proof = selected
        .certify_pages(&mut io, &source, family)
        .unwrap()
        .unwrap();
    let root = proof.entry().descriptor.read_payload(&mut io).unwrap();
    if let Some(omit) = input.get("omit_record") {
        return omission(projection, &source, usize::try_from(uint(omit)).unwrap());
    }
    if input.get("replace_last_fence").is_some() || input.get("changed_audience").is_some() {
        return invalid(input, &wire, &selected, &proof, &root, &source);
    }
    match family {
        PageFamily::Tokens => tokens(input, &wire, &proof, &root, &source, &selected),
        PageFamily::Domains(..) => {
            let filter = PageFilter::Domain(uint(&input["role"]), uint(&input["rank"]));
            let rows = proof.scan(&mut io, &root, filter, 8).unwrap();
            Json::object([(
                "outcome",
                if rows.is_empty() {
                    "absent"
                } else {
                    "candidate"
                },
            )])
        }
        PageFamily::Paths(..) => {
            let edge = &input["edge"];
            let (a, b) = (uint(&edge[0]), uint(&edge[1]));
            if !input["positive_length"].as_bool().unwrap() {
                let present = array(&projection["quads"])
                    .iter()
                    .any(|row| uint(&row[0]) == a || uint(&row[2]) == a);
                return Json::object([("candidate", a == b && present)]);
            }
            if proof
                .positive_path_candidate(&mut io, &root, a, b, 32)
                .unwrap()
            {
                Json::object([("candidate", true), ("verify_edges", true)])
            } else {
                Json::object([("outcome", "absent")])
            }
        }
        PageFamily::Values(..) => values(input, projection, &proof, &root, &mut io),
        PageFamily::Statistics(..) => {
            let object = uint(&input["object"]);
            let rows = proof.scan(&mut io, &root, PageFilter::All, 16).unwrap();
            let found = rows
                .iter()
                .any(|r| matches!(r.key,PageKey::Frequency(o,_) if o==object));
            let mut decision = Decision::new(QueryClass::Pattern, NativeAnswerGrade::Incomplete, 0);
            let effect = decision
                .consider(
                    proof.entry(),
                    || {
                        Ok(if found {
                            DescriptorInspection::Candidates(proof.scope())
                        } else {
                            DescriptorInspection::Exclusion(proof.scope())
                        })
                    },
                    |scope| {
                        scope.covers(
                            selected.binding(),
                            selected.dataset(),
                            1,
                            proof.entry().descriptor,
                        )
                    },
                )
                .unwrap();
            Json::object([("can_prune", effect == DescriptorEffect::Exclusion)])
        }
        PageFamily::Labels => panic!("unexpected label operation"),
    }
}

fn values(
    input: &Json,
    projection: &Json,
    proof: &CertifiedPages,
    root: &DescriptorBlock,
    io: &mut SnapshotReader<impl SnapshotRangeInput>,
) -> Json {
    let n = uint(&input["integer_equal"]);
    let key = ordered_key(Typed::Integer(n.into())).unwrap();
    let mut candidates = Vec::new();
    let mut matches = Vec::new();
    let target = purrdf_xsd::numeric::parse_integer(&n.to_string()).unwrap();
    for row in proof
        .scan(io, root, PageFilter::Values(key, key), 8)
        .unwrap()
    {
        let PageKey::Value(_, s, o) = row.key else {
            panic!("value pair")
        };
        candidates.push(s);
        let literal = &projection["dictionary"][usize::try_from(o - 1).unwrap()];
        if uint(&literal[0]) == 2
            && text(&literal[3]) == purrdf_xsd::datatype::XSD_INTEGER
            && purrdf_xsd::numeric::parse_integer(text(&literal[1])).is_ok_and(|v| v == target)
        {
            matches.push(s);
        }
    }
    candidates.sort_unstable();
    matches.sort_unstable();
    Json::object([
        ("candidate_subjects", list(candidates)),
        ("matching_subjects", list(matches)),
    ])
}

// In this projection the label predicate covers every occurrence of the
// queried token. Use its verified rows to decide the fallback on bad pages.
fn label_scan(
    selected: &SnapshotSelection,
    source: &SnapshotProjection,
    wire: &[u8],
) -> NativeAnswer<[u64; 4]> {
    let layout = NativeManifest::open(selected).unwrap();
    let accepted = authority(&layout, source, wire);
    let pattern = NativePattern {
        slots: [None, Some(NonZeroU64::MIN), None],
        graph: NativeGraphScope::Default,
    };
    let answer = layout
        .scan(
            &mut reader(wire, None, &RefCell::default()),
            &accepted,
            layout.preferred_order(pattern),
            pattern,
            source.quad_count(),
        )
        .unwrap();
    assert_eq!(answer.grade, NativeAnswerGrade::Exact);
    assert!(answer.rows.iter().all(|row| row[2] == 9));
    answer
}

fn tokens(
    input: &Json,
    wire: &[u8],
    proof: &CertifiedPages,
    root: &DescriptorBlock,
    source: &SnapshotProjection,
    selected: &SnapshotSelection,
) -> Json {
    let filter = PageFilter::Token(text(&input["token"]));
    let log = RefCell::default();
    let cold = |deny| reader(wire, deny, &log);
    let Some(missing) = input.get("missing_leaf") else {
        let rows = proof.scan(&mut cold(None), root, filter, 8).unwrap();
        let subjects = rows.into_iter().map(|r| match r.key {
            PageKey::Text(_, s) => s,
            _ => panic!("token posting"),
        });
        // This layout has one runs page. Each remaining request reads a leaf.
        let leaves = log.borrow().len() - 1;
        return Json::object([
            ("subjects", list(subjects)),
            ("deciding_leaves", Json::from(leaves as u64)),
        ]);
    };
    let rows = proof
        .scan(&mut cold(None), root, PageFilter::All, 8)
        .unwrap();
    assert_eq!(log.borrow().len(), rows.len() + 1);
    let at = log.borrow()[1 + usize::try_from(uint(missing)).unwrap()];
    let core = label_scan(selected, source, wire);
    let entries = [proof.entry()];
    let invocation = match text(&input["invocation"]) {
        "required" => DescriptorInvocation::Required {
            limits: DescriptorLimits {
                primaries: FAMILIES.len(),
                matches: 1,
            },
            certificate: None,
        },
        "accelerator" => DescriptorInvocation::Accelerator(&entries),
        _ => panic!("unknown invocation"),
    };
    let mut effects = Vec::new();
    let decision = selected
        .judge_descriptors(
            &mut cold(Some(at)),
            &core,
            DescriptorQuery {
                class: QueryClass::Text,
                audience: 1,
                invocation,
            },
            |io, _, block| {
                proof.scan(io, block, filter, 8)?;
                Ok(DescriptorInspection::Candidates(proof.scope()))
            },
            |_, effect| effects.push(effect),
        )
        .unwrap();
    assert!(
        matches!(effects.as_slice(), [DescriptorEffect::Finding(DescriptorFinding::Withheld(loc))] if loc.start == at)
    );
    match decision.outcome {
        DescriptorOutcome::Incomplete => {
            Json::object([("outcome", "incomplete"), ("reason", "withheld")])
        }
        DescriptorOutcome::Exact => Json::object([("outcome", "core"), ("finding", "withheld")]),
        other => panic!("withheld leaf: {other:?}"),
    }
}

fn omission(projection: &Json, complete: &SnapshotProjection, index: usize) -> Json {
    // Rebuild all pins around an incomplete label set. Compare the payload
    // with the full source, independently of the shortened local layout.
    let wire = publish(&source(projection, Some(index)), false);
    let selected = select(&wire);
    let log = RefCell::default();
    let mut io = reader(&wire, None, &log);
    let entry = selected.lookup_descriptor(&mut io, 1, 2).unwrap().unwrap();
    let root = entry.descriptor.read_payload(&mut io).unwrap();
    let certified = PageFamily::Labels
        .matches_projection(&mut io, &root, complete)
        .unwrap();
    Json::object([
        ("certified", certified),
        ("may_exclude", certified && entry.descriptor.coverage == 1),
    ])
}

fn invalid(
    input: &Json,
    wire: &[u8],
    selected: &SnapshotSelection,
    proof: &CertifiedPages,
    root: &DescriptorBlock,
    source: &SnapshotProjection,
) -> Json {
    let entry = proof.entry();
    let changed = input
        .get("changed_audience")
        .and_then(Json::as_bool)
        .unwrap_or(false);
    let core = label_scan(selected, source, wire);
    let mut decision = Decision::new(
        if changed {
            QueryClass::Label
        } else {
            QueryClass::Text
        },
        core.grade,
        core.rows.len() as u64,
    );
    let effect = decision
        .consider(
            entry,
            || {
                if changed {
                    return Ok(
                        if proof.scope().covers(
                            selected.binding(),
                            selected.dataset(),
                            2,
                            entry.descriptor,
                        ) {
                            DescriptorInspection::Candidates(proof.scope())
                        } else {
                            DescriptorInspection::Binding
                        },
                    );
                }
                let fence = &input["replace_last_fence"];
                let mut body = cbor::decode(root.body(), cbor::Limits::DEFAULT).unwrap();
                let children = body.as_array_mut().unwrap()[4].as_array_mut().unwrap();
                let [child] = children.as_mut_slice() else {
                    panic!("single runs page")
                };
                let child = child.as_array_mut().unwrap();
                child[1] = cbor::Value::Array(vec![
                    cbor::Value::Text(text(&fence[0]).into()),
                    uint(&fence[1]).into(),
                ]);
                let mut writer = SnapshotWriter::new(wire.to_vec(), wire.len() as u64, 4096)?;
                let back = &mut child[2].as_array_mut().unwrap()[1];
                let old = u64::try_from(back.as_integer().unwrap().get()).unwrap();
                *back = (old + (writer.position() - entry.descriptor.payload.start)).into();
                let mut descriptor = entry.descriptor;
                descriptor.payload = writer.append_block(&cbor::encode(&body))?;
                let changed = writer.into_inner();
                let log = RefCell::default();
                let mut io = reader(&changed, None, &log);
                let block = descriptor.read_payload(&mut io)?;
                proof.family().matches_projection(&mut io, &block, source)?;
                Ok(DescriptorInspection::Advisory)
            },
            |scope| scope == &proof.scope(),
        )
        .unwrap();
    assert_eq!(decision.finish().outcome, DescriptorOutcome::Exact);
    let finding = match effect {
        DescriptorEffect::Finding(DescriptorFinding::Payload) => "payload",
        DescriptorEffect::Finding(DescriptorFinding::Binding) => "binding",
        other => panic!("invalid descriptor: {other:?}"),
    };
    Json::object([("outcome", "core"), ("finding", finding)])
}

fn drivers(
    input: &Json,
    source: &SnapshotProjection,
    wire: &[u8],
    selected: &SnapshotSelection,
) -> Json {
    let layout = NativeManifest::open(selected).unwrap();
    let accepted = authority(&layout, source, wire);
    let negated = input.get("not_exists_predicate");
    let predicate = NonZeroU64::new(uint(negated.unwrap_or_else(|| &input["predicate"]))).unwrap();
    let withheld = input.get("withheld_subject").map(uint);
    let mut seen = crate::FastMap::default();
    let mut objects = Vec::new();
    let mut kept = Vec::new();
    let mut undecided = Vec::new();
    let log = RefCell::default();
    let mut io = reader(wire, None, &log);
    for driver in array(&input["drivers"]) {
        let subject = if driver.is_null() {
            None
        } else {
            Some(NonZeroU64::new(uint(driver)).unwrap())
        };
        let answer = seen.entry(subject).or_insert_with(|| {
            let pattern = NativePattern {
                slots: [subject, Some(predicate), None],
                graph: NativeGraphScope::Default,
            };
            let order = layout.preferred_order(pattern);
            if subject.is_some_and(|s| Some(s.get()) == withheld) {
                let mut missing =
                    SnapshotReader::new(wire.len() as u64, BOUNDS, |_: u64, _: &mut [u8]| Ok(None));
                layout
                    .scan(&mut missing, &accepted, order, pattern, 16)
                    .unwrap()
            } else {
                layout.scan(&mut io, &accepted, order, pattern, 16).unwrap()
            }
        });
        if negated.is_some() {
            match answer.grade {
                NativeAnswerGrade::Absent => kept.push(uint(driver)),
                NativeAnswerGrade::Incomplete if answer.rows.is_empty() => {
                    undecided.push(uint(driver));
                }
                NativeAnswerGrade::Exact | NativeAnswerGrade::Incomplete => {}
                NativeAnswerGrade::UnsupportedOrder => panic!("no advertised order"),
            }
        } else {
            assert!(matches!(
                answer.grade,
                NativeAnswerGrade::Exact | NativeAnswerGrade::Absent
            ));
            objects.extend(answer.rows.iter().map(|row| row[2]));
        }
    }
    if negated.is_some() {
        let outcome = if undecided.is_empty() {
            "exact"
        } else {
            "incomplete"
        };
        Json::object([
            ("outcome", Json::from(outcome)),
            ("kept", list(kept)),
            ("undecided", list(undecided)),
        ])
    } else {
        objects.sort_unstable();
        Json::object([
            ("count", Json::from(objects.len() as u64)),
            ("objects", list(objects)),
        ])
    }
}
