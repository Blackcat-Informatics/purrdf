// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The live segment writer's persistent term table: each term is defined once,
//! lines name terms by identifier, and a bounded table redefines terms under
//! arrival order.

use std::borrow::Cow;
use std::num::{NonZeroU64, NonZeroUsize};

use purrdf_gts::v2::{
    Header, Item, Line, LiveLine, LiveTerm, PayloadBudget, PayloadCapacity, RdfFold, ReadGraph,
    ReadLimits, SegmentVerifier, SegmentWriteError, SegmentWriter, Term, TermHandle, TermId,
    TermOrder, TermTableBound, TypedValue, read_with_limits,
};

const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";

fn bound(terms: usize) -> TermTableBound {
    TermTableBound::new(
        NonZeroUsize::new(terms).unwrap(),
        NonZeroUsize::new(1 << 30).unwrap(),
    )
}

fn live(terms: usize) -> SegmentWriter<Vec<u8>> {
    SegmentWriter::new_live(Vec::new())
        .unwrap()
        .with_term_table(bound(terms))
        .unwrap()
}

/// The `terms` frames of a segment as (first id, end id, declared order).
fn term_frames(bytes: &[u8]) -> Vec<(u128, u128, TermOrder)> {
    let opener = Item::first(bytes).unwrap().unwrap();
    let header = Header::decode(opener).unwrap();
    let mut verifier =
        SegmentVerifier::new(header.identifier().unwrap(), header.registry_version());
    let mut budget = PayloadBudget::new(PayloadCapacity {
        stored_bytes_per_frame: 1 << 26,
        decoded_bytes_per_frame: 1 << 26,
        decoded_bytes_per_read: 1 << 36,
    });
    let mut tail = &bytes[opener.bytes().len()..];
    let mut frames = Vec::new();
    while let Some(item) = Item::first(tail).unwrap() {
        tail = &tail[item.bytes().len()..];
        let Some(frame) = item.frame().unwrap() else {
            continue;
        };
        let checked = verifier.check(&frame, None, &mut budget).unwrap();
        if let Some(reservation) = &checked.terms {
            let order = reservation
                .content
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .order;
            frames.push((reservation.start, reservation.end, order));
        }
    }
    frames
}

fn fold_of(bytes: &[u8]) -> RdfFold {
    let ReadGraph::Second(graph) = read_with_limits(bytes, ReadLimits::default()).unwrap() else {
        panic!("the segment uses generation 2");
    };
    graph.rdf
}

fn render(fold: &RdfFold, id: TermId) -> String {
    match fold.term(id).unwrap() {
        Term::Iri(text) => format!("<{text}>"),
        Term::Blank { .. } => "_:b".to_owned(),
        Term::Typed { lexical, datatype } => format!("\"{lexical}\"^^{}", render(fold, *datatype)),
        Term::Language {
            lexical, language, ..
        } => format!("\"{lexical}\"@{language}"),
        Term::Triple([s, p, o]) => format!(
            "<<{} {} {}>>",
            render(fold, *s),
            render(fold, *p),
            render(fold, *o)
        ),
        _ => unreachable!("every term kind of the fixtures is rendered"),
    }
}

fn lines_of(fold: &RdfFold) -> Vec<String> {
    let graph = |g: &Option<TermId>| g.map_or_else(String::new, |g| render(fold, g));
    let mut lines: Vec<String> = fold
        .lines()
        .map(|line| match line {
            Line::Quad(t, g) => format!(
                "Q {} {} {} {}",
                render(fold, t[0]),
                render(fold, t[1]),
                render(fold, t[2]),
                graph(&g)
            ),
            Line::ReifierBinding(t, g) => format!(
                "R {} {} {}",
                render(fold, t[0]),
                render(fold, t[1]),
                graph(&g)
            ),
            Line::Annotation(t, n, g) => format!(
                "A {} {} {} {n} {}",
                render(fold, t[0]),
                render(fold, t[1]),
                render(fold, t[2]),
                graph(&g)
            ),
            Line::EmptyGraph(g) => format!("E {}", render(fold, g)),
            _ => unreachable!("every line kind of the fixtures is rendered"),
        })
        .collect();
    lines.sort();
    lines
}

fn iri(writer: &mut SegmentWriter<Vec<u8>>, text: &str) -> TermHandle {
    writer.intern_term(&LiveTerm::Iri(text)).unwrap()
}

fn subject(index: usize) -> String {
    format!("https://example.org/s{index}")
}

/// Every line kind and every definition kind, over a fixed vocabulary and one
/// subject per batch, appended through one handle-based call per batch.
fn append_batches(writer: &mut SegmentWriter<Vec<u8>>, batches: usize) -> Vec<TermHandle> {
    let mut seen = Vec::new();
    for batch in 0..batches {
        let mut note = |handle: TermHandle| {
            seen.push(handle);
            handle
        };
        let s = note(iri(writer, &subject(batch)));
        let p = note(iri(writer, "https://example.org/p"));
        let o = note(iri(writer, "https://example.org/o"));
        let g = note(iri(writer, "https://example.org/g"));
        let datatype = note(iri(writer, XSD_INTEGER));
        let typed = note(
            writer
                .intern_term(&LiveTerm::Typed {
                    lexical: "5",
                    datatype,
                })
                .unwrap(),
        );
        let text = note(
            writer
                .intern_term(&LiveTerm::Language {
                    lexical: "chat",
                    language: "fr",
                    direction: None,
                })
                .unwrap(),
        );
        let value = note(
            writer
                .intern_term(&LiveTerm::Value(TypedValue::Unsigned(7)))
                .unwrap(),
        );
        let triple = note(writer.intern_term(&LiveTerm::Triple([s, p, o])).unwrap());
        let reifier = note(iri(writer, &format!("https://example.org/r{batch}")));
        let empty = note(iri(writer, &format!("https://example.org/empty{batch}")));
        let blank = note(writer.intern_term(&LiveTerm::Blank(b"node")).unwrap());
        writer
            .add_lines(&[
                LiveLine::Quad([s, p, o], None),
                LiveLine::Quad([s, p, typed], Some(g)),
                LiveLine::Quad([s, p, text], None),
                LiveLine::Quad([s, p, value], None),
                LiveLine::Quad([blank, p, o], None),
                LiveLine::ReifierBinding([reifier, triple], Some(g)),
                LiveLine::Annotation([reifier, p, o], NonZeroU64::new(2).unwrap(), None),
                LiveLine::EmptyGraph(empty),
            ])
            .unwrap();
    }
    seen
}

/// The fold that one `add_rdf` call over the same content produces.
fn single_call_equivalent(batches: usize) -> RdfFold {
    let mut fold = RdfFold::default();
    let mut id = |text: &str| {
        fold.intern_term(Term::Iri(Cow::Owned(text.to_owned())))
            .unwrap()
    };
    let p = id("https://example.org/p");
    let o = id("https://example.org/o");
    let g = id("https://example.org/g");
    let datatype = id(XSD_INTEGER);
    let subjects: Vec<_> = (0..batches).map(|b| id(&subject(b))).collect();
    let reifiers: Vec<_> = (0..batches)
        .map(|b| id(&format!("https://example.org/r{b}")))
        .collect();
    let empties: Vec<_> = (0..batches)
        .map(|b| id(&format!("https://example.org/empty{b}")))
        .collect();
    let typed = fold
        .intern_term(Term::Typed {
            lexical: Cow::Borrowed("5"),
            datatype,
        })
        .unwrap();
    let text = fold
        .intern_term(Term::Language {
            lexical: Cow::Borrowed("chat"),
            language: Cow::Borrowed("fr"),
            direction: None,
        })
        .unwrap();
    let value = fold.intern_literal_value(TypedValue::Unsigned(7)).unwrap();
    let blank = fold
        .intern_term(Term::Blank {
            segment: 0,
            label: Cow::Borrowed(b"node"),
        })
        .unwrap();
    for batch in 0..batches {
        let s = subjects[batch];
        let triple = fold.intern_term(Term::Triple([s, p, o])).unwrap();
        for line in [
            Line::Quad([s, p, o], None),
            Line::Quad([s, p, typed], Some(g)),
            Line::Quad([s, p, text], None),
            Line::Quad([s, p, value], None),
            Line::Quad([blank, p, o], None),
            Line::ReifierBinding([reifiers[batch], triple], Some(g)),
            Line::Annotation([reifiers[batch], p, o], NonZeroU64::new(2).unwrap(), None),
            Line::EmptyGraph(empties[batch]),
        ] {
            fold.add_line(line).unwrap();
        }
    }
    fold
}

#[test]
fn shared_terms_are_defined_once_and_the_fold_equals_the_single_call_fold() {
    let mut writer = live(1 << 20);
    let handles = append_batches(&mut writer, 5);
    writer.add_commit().unwrap();
    assert_eq!(writer.term_table_resets(), 0);
    let bytes = writer.into_inner();

    let distinct = handles
        .iter()
        .map(|handle| handle.id())
        .collect::<std::collections::BTreeSet<_>>();
    // Per batch: the subject, its triple term, the reifier and the empty graph.
    // Shared: p, o, g, the datatype, the typed and language literals, the
    // value and the blank node.
    assert_eq!(distinct.len(), 5 * 4 + 8);
    assert_eq!(
        handles.len(),
        5 * 12,
        "every batch interns its whole vocabulary"
    );
    let defined: u128 = term_frames(&bytes)
        .iter()
        .map(|(start, end, order)| {
            assert_eq!(*order, TermOrder::Arrival);
            end - start
        })
        .sum();
    assert_eq!(defined, distinct.len() as u128, "each term is defined once");

    let mut single = SegmentWriter::new_live(Vec::new()).unwrap();
    single.add_rdf(&single_call_equivalent(5)).unwrap();
    single.add_commit().unwrap();
    let single = single.into_inner();
    assert_eq!(lines_of(&fold_of(&bytes)), lines_of(&fold_of(&single)));
}

#[test]
fn a_bounded_table_redefines_terms_under_arrival_order_and_keeps_its_size() {
    let mut writer = live(6);
    let batches = 40;
    let mut peak = 0;
    for batch in 0..batches {
        append_batch_watching(&mut writer, batch, &mut peak);
    }
    writer.add_commit().unwrap();
    assert!(
        peak <= 6,
        "the table never holds more than its bound: {peak}"
    );
    assert!(writer.term_table_resets() > 0);
    let bytes = writer.into_inner();

    let frames = term_frames(&bytes);
    let defined: u128 = frames.iter().map(|(start, end, _)| end - start).sum();
    assert!(
        frames
            .iter()
            .all(|(.., order)| *order == TermOrder::Arrival),
        "every frame that can redefine a term declares arrival order"
    );
    assert!(
        defined > 12 * 3,
        "terms were defined more than once: {defined}"
    );

    let mut bounded = live(1 << 20);
    append_batches(&mut bounded, batches);
    bounded.add_commit().unwrap();
    assert_eq!(
        lines_of(&fold_of(&bytes)),
        lines_of(&fold_of(&bounded.into_inner()))
    );
}

/// One batch over the shared vocabulary, sampling the table size after every
/// intern so that an overshoot inside a batch is seen.
fn append_batch_watching(writer: &mut SegmentWriter<Vec<u8>>, batch: usize, peak: &mut usize) {
    let mut intern = |writer: &mut SegmentWriter<Vec<u8>>, term: &LiveTerm<'_>| {
        let handle = writer.intern_term(term).unwrap();
        *peak = (*peak).max(writer.term_table_len());
        handle
    };
    let s = intern(writer, &LiveTerm::Iri(&subject(batch)));
    let p = intern(writer, &LiveTerm::Iri("https://example.org/p"));
    let o = intern(writer, &LiveTerm::Iri("https://example.org/o"));
    let g = intern(writer, &LiveTerm::Iri("https://example.org/g"));
    let datatype = intern(writer, &LiveTerm::Iri(XSD_INTEGER));
    let typed = intern(
        writer,
        &LiveTerm::Typed {
            lexical: "5",
            datatype,
        },
    );
    let text = intern(
        writer,
        &LiveTerm::Language {
            lexical: "chat",
            language: "fr",
            direction: None,
        },
    );
    let value = intern(writer, &LiveTerm::Value(TypedValue::Unsigned(7)));
    let triple = intern(writer, &LiveTerm::Triple([s, p, o]));
    let reifier = intern(
        writer,
        &LiveTerm::Iri(&format!("https://example.org/r{batch}")),
    );
    let empty = intern(
        writer,
        &LiveTerm::Iri(&format!("https://example.org/empty{batch}")),
    );
    let blank = intern(writer, &LiveTerm::Blank(b"node"));
    writer
        .add_lines(&[
            LiveLine::Quad([s, p, o], None),
            LiveLine::Quad([s, p, typed], Some(g)),
            LiveLine::Quad([s, p, text], None),
            LiveLine::Quad([s, p, value], None),
            LiveLine::Quad([blank, p, o], None),
            LiveLine::ReifierBinding([reifier, triple], Some(g)),
            LiveLine::Annotation([reifier, p, o], NonZeroU64::new(2).unwrap(), None),
            LiveLine::EmptyGraph(empty),
        ])
        .unwrap();
}

#[test]
fn a_fixed_vocabulary_is_defined_exactly_once_however_many_rows_follow() {
    let mut writer = live(64);
    let vocabulary: Vec<_> = (0..16)
        .map(|index| iri(&mut writer, &format!("https://example.org/v{index}")))
        .collect();
    for row in 0..20_000_usize {
        let pick = |salt: usize| vocabulary[(row * 7 + salt * 3) % vocabulary.len()];
        writer
            .add_lines(&[LiveLine::Quad([pick(0), pick(1), pick(2)], None)])
            .unwrap();
        assert_eq!(writer.term_table_len(), 16);
    }
    assert_eq!(writer.term_table_resets(), 0);
    writer.add_commit().unwrap();
    let defined: u128 = term_frames(&writer.into_inner())
        .iter()
        .map(|(start, end, _)| end - start)
        .sum();
    assert_eq!(defined, 16);
}

#[test]
fn a_term_operation_without_a_table_is_refused_and_with_one_succeeds() {
    let mut bare = SegmentWriter::new(Vec::new()).unwrap();
    assert!(matches!(
        bare.intern_term(&LiveTerm::Iri("https://example.org/a")),
        Err(SegmentWriteError::TermTableAbsent)
    ));
    assert!(matches!(
        bare.add_lines(&[]),
        Err(SegmentWriteError::TermTableAbsent)
    ));
    let mut held = live(4);
    assert!(
        held.intern_term(&LiveTerm::Iri("https://example.org/a"))
            .is_ok()
    );
    held.add_lines(&[]).unwrap();
}

#[test]
fn handles_and_positions_are_checked_before_any_line_is_written() {
    let mut other = live(16);
    for index in 0..8 {
        iri(&mut other, &format!("https://example.org/x{index}"));
    }
    let foreign = iri(&mut other, "https://example.org/foreign");

    let mut writer = live(16);
    let s = iri(&mut writer, "https://example.org/s");
    let p = iri(&mut writer, "https://example.org/p");
    let blank = writer.intern_term(&LiveTerm::Blank(b"b")).unwrap();
    writer.flush_terms().unwrap();
    let head_digest = |writer: &SegmentWriter<Vec<u8>>| writer.head().copied();
    let before = head_digest(&writer);

    // The invalid cases, each beside a valid neighbour in the same call.
    let foreign_id = foreign.id();
    assert!(matches!(
        writer.add_lines(&[LiveLine::Quad([s, p, s], None), LiveLine::Quad([s, p, foreign], None)]),
        Err(SegmentWriteError::TermHandle { id }) if id == foreign_id
    ));
    assert!(matches!(
        writer.add_lines(&[LiveLine::Quad([s, blank, s], None)]),
        Err(SegmentWriteError::TermPosition { id }) if id == blank.id()
    ));
    assert!(matches!(
        writer.add_lines(&[LiveLine::ReifierBinding([s, p], None)]),
        Err(SegmentWriteError::TermPosition { id }) if id == p.id()
    ));
    assert_eq!(
        head_digest(&writer),
        before,
        "a refused call writes nothing"
    );
    let datatype_error = writer.intern_term(&LiveTerm::Typed {
        lexical: "1",
        datatype: blank,
    });
    assert!(matches!(
        datatype_error,
        Err(SegmentWriteError::TermPosition { .. })
    ));

    writer
        .add_lines(&[
            LiveLine::Quad([blank, p, s], Some(blank)),
            LiveLine::EmptyGraph(s),
        ])
        .unwrap();
    assert_ne!(head_digest(&writer), before);
}

#[test]
fn a_time_value_before_year_one_is_refused_and_the_first_instant_is_admitted() {
    let mut writer = live(4);
    let earliest = -62_135_596_800;
    assert!(matches!(
        writer.intern_term(&LiveTerm::Value(TypedValue::Time { seconds: earliest - 1, nanoseconds: 0 })),
        Err(SegmentWriteError::TermTimeRange { seconds }) if seconds == earliest - 1
    ));
    assert!(matches!(
        writer.intern_term(&LiveTerm::Value(TypedValue::Time {
            seconds: 0,
            nanoseconds: 1_000_000_000
        })),
        Err(SegmentWriteError::TermTime(_))
    ));
    writer
        .intern_term(&LiveTerm::Value(TypedValue::Time {
            seconds: earliest,
            nanoseconds: 0,
        }))
        .unwrap();
}

#[test]
fn references_name_the_fold_terms_when_definitions_are_held_back() {
    use purrdf_gts::v2::{Binding, ReferenceFold, Referent, ResolvedLeaf, ValueName};

    let known = ValueName::of(b"known");
    let resolved = |held_back: bool| {
        let mut fold = RdfFold::default();
        let term = fold
            .intern_term(Term::Iri(Cow::Borrowed("urn:bound")))
            .unwrap();
        let mut references = ReferenceFold::default();
        references.bindings.push(Binding {
            term: ResolvedLeaf::Named(term),
            referent: Referent::Blob(known.digest),
        });
        let mut writer = live(8);
        writer.add_external_blob(known, None).unwrap();
        if held_back {
            writer
                .intern_term(&LiveTerm::Iri("https://example.org/x"))
                .unwrap();
        }
        writer.add_rdf_with_references(&fold, &references).unwrap();
        writer.add_commit().unwrap();
        let bytes = writer.into_inner();
        let ReadGraph::Second(graph) = read_with_limits(&bytes, ReadLimits::default()).unwrap()
        else {
            panic!("the segment uses generation 2");
        };
        let ResolvedLeaf::Named(id) = &graph.references.bindings[0].term else {
            panic!("the binding names a term");
        };
        render(&graph.rdf, *id)
    };
    // A held-back definition must not shift the fold's identifiers.
    assert_eq!(resolved(true), "<urn:bound>");
    // The neighbouring case with nothing held back.
    assert_eq!(resolved(false), "<urn:bound>");
}

#[test]
fn a_second_term_table_call_keeps_the_identifiers_already_issued() {
    let mut writer = live(8);
    let first = iri(&mut writer, "https://example.org/a");
    // A different bound on a writer that already holds a table and a
    // pending definition.
    let mut writer = writer.with_term_table(bound(16)).unwrap();
    let second = iri(&mut writer, "https://example.org/b");
    assert_ne!(first.id(), second.id());
    let p = iri(&mut writer, "https://example.org/p");
    writer
        .add_lines(&[LiveLine::Quad([first, p, second], None)])
        .unwrap();
    writer.add_commit().unwrap();
    assert_eq!(
        lines_of(&fold_of(&writer.into_inner())),
        ["Q <https://example.org/a> <https://example.org/p> <https://example.org/b> "]
    );

    // The neighbouring valid case: a first call on a writer without a table.
    let mut fresh = SegmentWriter::new_live(Vec::new())
        .unwrap()
        .with_term_table(bound(16))
        .unwrap();
    assert_eq!(iri(&mut fresh, "https://example.org/a").id(), 0);
}
