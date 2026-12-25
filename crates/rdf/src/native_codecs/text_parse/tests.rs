// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::*;
use purrdf_iri::BaseIri;

/// INVARIANT: a reifier rebound to the SAME triple is one binding, and a reifier
/// bound to two different triples keeps both (`rdf:reifies` is not functional), in
/// encounter order. The rebind check is a set lookup, so this pins that the lookup
/// decides exactly what the scan it replaced decided.
#[test]
fn a_reifier_rebound_identically_binds_once_and_differently_binds_twice() {
    let mut parser = LineStreamParser::new(NativeRdfFormat::NTriples, BaseScope::empty()).unwrap();
    let reifies = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies>";
    let first = format!("<http://e/r> {reifies} <<( <http://e/s> <http://e/p> <http://e/o1> )>> .");
    let second =
        format!("<http://e/r> {reifies} <<( <http://e/s> <http://e/p> <http://e/o2> )>> .");
    for line in [&first, &first, &second, &first] {
        parser.push_line(line).unwrap();
    }
    let graph = parser.finish();
    let objects: Vec<Option<&str>> = graph
        .reifiers
        .iter()
        .map(|(_, (_, _, object), _)| graph.terms[*object].value.as_deref())
        .collect();
    assert_eq!(objects, [Some("http://e/o1"), Some("http://e/o2")]);
    assert!(
        graph.quads.is_empty(),
        "the shorthand binds a reifier and asserts no quad"
    );
}

#[test]
fn streamed_line_locations_cross_u32_and_refuse_terminal_overflow() {
    let mut parser = LineStreamParser::new(NativeRdfFormat::NTriples, BaseScope::empty()).unwrap();
    parser.lineno = u64::from(u32::MAX);
    parser.push_line("# valid neighbour").unwrap();
    let error = parser.push_line("invalid").unwrap_err();
    assert_eq!(error.location.unwrap().line, Some(1 << 32));
    assert_eq!(parser.lineno, 1 << 32);
    parser.lineno = u64::MAX;
    assert_eq!(
        parser.push_line("# valid").unwrap_err().code,
        "native-codec-limit"
    );
    assert_eq!(parser.lineno, u64::MAX);
}

/// A base scope rooted at a caller-supplied absolute base, as the library entry
/// point builds for `parse_dataset(.., Some(base))`.
fn rooted_scope(base: &str) -> BaseScope {
    BaseScope::rooted(
        BaseIri::parse(base).expect("fixture base is absolute"),
        BaseOrigin::Caller,
    )
}

/// Deterministic synthetic N-Quads with terms REPEATED across chunk boundaries
/// (subjects/predicates/graphs cycle through small moduli), blank nodes, plain /
/// language-tagged / directional / typed literals, quoted-triple object terms,
/// and `rdf:reifies` reifier bindings with annotations — every term shape the
/// N-Quads grammar admits, so the parallel-vs-sequential comparison exercises the
/// whole interner.
fn synthetic_nquads(rows: usize) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(rows * 160);
    out.push_str("# synthetic determinism fixture\n\n");
    for i in 0..rows {
        let g = i % 7;
        let s = i % 997;
        let p = i % 13;
        match i % 6 {
            0 => writeln!(
                out,
                "<https://example.org/s{s}> <https://example.org/p{p}> \
                 <https://example.org/o{}> <https://example.org/g{g}> .",
                i % 991
            ),
            1 => writeln!(
                out,
                "_:b{} <https://example.org/knows> _:b{} .",
                i % 499,
                (i + 1) % 499
            ),
            2 => writeln!(
                out,
                "<https://example.org/s{s}> <https://example.org/label> \"row {i}\"@en ."
            ),
            3 => writeln!(
                out,
                "<https://example.org/s{s}> <https://example.org/title> \
                 \"\\u0645 {i}\"@ar--rtl <https://example.org/g{g}> ."
            ),
            4 => writeln!(
                out,
                "<https://example.org/s{s}> <https://example.org/count> \
                 \"{i}\"^^<http://www.w3.org/2001/XMLSchema#integer> ."
            ),
            _ => writeln!(
                out,
                "<https://example.org/s{s}> <https://example.org/asserts> \
                 <<( <https://example.org/a{}> <https://example.org/p{p}> \
                 <https://example.org/c{}> )>> .",
                i % 89,
                i % 83
            ),
        }
        .expect("write row");
        if i % 100 == 0 {
            writeln!(
                out,
                "<https://example.org/r{i}> \
                 <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> \
                 <<( <https://example.org/a{}> <https://example.org/p{p}> \
                 <https://example.org/c{}> )>> .",
                i % 89,
                i % 83
            )
            .expect("write reifier");
            writeln!(
                out,
                "<https://example.org/r{i}> <https://example.org/confidence> \
                 \"0.9\"^^<http://www.w3.org/2001/XMLSchema#decimal> ."
            )
            .expect("write annotation");
        }
    }
    out
}

/// The determinism proof: a document ABOVE the parallel threshold parsed through
/// the sequential and the (auto-selected) parallel path must be identical at every
/// stage — statement list, `SerGraph` term table (interning order = term ids),
/// quad/reifier/annotation rows, frozen dataset rows, and the canonical N-Quads
/// bytes serialized back out.
#[test]
fn parallel_line_parse_is_byte_identical_to_sequential() {
    let text = synthetic_nquads(12_000);
    assert!(
        text.len() >= PARALLEL_MIN_BYTES,
        "fixture ({} bytes) must cross the {PARALLEL_MIN_BYTES}-byte parallel threshold",
        text.len()
    );

    let seq = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        &text,
        true,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect("sequential parse");
    let par = parse_lines(
        SyntaxProfile::Rdf12,
        &text,
        true,
        LineParseMode::Auto,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect("parallel parse");
    assert!(seq == par, "statement lists must be identical");

    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let graph_seq =
        build_gts_graph_observed(&seq, &[], None, &mut memory).expect("sequential graph");
    let graph_par = build_gts_graph_observed(&par, &[], None, &mut memory).expect("parallel graph");
    assert!(
        graph_seq.terms == graph_par.terms,
        "term tables (first-seen interning order = ids) must be identical"
    );
    assert!(graph_seq.quads == graph_par.quads, "quad rows must match");
    assert!(
        graph_seq.reifiers == graph_par.reifiers,
        "reifier rows must match"
    );
    assert!(
        graph_seq.annotations == graph_par.annotations,
        "annotation rows must match"
    );

    let ds_seq = super::super::parse::dataset_from_ser_graph(&graph_seq).expect("freeze seq");
    let ds_par = super::super::parse::dataset_from_ser_graph(&graph_par).expect("freeze par");
    assert_eq!(ds_seq.term_count(), ds_par.term_count());
    assert!(
        ds_seq.quads().collect::<Vec<_>>() == ds_par.quads().collect::<Vec<_>>(),
        "frozen quad rows (term ids + order) must be identical"
    );
    assert!(
        ds_seq.reifiers().collect::<Vec<_>>() == ds_par.reifiers().collect::<Vec<_>>(),
        "frozen reifier rows must be identical"
    );
    assert!(
        ds_seq.annotations().collect::<Vec<_>>() == ds_par.annotations().collect::<Vec<_>>(),
        "frozen annotation rows must be identical"
    );

    let bytes_seq = crate::native_codecs::serialize_dataset(
        &ds_seq,
        "application/n-quads",
        crate::SerializeGraph::Dataset,
    )
    .expect("serialize seq");
    let bytes_par = crate::native_codecs::serialize_dataset(
        &ds_par,
        "application/n-quads",
        crate::SerializeGraph::Dataset,
    )
    .expect("serialize par");
    assert!(
        bytes_seq == bytes_par,
        "canonical N-Quads bytes must be identical"
    );
}

/// Chunk geometry (down to a 1-byte target, i.e. one line per chunk) never changes
/// the parsed statement list — including across comments, blank lines, CRLF line
/// ends, and quoted-triple terms.
#[test]
fn chunk_geometry_never_changes_output() {
    let text = "# comment\n\n<https://e/s> <https://e/p> \"a\" .\r\n\
                <https://e/s> <https://e/p> \"b\"@en <https://e/g> .\n\
                _:b0 <https://e/p> <<( <https://e/x> <https://e/y> <https://e/z> )>> .\n";
    let expected = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        text,
        true,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect("sequential");
    for chunk_bytes in [1usize, 7, 16, 64, 4096] {
        let actual = parse_lines_parallel_with_chunk_size(
            SyntaxProfile::Rdf12,
            text,
            true,
            chunk_bytes,
            &BaseScope::empty(),
        )
        .expect("parallel parse");
        assert!(
            actual == expected,
            "chunk size {chunk_bytes} must not change the parse"
        );
    }
}

/// Line-aligned chunks partition the input exactly: concatenating the chunks
/// reproduces the text, and every non-final chunk ends immediately after a `\n`.
#[test]
fn split_line_chunks_partitions_at_line_boundaries() {
    let text = "aaa\nbb\n\nccccc\nno-trailing-newline";
    for target in 1..=text.len() + 1 {
        let chunks = split_line_chunks(text, target);
        assert_eq!(chunks.concat(), text, "target {target} must partition");
        for chunk in &chunks[..chunks.len().saturating_sub(1)] {
            assert!(
                chunk.ends_with('\n'),
                "non-final chunk {chunk:?} (target {target}) must end at a line boundary"
            );
        }
    }
    assert_eq!(split_line_chunks("", 8), [] as [&str; 0]);
}

/// Error semantics: with an invalid line in an EARLY chunk and a different invalid
/// line in a LATE chunk, the parallel path must report the earliest document-order
/// diagnostic, byte-identical to the sequential path's (no chunk race).
#[test]
fn first_error_in_document_order_wins_across_chunks() {
    use std::fmt::Write as _;
    let mut text = String::new();
    for i in 0..40 {
        writeln!(text, "<https://e/s{i}> <https://e/p> <https://e/o{i}> .").expect("write");
    }
    text.push_str("<https://e/early-error> <https://e/p> .\n");
    for i in 40..400 {
        writeln!(text, "<https://e/s{i}> <https://e/p> <https://e/o{i}> .").expect("write");
    }
    text.push_str("this is not rdf\n");

    let seq_err = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        &text,
        true,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("sequential must fail");
    // A tiny chunk target guarantees the two bad lines land in different chunks.
    let par_err = parse_lines_parallel_with_chunk_size(
        SyntaxProfile::Rdf12,
        &text,
        true,
        256,
        &BaseScope::empty(),
    )
    .expect_err("parallel must fail");
    assert_eq!(
        par_err, seq_err,
        "parallel must report the sequential (earliest) diagnostic byte-identically"
    );
    // The diagnostic no longer embeds the raw line text; instead it carries a
    // 1-based location. Resolve that line back into the source to prove the
    // EARLIER (early-error) line's diagnostic won, not the late garbage line.
    let line = par_err
        .location
        .as_ref()
        .and_then(|l| l.line)
        .expect("located diagnostic");
    let offending = text
        .lines()
        .nth((line - 1) as usize)
        .expect("line in source");
    assert!(
        offending.contains("early-error"),
        "the EARLIER line's diagnostic must win, got line {line}: {offending}"
    );
}

/// The same earliest-error-wins guarantee through the real `Auto` threshold path
/// (input above [`PARALLEL_MIN_BYTES`], errors in far-apart chunks).
#[test]
fn first_error_wins_on_auto_threshold_path() {
    let mut text = synthetic_nquads(600);
    text.push_str("<https://e/early-error> <https://e/p> .\n");
    text.push_str(&synthetic_nquads(12_000));
    text.push_str("late garbage line\n");
    text.push_str(&synthetic_nquads(600));
    assert!(
        text.len() >= PARALLEL_MIN_BYTES,
        "fixture must cross the parallel threshold"
    );

    let seq_err = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        &text,
        true,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("sequential must fail");
    let par_err = parse_lines(
        SyntaxProfile::Rdf12,
        &text,
        true,
        LineParseMode::Auto,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("parallel must fail");
    assert_eq!(par_err, seq_err, "diagnostics must be byte-identical");
    // Resolve the located line back into the source to prove the earlier chunk's
    // error (early-error line) won, not the late garbage line.
    let line = par_err
        .location
        .as_ref()
        .and_then(|l| l.line)
        .expect("located diagnostic");
    let offending = text
        .lines()
        .nth((line - 1) as usize)
        .expect("line in source");
    assert!(
        offending.contains("early-error"),
        "the earlier chunk's error must win, got line {line}: {offending}"
    );
}

/// The parallel line-number prefix sum must be correct for a parse error on the
/// FINAL line when that line lacks a trailing newline — the arithmetic edge the
/// determinism tests never hit (their fixtures all end in `\n`, and the error line
/// is never the last). A large all-valid body crosses [`PARALLEL_MIN_BYTES`] so the
/// `Auto` path takes the chunk-parallel branch; the deliberately invalid final line
/// (a blank-node predicate) carries no `\n`, so `str::lines()` yields it as the last
/// item and the parallel per-chunk base-line prefix sum must still report its true
/// 1-based document line. The forced-sequential path parses the SAME input and must
/// agree — the parallel-vs-sequential equivalence for a newline-less final line.
#[test]
fn parallel_final_line_without_newline_reports_correct_line() {
    use std::fmt::Write as _;
    // Enough valid rows to comfortably exceed the 1 MiB parallel threshold; each row
    // is ~72 bytes, so 20_000 rows is ~1.4 MiB.
    const VALID_ROWS: usize = 20_000;
    let mut text = String::with_capacity(VALID_ROWS * 80);
    for i in 0..VALID_ROWS {
        writeln!(
            text,
            "<http://example.org/s> <http://example.org/p> <http://example.org/o{i}> ."
        )
        .expect("write valid row");
    }
    // The final line is INVALID (a blank-node predicate) and has NO trailing newline.
    // It is document line `VALID_ROWS + 1` (rows 1..=VALID_ROWS ended in `\n`).
    text.push_str("<http://example.org/s> _:bad <http://example.org/o> .");
    assert!(
        !text.ends_with('\n'),
        "the final line must lack a trailing newline"
    );
    let expected_line = u64::try_from(VALID_ROWS + 1).expect("line fits u64");

    assert!(
        text.len() >= PARALLEL_MIN_BYTES,
        "fixture ({} bytes) must cross the {PARALLEL_MIN_BYTES}-byte parallel threshold",
        text.len()
    );

    // Auto path over a >1 MiB input takes the chunk-parallel branch.
    let par_err = parse_lines(
        SyntaxProfile::Rdf12,
        &text,
        false,
        LineParseMode::Auto,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("parallel must reject the final line");
    let par_line = par_err
        .location
        .as_ref()
        .and_then(|l| l.line)
        .expect("parallel diagnostic is located");
    assert_eq!(
        par_line, expected_line,
        "parallel path must report the newline-less final line's true 1-based number"
    );

    // Forced-sequential path over the identical input must agree.
    let seq_err = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        &text,
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("sequential must reject the final line");
    let seq_line = seq_err
        .location
        .as_ref()
        .and_then(|l| l.line)
        .expect("sequential diagnostic is located");
    assert_eq!(
        seq_line, expected_line,
        "sequential path must report the same final-line number"
    );
    assert_eq!(
        par_err, seq_err,
        "parallel and sequential diagnostics must be byte-identical for the final \
         newline-less line"
    );
}

/// Recursive document constructs retain their separate grammar resource guard.
#[test]
fn recursive_document_nesting_is_refused_before_stack_exhaustion() {
    purrdf_stack::on_stack(1024 * 1024, || {
        const DEPTH: usize = 20_000;
        let s = "<http://example.org/s>";
        let p = "<http://example.org/p>";
        let o = "<http://example.org/o>";
        for (name, text) in [
            (
                "blank-node property list",
                format!(
                    "{s} {p} {}{o}{} .",
                    format!("[ {p} ").repeat(DEPTH),
                    " ]".repeat(DEPTH)
                ),
            ),
            (
                "collection",
                format!("{s} {p} {}{o}{} .", "( ".repeat(DEPTH), " )".repeat(DEPTH)),
            ),
            (
                "annotation block",
                format!(
                    "{s} {p} {o} {}{o}{} .",
                    format!("{{| {p} {o} ").repeat(DEPTH - 1) + &format!("{{| {p} "),
                    " |}".repeat(DEPTH)
                ),
            ),
        ] {
            let error = DocParser::new(&text, BaseScope::empty(), false, &mut NoSpans)
                .expect("native parser initialization")
                .parse()
                .expect_err("recursive document nesting is bounded");
            assert!(
                error.message.contains("nesting exceeds the parser limit"),
                "{name}: {error}"
            );
        }
    })
    .expect("the thread starts");
}

/// Term parsing, cloning, lowering and malformed-input destruction all run on
/// a small native stack even when the terms exceed the old syntax ceiling.
#[test]
fn quoted_and_reifying_terms_parse_and_drop_on_a_small_stack() {
    purrdf_stack::on_stack(128 * 1024, || {
        use purrdf_core::DatasetView;
        const LEVELS: usize = 2048;
        let s = "<http://example.org/s>";
        let p = "<http://example.org/p>";
        let o = "<http://example.org/o>";
        let prefix = format!("<<( {s} {p} ").repeat(LEVELS);
        let suffix = " )>>".repeat(LEVELS);
        let term = format!("{prefix}{o}{suffix}");
        let quoted = format!("{s} {p} {term} .");
        let malformed = format!("{s} {p} {prefix}{o}{} .", " )>>".repeat(LEVELS - 1));
        for media in [
            "application/n-triples",
            "application/n-quads",
            "text/turtle",
            "application/trig",
        ] {
            let dataset =
                crate::parse_dataset(quoted.as_bytes(), media, None).expect("deep quoted term");
            assert_eq!(dataset.quad_count(), 1);
            let root = dataset.quads().next().unwrap().o;
            let value = DatasetView::term_value(dataset.as_ref(), root).unwrap();
            let mut at = &value;
            let mut levels = 0;
            while let purrdf_core::TermValue::Triple { o, .. } = at {
                levels += 1;
                at = o;
            }
            assert_eq!(levels, LEVELS);
            drop(value);
            let error = crate::parse_dataset(malformed.as_bytes(), media, None).unwrap_err();
            assert!(
                error.location.is_some(),
                "the malformed closing token is located"
            );
        }
        // Reification clones the quoted operand through the same admitted
        // constructor before the native first-seen interner lowers it.
        let reifying = format!("<< {s} {p} {term} ~ <urn:r> >> <urn:a> <urn:v> .");
        let dataset = crate::parse_dataset(reifying.as_bytes(), "text/turtle", None)
            .expect("deep reified claim");
        assert_eq!(dataset.reifiers().count(), 1);
        assert_eq!(dataset.annotations().count(), 1);
        let nested_reifiers = format!(
            "{s} {p} {}{o}{} .",
            format!("<< {s} {p} ").repeat(LEVELS),
            " >>".repeat(LEVELS)
        );
        let dataset = crate::parse_dataset(nested_reifiers.as_bytes(), "text/turtle", None)
            .expect("deep reifying grammar");
        assert_eq!(dataset.reifiers().count(), LEVELS);
    })
    .expect("the thread starts");
}

/// Separate recursive document guards preserve ordinary syntactic nesting.
#[test]
fn ordinary_nesting_is_untouched_by_the_bound() {
    let s = "<http://example.org/s>";
    let p = "<http://example.org/p>";
    let o = "<http://example.org/o>";

    // Keep the former structural boundary as an ordinary accepted neighbour.
    let mut term = format!("<<( {s} {p} {o} )>>");
    for _ in 1..16 {
        term = format!("<<( {s} {p} {term} )>>");
    }
    let line = format!("{s} {p} {term} .");
    parse_lines_sequential(
        SyntaxProfile::Rdf12,
        &line,
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect("16 nested triple terms");
    DocParser::new(&line, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("16 nested triple terms in Turtle");

    // Turtle's flat-lowering constructs reach the IR as ordinary statements, so nothing
    // downstream bounds them; 32 deep is far past hand-written RDF and must parse.
    const DEEP: usize = 32;
    for text in [
        format!(
            "{s} {p} {}{o}{} .",
            format!("[ {p} ").repeat(DEEP),
            " ]".repeat(DEEP)
        ),
        format!("{s} {p} {}{o}{} .", "( ".repeat(DEEP), " )".repeat(DEEP)),
        format!(
            "{s} {p} {o} {}{o}{} .",
            format!("{{| {p} {o} ").repeat(DEEP - 1) + &format!("{{| {p} "),
            " |}".repeat(DEEP)
        ),
    ] {
        DocParser::new(&text, BaseScope::empty(), false, &mut NoSpans)
            .expect("native parser initialization")
            .parse()
            .unwrap_or_else(|error| panic!("{DEEP}-deep nesting must parse: {}", error.message));
    }
}

#[test]
fn nquads_error_carries_line_and_column() {
    // The third line has a blank-node predicate, which is invalid.
    let text = "<http://ex/s> <http://ex/p> <http://ex/o> .\n\
                <http://ex/s> <http://ex/p> <http://ex/o> .\n\
                <http://ex/s> _:bad <http://ex/o> .\n";
    let e = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        text,
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(3));
    assert!(loc.column.is_some(), "column must be attached");
    // The message no longer embeds the offending raw line text.
    assert!(
        !e.message.contains("_:bad <http://ex/o>"),
        "message must not embed the raw line text, got: {}",
        e.message
    );
}

/// `expect_dot` must report the column of the OFFENDING token, not the token
/// after it. Constructed directly on the cursor because the sequential driver's
/// term loop otherwise consumes every parseable token before `expect_dot` runs.
#[test]
fn expect_dot_column_points_at_offending_token() {
    // `<http://ex/b>` (the token where a `.` was expected) begins at column 15.
    let raw = "<http://ex/a> <http://ex/b>";
    let tokens = tokenize(raw).expect("tokenizes");
    let scope = BaseScope::empty();
    let mut cursor = TokenCursor::new(tokens, raw, 7, &scope);
    cursor.bump().expect("consume subject IRI");
    let e = cursor.expect_dot().expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(7));
    assert_eq!(loc.column, Some(15));
}

/// `term()`'s IRI branch reports the column of the invalid IRI itself, not the
/// following token.
#[test]
fn term_iri_validation_column_points_at_iri() {
    // The object `<relative>` (no scheme) begins at column 29.
    let text = "<http://ex/s> <http://ex/p> <relative> .\n";
    let e = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        text,
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(1));
    assert_eq!(loc.column, Some(29));
    // N-Triples admits no relative reference at ALL, so this is the code that
    // says a base would not help — not `iri-relative-no-base`.
    assert_eq!(e.code, "iri-not-absolute-by-grammar");
    assert!(
        e.message.contains("\"relative\""),
        "message names the reference"
    );
}

/// A bad literal base direction reports the column of the language tag, not the
/// following token.
#[test]
fn langtag_direction_column_points_at_langtag() {
    // The `@en--bad` tag begins at column 32.
    let text = "<http://ex/s> <http://ex/p> \"x\"@en--bad .\n";
    let e = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        text,
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(1));
    assert_eq!(loc.column, Some(32));
    assert!(e.message.contains("invalid literal base direction"));
}

/// A malformed language tag reports the column of the language tag itself.
#[test]
fn langtag_validation_column_points_at_langtag() {
    // The `@toolongprimary` tag begins at column 32 (primary subtag > 8 chars).
    let text = "<http://ex/s> <http://ex/p> \"x\"@toolongprimary .\n";
    let e = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        text,
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(1));
    assert_eq!(loc.column, Some(32));
    assert!(e.message.contains("invalid language tag"));
    // The reason reaches the user, not just the verdict.
    assert_eq!(e.code, "langtag-subtag-length-over-eight");
    let copy = e.clone();
    drop(e);
    let attachments = purrdf_testkit::error_capture::Capture::read(&copy).child("attachments");
    assert!(matches!(
        attachments.field("language_tag"),
        purrdf_hash::error::ErrorValue::Text("toolongprimary")
    ));
    assert_eq!(attachments.child("native_cause").code, copy.code);
}

/// A REFUSAL IS A CLAIM TOO — the N-Triples / N-Quads half.
///
/// The predicate this codec used to apply was its own dialect — a
/// 1-character primary subtag and any run of ≤8-character alphanumeric
/// subtags — with no grammar behind it at all, so `@1` and `@9-9` were
/// interned as language tags while `@x-purrdf-afrikaans`, which this
/// workspace writes, was not.
///
/// It is now held to [`langtag::Profile::ConcreteSyntaxLangtagBounded`],
/// the same profile as the Turtle / TriG parser below and as every other
/// codec in this crate. Both halves are asserted, and the ACCEPT half is
/// the load-bearing one: a line codec tightened to RFC 5646 §2.1 would pass
/// every refusal below and still be a bug, because it would refuse tags
/// this crate's own serializers write.
#[test]
fn line_langtags_are_held_to_the_bounded_terminal_in_both_directions() {
    fn line(tag: &str) -> String {
        format!("<http://ex/s> <http://ex/p> \"x\"@{tag} .\n")
    }
    fn verdict(tag: &str) -> Result<(), RdfDiagnostic> {
        parse_lines_sequential(
            SyntaxProfile::Rdf12,
            &line(tag),
            false,
            1,
            &BaseScope::empty(),
            &mut NoSpans,
        )
        .map(|_| ())
    }

    // (refused, the neighbour one edit away that must still be taken)
    let pairs: &[(&str, &str)] = &[
        // The §2.1 length ceiling, which is the half of this profile that
        // RFC 5646 contributes. `cantbethislong` is the W3C negative syntax
        // test `ntriples-langdir-bad-4`.
        ("cantbethislong", "cantbeth"),
        ("abcdefghi", "abcdefgh"),
        // The ceiling stops at the private-use marker and not before it: an
        // over-long subtag BEFORE the marker is not a private-use subtag.
        ("en-abcdefghi-x-a", "en-abcdefgh-x-a"),
        // The terminal's own shape refusals, which are the half the
        // concrete syntaxes contribute. (A non-alphanumeric cannot be
        // tested here: `LangTag` lexes as `[A-Za-z0-9-]+`, so such a tag
        // never reaches this validator.)
        ("1", "en"),
        ("9-9", "en-9"),
        ("123-456", "abc-456"),
        ("en-", "en"),
        ("-", "en"),
    ];
    for (refused, accepted) in pairs {
        let error = verdict(refused).expect_err("must be refused");
        assert!(
            error.message.contains("invalid language tag"),
            "{refused:?}: {}",
            error.message
        );
        assert!(
            error.code.starts_with("langtag-"),
            "{refused:?} must carry the langtag module's code, got {:?}",
            error.code
        );
        let location = error.location.as_ref().expect("located");
        assert_eq!(location.line, Some(1), "{refused:?} keeps its line");
        assert_eq!(location.column, Some(32), "{refused:?} keeps its column");
        verdict(accepted).unwrap_or_else(|e| panic!("{accepted:?} must parse: {}", e.message));
    }

    for accepted in [
        // Well-formed RFC 5646, which every profile takes.
        "en",
        "en-US",
        "zh-Hans-CN",
        "i-enochian",
        "de-CH-x-phonebk",
        // Private use past the §2.1 eight-character cap: this workspace's
        // own corpora and a downstream project's published family.
        "x-purrdf-english",
        "x-purrdf-afrikaans",
        "x-purrdf-norwegiannynorsk",
        "x-gmeow-norwegiannynorsk",
        // Terminal-only tags. §2.1 has no reading for any of these, and the
        // `LANGTAG` terminal names no production that could refuse them, so
        // a line codec that refused them would be over-refusing input its
        // own Turtle sibling writes. The first two are carried by approved
        // W3C ShEx validation vectors.
        "en-fr-jura",
        "fr-be-fbcl",
        "e",
        "a-DE",
        "en-US-abc",
        "en-Lat1",
        "de-419-DE",
        "en-a234",
        "zh-cmn-yue-nan-hak",
        "en-x",
    ] {
        verdict(accepted).unwrap_or_else(|e| panic!("{accepted:?} must parse: {}", e.message));
    }
}

/// A non-IRI datatype after `^^` reports the column of the datatype token, not
/// the token after it.
#[test]
fn datatype_non_iri_column_points_at_datatype() {
    // The datatype string `"y"` begins at column 34 (right after `^^`).
    let text = "<http://ex/s> <http://ex/p> \"x\"^^\"y\" .\n";
    let e = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        text,
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(1));
    assert_eq!(loc.column, Some(34));
    assert!(e.message.contains("datatype must be an IRI"));
}

/// A relative datatype IRI after `^^` reports the column of the datatype IRI.
#[test]
fn datatype_iri_validation_column_points_at_datatype() {
    // The datatype `<relative>` begins at column 34.
    let text = "<http://ex/s> <http://ex/p> \"x\"^^<relative> .\n";
    let e = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        text,
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(1));
    assert_eq!(loc.column, Some(34));
    assert_eq!(e.code, "iri-not-absolute-by-grammar");
    assert!(
        e.message.contains("\"relative\""),
        "message names the reference"
    );
}

/// An explicit `rdf:langString` datatype after `^^` reports the column of the
/// datatype IRI, not the token after it.
#[test]
fn datatype_rdf_lang_string_column_points_at_datatype() {
    // The datatype IRI begins at column 34.
    let text = "<http://ex/s> <http://ex/p> \"x\"^^\
                <http://www.w3.org/1999/02/22-rdf-syntax-ns#langString> .\n";
    let e = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        text,
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(1));
    assert_eq!(loc.column, Some(34));
    assert!(e.message.contains("RDF language-string datatype"));
}

/// A rejected Turtle document (DocParser path) carries a 1-based `(line, column)`
/// resolved via the shared `LineIndex` over the full source.
#[test]
fn turtle_error_carries_line_and_column() {
    // The unknown prefix `nope:` on the third line must fail with a located error.
    let text = "@prefix ex: <https://example.org/> .\n\
                ex:s ex:p ex:o .\n\
                ex:s ex:p nope:o .\n";
    let e = DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(3));
    assert!(loc.column.is_some(), "column must be attached");
    assert!(
        e.message.contains("unknown prefix"),
        "message keeps the informative reason, got: {}",
        e.message
    );
}

/// A `@base` with a non-absolute IRI (DocParser path) reports the column of the
/// base-IRI token, not the token consumed after it.
#[test]
fn base_directive_column_points_at_relative_iri() {
    // The relative IRI `<relative>` begins at column 7 (right after `@base `).
    let text = "@base <relative> .\n";
    let e = DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(1));
    assert_eq!(loc.column, Some(7));
    // Turtle 6.1 lets a `@base` directive be relative, but only when a base is
    // already in force. With an EMPTY scope there is nothing to resolve against,
    // so the directive itself must be absolute.
    assert_eq!(e.code, "iri-non-absolute-base");
}

/// A malformed language tag on a Turtle literal (DocParser path) reports the
/// column of the language tag, not the following token.
#[test]
fn doc_langtag_column_points_at_langtag() {
    // The `@bad--bad` tag begins at column 32.
    let text = "<http://ex/s> <http://ex/p> \"x\"@bad--bad .\n";
    let e = DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(1));
    assert_eq!(loc.column, Some(32));
    assert!(e.message.contains("invalid literal base direction"));
}

/// A REFUSAL IS A CLAIM TOO — the Turtle / TriG half.
///
/// This path used to validate NOTHING: the lexer's `[A-Za-z0-9-]+` token
/// shape was the entire contract, so `"x"@1` parsed from Turtle while the
/// N-Triples parser in this same file refused it. It is now held to
/// [`langtag::Profile::ConcreteSyntaxLangtagBounded`] — the `LANGTAG`
/// terminal the Turtle grammar spells,
/// `LANGTAG ::= '@' [a-zA-Z]+ ('-' [a-zA-Z0-9]+)*`, plus the §2.1 length
/// ceiling outside private use — which is the SAME profile the line parser
/// above applies.
///
/// Both halves are mandatory here, and the accept half is the load-bearing
/// one: that terminal is looser than RFC 5646 *on purpose*, and approved
/// W3C vectors plus a downstream project's published tags depend on the
/// looseness. Tightening this to §2.1 would pass every refusal assertion
/// below and still be a bug.
#[test]
fn doc_langtags_are_held_to_the_bounded_terminal_in_both_directions() {
    fn verdict(tag: &str) -> Result<(), RdfDiagnostic> {
        let text = format!("<http://ex/s> <http://ex/p> \"x\"@{tag} .\n");
        let resident = DocParser::new(&text, BaseScope::empty(), false, &mut NoSpans)
            .expect("native parser initialization")
            .parse()
            .map(|_| ());
        let mut spans = NoSpans;
        let mut controlled = DocParser::new_in_context(
            &text,
            BaseScope::empty(),
            false,
            &mut spans,
            RunContext::new(Resident, |_| Ok::<_, core::convert::Infallible>(())),
        )
        .unwrap_or_else(|_| panic!("native controlled parser initialization"));
        let controlled = controlled
            .parse_controlled()
            .map(|_| ())
            .map_err(resident_error);
        assert_eq!(
            controlled, resident,
            "native language verdict/diagnostic parity for {tag:?}"
        );
        resident
    }

    // NEWLY REFUSED. Turtle took every one of these before: the first five
    // are garbage the terminal itself excludes, and the last two are over
    // the §2.1 length ceiling this profile keeps. Each keeps its line and
    // column — the tag starts at column 32 on this line.
    for refused in [
        "1",
        "-",
        "9-9",
        "en-",
        "123-456",
        "cantbethislong",
        "abcdefghi",
    ] {
        let Err(error) = verdict(refused) else {
            panic!("{refused:?} must be refused by the `LANGTAG` terminal")
        };
        let attachments = purrdf_testkit::error_capture::Capture::read(&error).child("attachments");
        assert!(
            matches!(attachments.field("language_tag"),purrdf_hash::error::ErrorValue::Text(tag) if tag==refused)
        );
        assert_eq!(attachments.child("native_cause").code, error.code);
        assert!(
            error.message.contains("invalid language tag"),
            "{refused:?}: {}",
            error.message
        );
        assert!(
            error.code.starts_with("langtag-"),
            "{refused:?} must carry the langtag module's code, got {:?}",
            error.code
        );
        let location = error.location.as_ref().expect("located");
        assert_eq!(location.line, Some(1), "{refused:?} keeps its line");
        assert_eq!(location.column, Some(32), "{refused:?} keeps its column");
    }

    // `@en--` is refused one layer earlier: `split_lang_direction` sees a
    // `--` suffix that is neither `ltr` nor `rtl`. Pinned here so that a
    // future reshuffle cannot let it through unnoticed.
    let error = verdict("en--").expect_err("`@en--` must be refused");
    assert!(
        error.message.contains("invalid literal base direction"),
        "{}",
        error.message
    );
    assert_eq!(error.location.as_ref().expect("located").column, Some(32));

    // MUST STILL BE ACCEPTED. The first group is well-formed RFC 5646; the
    // rest is not, and is exactly why this path is held to the terminal
    // rather than to §2.1.
    for accepted in [
        "en",
        "en-US",
        "zh-Hans-CN",
        "i-enochian",
        "de-CH-x-phonebk",
        // RDF 1.2 base-direction forms.
        "en--ltr",
        "en--rtl",
        // Approved W3C ShEx validation vectors, read as `text/turtle`:
        // `jura` and `fbcl` are four ALPHA, and `variant` admits four
        // characters only when the first is a DIGIT.
        "en-fr-jura",
        "fr-be-fbcl",
        // A downstream project's published `x-<project>-<language name>`
        // private-use family, and this workspace's own. The long names run
        // past the eight-character private-use cap and are the common case.
        "x-gmeow-english",
        "x-gmeow-chinese-latn",
        "x-gmeow-norwegiannynorsk",
        "x-purrdf-english",
        "x-purrdf-afrikaans",
        "x-purrdf-norwegiannynorsk",
        // §2.1 has no reading for any of these either, and the terminal
        // names no production that could refuse them.
        "e",
        "a-DE",
        "en-US-abc",
        "en-Lat1",
        "de-419-DE",
        "en-a234",
        "en-x",
    ] {
        verdict(accepted).unwrap_or_else(|e| panic!("{accepted:?} must parse: {}", e.message));
    }
    let private = format!("x-{}", "a".repeat(600));
    assert!(verdict(&private).is_ok());
    assert!(verdict(&format!("{private}--ltr")).is_ok());
    // The last delimiter straddles the reverse bounded scan's first extent.
    // It remains a direction refusal, beside the accepted direction above.
    let error = verdict(&format!("en--{}", "x".repeat(255))).unwrap_err();
    assert!(error.message.contains("invalid literal base direction"));
}

/// The two literal paths in this file agree on EVERY tag, with no residual
/// difference at all.
///
/// This is the assertion the previous arrangement could not make, and its
/// absence was a live defect rather than a nicety. Holding the line parser
/// to RFC 5646 §2.1 and the document parser to the bare `LANGTAG` terminal
/// left a gap between the two acceptance languages, and every serializer in
/// this crate writes a tag out verbatim — so `"a"@fr-be-fbcl` parsed from
/// Turtle, serialized to N-Quads with an exit status of zero, and then
/// failed to re-parse. A file this workspace wrote and could not read.
///
/// Both paths now name [`langtag::Profile::ConcreteSyntaxLangtagBounded`],
/// which carries both corpora's obligations at once: the terminal takes
/// `@en-fr-jura`, and the §2.1 length ceiling refuses `@cantbethislong` as
/// `ntriples-langdir-bad-4` requires. So the table below is asserted
/// against both parsers with no exception list — an exception list here is
/// the bug.
#[test]
fn the_two_literal_paths_agree_on_every_langtag() {
    fn line(tag: &str) -> String {
        format!("<http://ex/s> <http://ex/p> \"x\"@{tag} .\n")
    }
    fn turtle(tag: &str) -> bool {
        DocParser::new(&line(tag), BaseScope::empty(), false, &mut NoSpans)
            .expect("native parser initialization")
            .parse()
            .is_ok()
    }
    fn ntriples(tag: &str) -> bool {
        parse_lines_sequential(
            SyntaxProfile::Rdf12,
            &line(tag),
            false,
            1,
            &BaseScope::empty(),
            &mut NoSpans,
        )
        .is_ok()
    }

    // (tag, must both take it?)
    let table: &[(&str, bool)] = &[
        // Shape refusals, from the terminal.
        ("1", false),
        ("-", false),
        ("9-9", false),
        ("123-456", false),
        ("en-", false),
        // Length refusals, from the §2.1 ceiling. `cantbethislong` is
        // `ntriples-langdir-bad-4`; `cantbeth` is the same shape one
        // character inside the bound, and proves the refusal is about the
        // length.
        ("cantbethislong", false),
        ("abcdefghi", false),
        ("cantbeth", true),
        ("abcdefgh", true),
        // Ordinary tags.
        ("en", true),
        ("en-US", true),
        ("zh-Hans-CN", true),
        ("i-enochian", true),
        ("de-CH-x-phonebk", true),
        // Private use, uncapped, including a downstream project's family.
        ("x-gmeow-english", true),
        ("x-gmeow-chinese-latn", true),
        ("x-gmeow-norwegiannynorsk", true),
        ("x-purrdf-afrikaans", true),
        ("en-x-cantbethislong", true),
        // Terminal-only tags, which approved W3C vectors carry.
        ("en-fr-jura", true),
        ("fr-be-fbcl", true),
        ("de-419-DE", true),
        ("en-Lat1", true),
    ];
    for (tag, accepted) in table {
        assert_eq!(turtle(tag), *accepted, "Turtle verdict on {tag:?}");
        assert_eq!(ntriples(tag), *accepted, "N-Triples verdict on {tag:?}");
    }
}

/// An undeclared prefix in the object position (DocParser path) reports the
/// column of the prefixed name itself, not the following token.
#[test]
fn doc_unknown_prefix_column_points_at_prefixed_name() {
    // The undeclared `ex:o` begins at column 29.
    let text = "<http://ex/s> <http://ex/p> ex:o .\n";
    let e = DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect_err("must fail");
    let loc = e.location.as_ref().expect("has location");
    assert_eq!(loc.line, Some(1));
    assert_eq!(loc.column, Some(29));
    assert!(e.message.contains("unknown prefix"));
}

// ── `'[' ']'` with nothing between the brackets is not a production ───────────
//
// Turtle's `blankNodePropertyList ::= '[' predicateObjectList ']'` has no empty
// alternative, and `ANON ::= '[' WS* ']'` is a terminal, so `[ #` comment
// newline `]` is not a Turtle document. This reader accepted it, and — unlike
// the SPARQL side — it accepted it BOTH before and after the `ANON` scan was
// tightened, because the comment is eaten as trivia either way. The lexer
// change alone would have left this half silently wrong, which is why the
// parser refusal is what closes it.

/// Native collection temporaries die under the original account; the
/// remaining grant covers only constructor state, tokens and emitted rows.
#[test]
fn native_collection_refunds_temporaries_before_publishing_statements() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct Grant(Arc<AtomicUsize>, Arc<AtomicUsize>);
    impl Admission for Grant {
        fn resize(&mut self, bytes: usize) -> Result<(), StorageError> {
            self.0.store(bytes, Ordering::SeqCst);
            self.1.fetch_max(bytes, Ordering::SeqCst);
            Ok(())
        }
    }
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let work = Arc::new(AtomicUsize::new(0));
    let refuse = Arc::new(AtomicUsize::new(usize::MAX));
    let events = Arc::clone(&work);
    let stop = Arc::clone(&refuse);
    let mut source = RunContext::new(Grant(Arc::clone(&live), Arc::clone(&peak)), move |_| {
        let at = events.fetch_add(1, Ordering::SeqCst);
        if at == stop.load(Ordering::SeqCst) {
            Err(7_u8)
        } else {
            Ok(())
        }
    })
    .source(
        concat!(
            "<urn:s> <urn:p> (\"a\" \"b\") .\n",
            "<urn:r> rdf:reifies <<( <urn:s> <urn:p> \"a\" )>> .\n",
            "<urn:r> rdf:reifies <<( <urn:s> <urn:p> \"a\" )>> .\n",
            "<urn:s> <urn:q> <<( <urn:s> <urn:p> \"b\" )>> .\n",
            "<urn:empty> {}\n",
        )
        .as_bytes(),
    )
    .unwrap_or_else(|_| panic!("source acquisition"));
    source.with_text(|text, context| {
        let source_bytes = context.live;
        assert!(
            source_bytes >= text.len(),
            "original source is admitted before parsing"
        );
        let mut collector = NoSpans;
        let mut parser =
            DocParser::new_in_context(text, BaseScope::empty(), true, &mut collector, context)
                .unwrap_or_else(|_| panic!("native parser initialization"));
        let baseline = parser.context.live;
        let statements = parser.parse_controlled().unwrap();
        let mut retained = baseline
            + std::alloc::Layout::array::<Spanned<'_>>(parser.tokens.capacity())
                .unwrap()
                .size()
            + std::alloc::Layout::array::<Statement>(statements.capacity())
                .unwrap()
                .size();
        retained += std::alloc::Layout::array::<Node>(parser.named_graphs.capacity())
            .unwrap()
            .size();
        for graph in &parser.named_graphs {
            retained += node_owned_bytes(graph).unwrap();
        }
        for statement in &statements {
            retained += std::alloc::Layout::array::<Node>(statement.capacity())
                .unwrap()
                .size();
            for node in statement {
                retained += node_owned_bytes(node).unwrap();
            }
        }
        assert_eq!(parser.context.live, retained);
        assert_eq!(live.load(Ordering::SeqCst), retained);

        // The original grant retains every lowered row and term payload;
        // temporary atom/triple indexes are gone before publication.
        let before = work.load(Ordering::SeqCst);
        let lowered = lower_statements_in_context(
            &statements,
            &parser.named_graphs,
            None,
            &mut parser.context,
        )
        .expect("native row lowering");
        let boundaries = work.load(Ordering::SeqCst) - before;
        let row_bytes = std::alloc::Layout::array::<SerQuad>(lowered.quads.capacity())
            .unwrap()
            .size()
            + std::alloc::Layout::array::<SerReifierRow>(lowered.reifiers.capacity())
                .unwrap()
                .size()
            + std::alloc::Layout::array::<usize>(lowered.named_graphs.capacity())
                .unwrap()
                .size();
        let term_bytes = std::alloc::Layout::array::<SerTerm>(lowered.terms.capacity())
            .unwrap()
            .size()
            + lowered
                .terms
                .iter()
                .flat_map(|term| [&term.value, &term.lang, &term.direction])
                .flatten()
                .map(String::capacity)
                .sum::<usize>();
        let annotation_bytes =
            std::alloc::Layout::array::<super::super::ser_model::SerAnnotationRow>(
                lowered.annotations.capacity(),
            )
            .unwrap()
            .size();
        assert_eq!(
            parser.context.live,
            retained + row_bytes + term_bytes + annotation_bytes
        );
        assert_eq!(live.load(Ordering::SeqCst), parser.context.live);

        // The real fold keeps input and pending arrays alive together;
        // only the governed dataset grant survives successful publication.
        let fold_baseline = parser.context.live;
        let before = work.load(Ordering::SeqCst);
        peak.store(fold_baseline, Ordering::SeqCst);
        let (dataset, dataset_bytes) = super::super::parse::dataset_from_text_ser_graph_in_context(
            &lowered,
            None,
            &mut parser.context,
        )
        .expect("original native fold");
        let fold_boundaries = work.load(Ordering::SeqCst) - before;
        type Association = Option<(NativeSourceRow, Option<usize>)>;
        let input_rows = lowered.quads.len()
            + lowered
                .reifiers
                .iter()
                .filter(|(id, _, _)| !lowered.is_self_reifier(*id))
                .count();
        let minimum_input =
            std::alloc::Layout::array::<(super::super::parse::FoldRow, Association)>(input_rows)
                .unwrap()
                .size();
        let minimum_pending = std::alloc::Layout::array::<(
            crate::TermId,
            crate::TermId,
            crate::TermId,
            Option<crate::TermId>,
            Association,
        )>(lowered.quads.len())
        .unwrap()
        .size();
        assert!(
            peak.load(Ordering::SeqCst) >= fold_baseline + minimum_input + minimum_pending,
            "original input and pending buffers overlap under the same grant"
        );
        assert_eq!(
            parser.context.live,
            fold_baseline + dataset_bytes,
            "all fold scratch refunds before result publication"
        );
        assert!(dataset_bytes > 0);
        drop(dataset);
        parser
            .context
            .release(|memory| memory.release_bytes(dataset_bytes))
            .unwrap();
        assert_eq!(parser.context.live, fold_baseline);
        for boundary in 0..fold_boundaries {
            let before = work.load(Ordering::SeqCst);
            refuse.store(before + boundary, Ordering::SeqCst);
            let dataset = super::super::parse::dataset_from_text_ser_graph_in_context(
                &lowered,
                None,
                &mut parser.context,
            );
            assert!(matches!(dataset, Err(ControlledError::Control(7))));
            assert_eq!(
                work.load(Ordering::SeqCst),
                before + boundary + 1,
                "fold cleanup never polls after the first refusal"
            );
            assert_eq!(
                parser.context.live, fold_baseline,
                "partial input/pending buffers and unpublished fold result are released"
            );
            assert_eq!(live.load(Ordering::SeqCst), fold_baseline);
            refuse.store(usize::MAX, Ordering::SeqCst);
        }
        parser
            .context
            .release(|memory| release_lowered_graph_rows(lowered, memory))
            .unwrap();
        assert_eq!(
            parser.context.live, retained,
            "temporary graph rows refund before payload publication"
        );
        for boundary in 0..boundaries {
            let before = work.load(Ordering::SeqCst);
            refuse.store(before + boundary, Ordering::SeqCst);
            let lowered = lower_statements_in_context(
                &statements,
                &parser.named_graphs,
                None,
                &mut parser.context,
            );
            assert!(matches!(lowered, Err(ControlledError::Control(7))));
            assert_eq!(
                work.load(Ordering::SeqCst),
                before + boundary + 1,
                "no callback after first refusal"
            );
            assert_eq!(
                parser.context.live, retained,
                "partial and unpublished native rows are destroyed and refunded"
            );
            assert_eq!(live.load(Ordering::SeqCst), retained);
            refuse.store(usize::MAX, Ordering::SeqCst);
        }
        drop(statements);
        drop(parser);
        assert!(
            live.load(Ordering::SeqCst) >= source_bytes,
            "borrowed parser cannot release the source owner's grant"
        );
    });
    assert!(
        live.load(Ordering::SeqCst) > 0,
        "source still owns the original guard"
    );
    drop(source);
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

/// Parse a Turtle document with no base and no span collection.
fn turtle(text: &str) -> Result<Vec<Statement>, RdfDiagnostic> {
    DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
}

/// The refusal: a bracket pair emptied only by a comment, in subject and in
/// object position.
#[test]
fn a_comment_emptied_bracket_pair_is_not_a_blank_node_property_list() {
    for text in [
        "<http://ex/s> <http://ex/p> [ # c\n ] .\n",
        "[ # c\n ] <http://ex/p> <http://ex/o> .\n",
        "<http://ex/s> <http://ex/p> ( [ # c\n ] ) .\n",
    ] {
        let e = turtle(text).expect_err("`[` `]` with only a comment is not a production");
        assert!(
            e.message.contains("with nothing between them"),
            "{text:?} must be refused by the empty-bracket-pair arm, got: {}",
            e.message
        );
    }
}

/// Every neighbour still parses: the same comment in the same place once the
/// list is populated, the anonymous blank node in each `WS` spelling, and the
/// empty collection.
#[test]
fn the_neighbours_of_the_comment_emptied_bracket_pair_still_parse() {
    for text in [
        "<http://ex/s> <http://ex/p> [ <http://ex/q> <http://ex/o> ] .\n",
        "<http://ex/s> <http://ex/p> [ # c\n <http://ex/q> <http://ex/o> ] .\n",
        "[ <http://ex/q> <http://ex/o> ] <http://ex/p> <http://ex/o> .\n",
        "<http://ex/s> <http://ex/p> [] .\n",
        "<http://ex/s> <http://ex/p> [ ] .\n",
        "<http://ex/s> <http://ex/p> [\t\r\n] .\n",
        "<http://ex/s> <http://ex/p> () .\n",
        "<http://ex/s> <http://ex/p> ( ) .\n",
        "<http://ex/s> <http://ex/p> ( # c\n ) .\n",
    ] {
        turtle(text).unwrap_or_else(|e| panic!("must still parse {text:?}: {}", e.message));
    }
}

/// The tightened `WS` class reaches this reader too — it shares the SPARQL
/// tokenizer — so a NO-BREAK SPACE neither closes an `ANON` nor separates two
/// terms, while its ASCII neighbour does both.
#[test]
fn a_non_ws_space_is_refused_in_turtle_delimiter_position() {
    assert!(
        turtle("<http://ex/s> <http://ex/p> [\u{a0}] .\n").is_err(),
        "U+00A0 is not `WS`, so `[<NBSP>]` is not an ANON"
    );
    turtle("<http://ex/s> <http://ex/p> [ ] .\n").expect("`[ ]` is an ANON");
    // And the mirror: the very same scalar is LAWFUL raw inside `<...>`,
    // because `IRIREF` excludes only `#x00-#x20` and the nine reserved
    // delimiters. The two productions disagree about U+00A0 and both are
    // transcribed exactly, so tightening one must not move the other.
    turtle("<http://ex/s> <http://ex/p> <urn:ex:a\u{a0}b> .\n")
        .expect("U+00A0 is a lawful IRIREF body character");
}

/// A bare `/` in a prefixed-name local part (e.g. `ex:report/shacl/sarif`)
/// must parse as ONE prefixed name and expand to the prefix namespace plus the
/// slash-bearing local, matching purrdf-gts (strict Turtle would need
/// `\/`, but real-world ontologies and fixtures use the bare form).
#[test]
fn turtle_prefixed_name_allows_bare_slash_in_local() {
    let text = "@prefix ex: <https://example.org/vocab/> .\n\
                ex:report/shacl/sarif ex:projection/okf ex:report/shacl/sarif .";
    let statements = DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("parses");
    assert_eq!(statements.len(), 1);
    let nodes = &statements[0];
    assert_eq!(
        nodes[0],
        Node::Iri(
            purrdf_iri::parse("https://example.org/vocab/report/shacl/sarif")
                .expect("fixture IRI parses")
        )
    );
    assert_eq!(
        nodes[1],
        Node::Iri(
            purrdf_iri::parse("https://example.org/vocab/projection/okf")
                .expect("fixture IRI parses")
        )
    );
    assert_eq!(
        nodes[2],
        Node::Iri(
            purrdf_iri::parse("https://example.org/vocab/report/shacl/sarif")
                .expect("fixture IRI parses")
        )
    );
}

/// A prefixed name whose namespace is empty (`@prefix : <> .`) expands to a
/// relative IRI reference that must be resolved against the document base, just like
/// a bare IRIREF. This ensures `@prefix : <> . :knows` and `PREFIX : <base> :knows`
/// name the same absolute IRI.
#[test]
fn turtle_empty_namespace_prefixed_name_resolves_against_base() {
    let text = "@prefix : <> .\n\
                <#a> :knows <#b> .";
    let statements = DocParser::new(
        text,
        rooted_scope("http://example.org/"),
        false,
        &mut NoSpans,
    )
    .expect("native parser initialization")
    .parse()
    .expect("parses");
    assert_eq!(statements.len(), 1);
    let nodes = &statements[0];
    assert_eq!(
        nodes[0],
        Node::Iri(purrdf_iri::parse("http://example.org/#a").expect("fixture IRI parses"))
    );
    assert_eq!(
        nodes[1],
        Node::Iri(purrdf_iri::parse("http://example.org/knows").expect("fixture IRI parses"))
    );
    assert_eq!(
        nodes[2],
        Node::Iri(purrdf_iri::parse("http://example.org/#b").expect("fixture IRI parses"))
    );
}

/// Regression for the lexer trailing-dot bug: `_:y.` at end of statement must
/// tokenize as blank-node label `y` followed by a `Dot` terminator (not label
/// `y.` with no terminator). Proves the fix end-to-end by parsing a document
/// where the same blank node appears once immediately followed by `.` and once
/// followed by whitespace, and asserting both statements resolve to the SAME
/// blank-node identity.
#[test]
fn blank_node_immediately_followed_by_dot_is_same_node_as_later_reference() {
    let text = "@prefix : <https://example.org/> .\n\
                :x :p _:y.\n\
                _:y :q :z .\n";
    let statements = DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("parses");
    assert_eq!(statements.len(), 2, "must yield exactly two triples");

    let first = &statements[0];
    assert_eq!(
        first[0],
        Node::Iri(purrdf_iri::parse("https://example.org/x").expect("fixture IRI parses"))
    );
    assert_eq!(
        first[1],
        Node::Iri(purrdf_iri::parse("https://example.org/p").expect("fixture IRI parses"))
    );
    let Node::Bnode(label_as_object) = &first[2] else {
        panic!("expected blank-node object, got {:?}", first[2]);
    };

    let second = &statements[1];
    let Node::Bnode(label_as_subject) = &second[0] else {
        panic!("expected blank-node subject, got {:?}", second[0]);
    };
    assert_eq!(
        second[1],
        Node::Iri(purrdf_iri::parse("https://example.org/q").expect("fixture IRI parses"))
    );
    assert_eq!(
        second[2],
        Node::Iri(purrdf_iri::parse("https://example.org/z").expect("fixture IRI parses"))
    );

    assert_eq!(
        label_as_object, label_as_subject,
        "the trailing-dot blank node in statement 1 must be the SAME node as \
         the blank node referenced in statement 2"
    );
}

/// The Turtle/TriG `predicateObjectList` grammar makes the item after `;`
/// OPTIONAL (`';' predicateObjectListItem?` in effect), so an interior doubled
/// `;` denotes an empty item between two real ones and must emit no extra triple.
#[test]
fn turtle_doubled_semicolon_interior_emits_no_extra_triple() {
    let text = "<https://example.org/s> a <https://example.org/C> ; ; \
                 <https://example.org/p> <https://example.org/o> .";
    let statements = DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("parses");
    assert_eq!(statements.len(), 2);
}

/// A longer run of consecutive `;` (three in a row) collapses the same way: each
/// extra `;` past the first is just another empty item, never an extra triple.
#[test]
fn turtle_semicolon_run_of_three_emits_no_extra_triples() {
    let text = "<https://example.org/s> <https://example.org/p1> <https://example.org/o1> ; ; ; \
                 <https://example.org/p2> <https://example.org/o2> .";
    let statements = DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("parses");
    assert_eq!(statements.len(), 2);
}

/// A trailing `; ;` before the terminating `.` is the doubled/trailing empty-item
/// form: it must not require (or produce) a following predicate-object pair.
#[test]
fn turtle_trailing_doubled_semicolon_emits_no_extra_triple() {
    let text = "<https://example.org/s> <https://example.org/p> <https://example.org/o> ; ; .";
    let statements = DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("parses");
    assert_eq!(statements.len(), 1);
}

/// The same empty-item rule applies inside a blank-node property list `[ … ]`:
/// a doubled `;` there must parse and yield the same statements as the collapsed
/// (single `;`) form.
#[test]
fn turtle_doubled_semicolon_inside_blank_node_property_list() {
    let collapsed = "<https://example.org/s> <https://example.org/p> \
                      [ <https://example.org/a> <https://example.org/b> ; \
                        <https://example.org/c> <https://example.org/d> ] .";
    let doubled = "<https://example.org/s> <https://example.org/p> \
                    [ <https://example.org/a> <https://example.org/b> ; ; \
                      <https://example.org/c> <https://example.org/d> ] .";
    let expected = DocParser::new(collapsed, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("collapsed parses");
    let actual = DocParser::new(doubled, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("doubled parses");
    assert_eq!(actual, expected);
}

/// The empty-item rule applies inside an RDF 1.2 annotation block `{| … |}` too: a
/// doubled `;` separating two annotation predicate-object pairs must parse and
/// yield IDENTICAL statements (including the minted reifier and its `rdf:reifies`
/// triple) to the same document written with a single `;`.
#[test]
fn turtle_doubled_semicolon_inside_annotation_block() {
    let collapsed = "<https://example.org/s> <https://example.org/p> <https://example.org/o> \
                      {| <https://example.org/a> <https://example.org/b> ; \
                         <https://example.org/c> <https://example.org/d> |} .";
    let doubled = "<https://example.org/s> <https://example.org/p> <https://example.org/o> \
                    {| <https://example.org/a> <https://example.org/b> ; ; \
                       <https://example.org/c> <https://example.org/d> |} .";
    let expected = DocParser::new(collapsed, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("collapsed parses");
    let actual = DocParser::new(doubled, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("doubled parses");
    assert_eq!(actual, expected);
}

/// A trailing `;` inside an annotation block (`{| … ; |}`) is the empty-item form
/// terminated by `Pipe` rather than `Dot`/`RBracket`/`RBrace` — this specifically
/// exercises the `Pipe` branch of the terminator check after the `;` run is drained.
#[test]
fn turtle_trailing_semicolon_inside_annotation_block_before_pipe() {
    let no_trailing = "<https://example.org/s> <https://example.org/p> <https://example.org/o> \
                        {| <https://example.org/a> <https://example.org/b> |} .";
    let trailing = "<https://example.org/s> <https://example.org/p> <https://example.org/o> \
                     {| <https://example.org/a> <https://example.org/b> ; |} .";
    let expected = DocParser::new(no_trailing, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("no-trailing parses");
    let actual = DocParser::new(trailing, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("trailing parses");
    assert_eq!(actual, expected);
}

/// A LEADING empty item is still illegal: `predicate()` runs at the top of the
/// `predicateObjectList` loop before any `;` handling, so a `;` with no preceding
/// predicate-object pair for this subject has no predicate to parse and must error.
#[test]
fn turtle_leading_semicolon_before_any_predicate_is_an_error() {
    let text = "<https://example.org/s> ; <https://example.org/p> <https://example.org/o> .";
    assert!(
        DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
            .expect("native parser initialization")
            .parse()
            .is_err()
    );
}

/// A subject followed immediately by `;` and then `.` (no predicate-object pair at
/// all) is also illegal for the same reason: `predicate()` has nothing to consume.
#[test]
fn turtle_leading_semicolon_with_no_predicate_object_is_an_error() {
    let text = "<https://example.org/s> ; .";
    assert!(
        DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
            .expect("native parser initialization")
            .parse()
            .is_err()
    );
}

/// A LEADING `;` inside a blank-node property list `[ … ]` is also illegal:
/// `predicate()` runs at the top of the `predicateObjectList` loop before any `;`
/// handling, so a `;` with no preceding predicate-object pair inside the blank
/// node has no predicate to parse and must error.
#[test]
fn turtle_leading_semicolon_inside_blank_node_property_list_is_an_error() {
    let text = "<https://example.org/s> <https://example.org/p> \
                 [ ; <https://example.org/a> <https://example.org/b> ] .";
    assert!(
        DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
            .expect("native parser initialization")
            .parse()
            .is_err()
    );
}

/// A LEADING `;` inside an RDF 1.2 annotation block `{| … |}` is also illegal for
/// the same reason: `predicate()` has nothing to consume before the first `;`.
#[test]
fn turtle_leading_semicolon_inside_annotation_block_is_an_error() {
    let text = "<https://example.org/s> <https://example.org/p> <https://example.org/o> \
                 {| ; <https://example.org/a> <https://example.org/b> |} .";
    assert!(
        DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
            .expect("native parser initialization")
            .parse()
            .is_err()
    );
}

/// A DOUBLED trailing `;` before the annotation-block `Pipe` (`{| a b ; ; |}`)
/// must drain the whole run of semicolons and then break on `Pipe`, parsing
/// IDENTICALLY to the no-trailing form — this pairs the `while self.eat(&Token::Semicolon) {}`
/// drain with the `Pipe` terminator, distinct from the single-`;` trailing case.
#[test]
fn turtle_doubled_trailing_semicolon_inside_annotation_block_before_pipe() {
    let no_trailing = "<https://example.org/s> <https://example.org/p> <https://example.org/o> \
                        {| <https://example.org/a> <https://example.org/b> |} .";
    let doubled = "<https://example.org/s> <https://example.org/p> <https://example.org/o> \
                    {| <https://example.org/a> <https://example.org/b> ; ; |} .";
    let expected = DocParser::new(no_trailing, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("no-trailing parses");
    let actual = DocParser::new(doubled, BaseScope::empty(), false, &mut NoSpans)
        .expect("native parser initialization")
        .parse()
        .expect("doubled parses");
    assert_eq!(actual, expected);
}

// ───────────────────────────────────────────────────────────────────────────
// The line grammar's `WS`, on ALL THREE line paths
//
// `WS ::= #x20 | #x9 | #xD | #xA` decides where a statement starts and whether a
// line is blank or a comment, so a document can change MEANING (not merely
// validity) when the test widens. Every vector below is therefore executed on the
// sequential path, the chunk-parallel path and the streaming `LineStreamParser`:
// they are separate call sites, and a fix to one is not a fix to the others.
// ───────────────────────────────────────────────────────────────────────────

/// One path's reading of a document: how many statements it found, or why it
/// refused.
type PathAnswer = Result<usize, RdfDiagnostic>;

/// The three line paths, in the order [`all_line_paths`] reports them.
const LINE_PATHS: [&str; 3] = ["sequential", "chunk-parallel", "line-stream"];

/// Feed `text` to the streaming [`LineStreamParser`] one physical line at a time —
/// exactly as `stream::stream_line_format` drives it — and report the quad count of
/// the graph it froze.
///
/// The lines come from [`physical_lines`], which is the splitter the streaming
/// `LineReader` reproduces over a `Read`; `stream`'s own tests drive the real reader
/// at read granularities down to one byte, so the two halves of that claim are each
/// executed rather than assumed.
fn line_stream_answer(text: &str) -> PathAnswer {
    let mut parser = LineStreamParser::new(NativeRdfFormat::NTriples, BaseScope::empty())?;
    for line in physical_lines(text) {
        parser.push_line(line.text)?;
    }
    Ok(parser.finish().quads.len())
}

/// `text` as read by every N-Triples line path.
///
/// The chunk-parallel path is driven with a 1-byte chunk target, so EVERY line is
/// its own chunk and every line boundary is also a chunk boundary — the geometry
/// most likely to expose a rule that was only ever applied in the buffered lane.
fn all_line_paths(text: &str) -> [PathAnswer; 3] {
    let base = BaseScope::empty();
    [
        parse_lines_sequential(SyntaxProfile::Rdf12, text, false, 1, &base, &mut NoSpans)
            .map(|statements| statements.len()),
        parse_lines_parallel_with_chunk_size(SyntaxProfile::Rdf12, text, false, 1, &base)
            .map(|statements| statements.len()),
        line_stream_answer(text),
    ]
}

/// Every line path reads `text` as exactly `statements` statements.
#[track_caller]
fn every_line_path_accepts(text: &str, statements: usize) {
    for (path, answer) in LINE_PATHS.iter().zip(all_line_paths(text)) {
        let found =
            answer.unwrap_or_else(|e| panic!("{path} must accept {text:?}, refused it: {e:?}"));
        assert_eq!(found, statements, "{path} statement count for {text:?}");
    }
}

/// Every line path refuses `text` with the IDENTICAL diagnostic; that diagnostic is
/// handed back so the caller can pin its message and its column.
#[track_caller]
fn every_line_path_refuses(text: &str) -> RdfDiagnostic {
    let mut answers = all_line_paths(text)
        .into_iter()
        .zip(LINE_PATHS)
        .map(|(answer, path)| match answer {
            Ok(count) => panic!("{path} must refuse {text:?}, read {count} statements"),
            Err(diagnostic) => diagnostic,
        });
    let first = answers.next().expect("three paths");
    for (diagnostic, path) in answers.zip(&LINE_PATHS[1..]) {
        assert_eq!(
            diagnostic, first,
            "{path} must report the sequential diagnostic byte-identically"
        );
    }
    first
}

/// The 1-based (line, column) a located diagnostic names.
#[track_caller]
fn located(diagnostic: &RdfDiagnostic) -> (u64, u32) {
    let location = diagnostic.location.as_ref().expect("located diagnostic");
    (
        location.line.expect("line"),
        location.column.expect("column"),
    )
}

/// The over-refusal side, executed: everything the line grammar DOES admit around
/// whitespace still parses, on all three paths.
///
/// This is the neighbour set for every refusal tightened below. `WS` has four
/// members and all four of them still separate, terminate and indent.
#[test]
fn the_valid_neighbours_of_the_exact_ws_class_still_parse() {
    let plain = "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n";
    every_line_path_accepts(plain, 1);
    // Indented with SPACEs, and with TABs.
    every_line_path_accepts("    <urn:ex:s> <urn:ex:p> <urn:ex:o> .\n", 1);
    every_line_path_accepts("\t\t<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n", 1);
    // Trailing `WS` after the terminator.
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> <urn:ex:o> . \t\n", 1);
    // CRLF line endings (`str::lines` leaves nothing, but a lone trailing `#xD`
    // on an un-terminated final line is `WS` and must still be trimmed).
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> <urn:ex:o> .\r\n", 1);
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> <urn:ex:o> .\r", 1);
    // A file with NO trailing newline.
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> <urn:ex:o> .", 1);
    // A comment line, an INDENTED comment line, a blank line, and a line of
    // nothing but `WS` — four lines, no statements, no error.
    every_line_path_accepts("# a comment\n\t  # an indented comment\n\n \t \n", 0);
    // And all of it at once, still exactly the two statements.
    every_line_path_accepts(
        "# leading comment\r\n\
         \t<urn:ex:s> <urn:ex:p> <urn:ex:o> .\r\n\
         \n\
         \x20\x20# indented comment\n\
         <urn:ex:s2> <urn:ex:p> \"v\" .",
        2,
    );
}

/// U+00A0 INSIDE a token is content, is lawful, and is untouched: this is a rule
/// about the LINE grammar, not about what a literal or an `IRIREF` may hold.
#[test]
fn a_no_break_space_inside_a_token_still_parses() {
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> \"a\u{a0}b\" .\n", 1);
    every_line_path_accepts("<urn:ex:a\u{a0}b> <urn:ex:p> <urn:ex:o> .\n", 1);
    // And the scalar SURVIVES into the term rather than being trimmed out of it.
    let statements = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        "<urn:ex:a\u{a0}b> <urn:ex:p> <urn:ex:o> .\n",
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect("a NO-BREAK SPACE in an IRIREF body is `ucschar` and parses");
    assert_eq!(
        subject_key(&statements[0][0], &mut Memory::new(&mut Resident))
            .expect("resident subject key")
            .as_deref(),
        Some("urn:ex:a\u{a0}b"),
        "the NO-BREAK SPACE must survive verbatim in the resolved IRI"
    );
}

/// A line holding nothing but U+00A0 used to trim to the empty string and be
/// dropped as BLANK. It is not blank — U+00A0 is not `WS` — and it is not a
/// comment, so it is now refused, pointing at the NO-BREAK SPACE itself.
#[test]
fn a_line_of_only_a_no_break_space_is_not_a_blank_line() {
    let diagnostic = every_line_path_refuses(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n\u{a0}\n<urn:ex:s2> <urn:ex:p> <urn:ex:o> .\n",
    );
    assert_eq!(located(&diagnostic), (2, 1));
    assert!(
        diagnostic.message.contains("U+00A0 NO-BREAK SPACE"),
        "the diagnostic must name the offending scalar: {}",
        diagnostic.message
    );
    // The neighbours: the SPACE-only line and the TAB-only line the author almost
    // certainly meant are still blank lines, and the document still parses.
    every_line_path_accepts(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n \n<urn:ex:s2> <urn:ex:p> <urn:ex:o> .\n",
        2,
    );
    every_line_path_accepts(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n\t\n<urn:ex:s2> <urn:ex:p> <urn:ex:o> .\n",
        2,
    );
}

/// A U+00A0 before `#` used to trim away, so the line was read as a COMMENT and
/// everything on it was silently discarded. A comment may open at the line start or
/// after `WS`, and a NO-BREAK SPACE is neither.
#[test]
fn a_no_break_space_before_a_hash_does_not_open_a_comment() {
    let diagnostic = every_line_path_refuses("\u{a0}# this does not open a comment\n");
    assert_eq!(located(&diagnostic), (1, 1));
    assert!(
        diagnostic.message.contains("U+00A0 NO-BREAK SPACE"),
        "the diagnostic must name the offending scalar: {}",
        diagnostic.message
    );
    // The neighbours: a comment at the line start and a comment after real `WS`
    // are both still comments, carrying no statement and raising no error.
    every_line_path_accepts("# this opens a comment\n", 0);
    every_line_path_accepts(" \t# this opens a comment too\n", 0);
    // And a `#` INSIDE a token is still not a comment either way.
    every_line_path_accepts("<urn:ex:s#f> <urn:ex:p> \"a # b\" .\n", 1);
}

/// A LEADING U+FEFF is refused, by name, on every line path — the decision
/// documented at [`parse_one_line`].
#[test]
fn a_leading_byte_order_mark_is_refused_by_name() {
    let diagnostic = every_line_path_refuses("\u{feff}<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n");
    assert_eq!(located(&diagnostic), (1, 1));
    assert!(
        diagnostic
            .message
            .contains("U+FEFF ZERO WIDTH NO-BREAK SPACE"),
        "the diagnostic must name the character: {}",
        diagnostic.message
    );
    // The neighbour: the identical document without the mark parses.
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n", 1);
}

/// A SECOND consecutive U+FEFF is refused under this decision AND would be refused
/// under the strip-exactly-one alternative, so it pins the boundary of the decision
/// rather than restating it.
#[test]
fn a_second_consecutive_byte_order_mark_is_refused() {
    let diagnostic =
        every_line_path_refuses("\u{feff}\u{feff}<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n");
    assert_eq!(located(&diagnostic), (1, 1));
    assert!(
        diagnostic
            .message
            .contains("U+FEFF ZERO WIDTH NO-BREAK SPACE"),
        "the diagnostic must name the character: {}",
        diagnostic.message
    );
}

/// A MID-LINE U+FEFF outside a token is refused as the stray `Word` it lexes into —
/// again under either decision, since no strip rule reaches past a line's head.
#[test]
fn a_mid_line_byte_order_mark_outside_a_token_is_refused() {
    let diagnostic = every_line_path_refuses("<urn:ex:s> \u{feff}<urn:ex:p> <urn:ex:o> .\n");
    assert_eq!(
        located(&diagnostic),
        (1, 12),
        "the column must name the mark, scalar 12 of the line"
    );
    assert!(
        !diagnostic.message.contains("byte order mark"),
        "a mid-line mark is not a byte order mark and must not be called one: {}",
        diagnostic.message
    );
    // The neighbour: U+FEFF INSIDE a token is `ucschar`/literal content, lawful,
    // and still parses — the refusal reaches the line grammar only.
    every_line_path_accepts("<urn:ex:a\u{feff}b> <urn:ex:p> <urn:ex:o> .\n", 1);
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> \"a\u{feff}b\" .\n", 1);
}

/// The neighbour that decides the whole U+FEFF question: it is a LAWFUL name
/// character, and the refusal above must not reach it.
///
/// `PN_CHARS_BASE` includes `[#xFDF0-#xFFFD]`, and `#xFEFF` is inside that range, so
/// U+FEFF is a legal `BLANK_NODE_LABEL` scalar. A blanket ban on the character —
/// the obvious wrong turn when writing the refusal above — would reject this line,
/// which is exactly the over-refusal mirror of the silent re-read. U+00A0, which is
/// in NO name class, is the contrast that shows the two are not interchangeable.
#[test]
fn a_byte_order_mark_inside_a_blank_node_label_is_a_name_character_and_parses() {
    every_line_path_accepts("_:a\u{feff}b <urn:ex:p> <urn:ex:o> .\n", 1);
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> _:a\u{feff}b .\n", 1);
    // A U+FEFF that STARTS the label, right after `_:` — `PN_CHARS_U` admits it in
    // the label's first position too, so the line's first scalar being `_` is what
    // matters, not what follows it.
    every_line_path_accepts("_:\u{feff}b <urn:ex:p> <urn:ex:o> .\n", 1);
    // The contrast: U+00A0 is in no name class, so the same shape is refused.
    let diagnostic = every_line_path_refuses("_:a\u{a0}b <urn:ex:p> <urn:ex:o> .\n");
    assert!(
        diagnostic.message.contains("U+00A0 NO-BREAK SPACE"),
        "the diagnostic must name the offending scalar: {}",
        diagnostic.message
    );
}

/// The Turtle/TriG path answers a leading U+FEFF the same way the line paths
/// do — by name, at (1, 1), with the same verdict it always had.
///
/// Before this, the mark reached [`DocParser::term`] as the `Word` it
/// lawfully lexes into and came back as `unexpected token
/// Some(Word("\u{feff}"))`, which names a token no author typed.
#[test]
fn a_turtle_document_opening_with_a_byte_order_mark_is_refused_by_name() {
    for allow_named_graphs in [false, true] {
        let text = "\u{feff}<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n";
        let diagnostic = DocParser::new(text, BaseScope::empty(), allow_named_graphs, &mut NoSpans)
            .expect("native parser initialization")
            .parse()
            .expect_err("a byte order mark opens no Turtle/TriG production");
        assert_eq!(located(&diagnostic), (1, 1));
        assert!(
            diagnostic
                .message
                .contains("U+FEFF ZERO WIDTH NO-BREAK SPACE"),
            "the diagnostic must name the character: {}",
            diagnostic.message
        );
        // The neighbour: the identical document without the mark parses, so
        // the arm refuses the mark and not the statement after it.
        let statements = DocParser::new(
            &text[3..],
            BaseScope::empty(),
            allow_named_graphs,
            &mut NoSpans,
        )
        .expect("native parser initialization")
        .parse()
        .expect("the same document without the mark is well formed");
        assert_eq!(statements.len(), 1);
    }
}

/// The over-refusal neighbour that decides the whole U+FEFF question on this
/// path too: `#xFEFF` is inside `PN_CHARS_BASE`'s `[#xFDF0-#xFFFD]`, so it is
/// a lawful scalar INSIDE a name, an IRI or a literal — and a `@prefix`
/// directive before a marked statement does not make the mark a mark either.
#[test]
fn a_byte_order_mark_inside_a_turtle_token_is_a_name_character_and_parses() {
    for text in [
        "@prefix ex: <urn:ex:> .\nex:a\u{feff}b ex:p ex:o .\n",
        "_:a\u{feff}b <urn:ex:p> <urn:ex:o> .\n",
        "_:\u{feff}b <urn:ex:p> <urn:ex:o> .\n",
        "<urn:ex:a\u{feff}b> <urn:ex:p> <urn:ex:o> .\n",
        "<urn:ex:s> <urn:ex:p> \"a\u{feff}b\" .\n",
    ] {
        let statements = DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
            .expect("native parser initialization")
            .parse()
            .unwrap_or_else(|e| panic!("U+FEFF is a lawful name scalar: {}", e.message));
        assert_eq!(statements.len(), 1, "{text:?}");
    }
}

/// The Turtle/TriG codec reads its names through the shared scanner, so the
/// `BLANK_NODE_LABEL` and `PN_LOCAL` HEAD classes reach this path too.
///
/// The blank-node half is the one that had teeth: this codec's own writer
/// validates labels with `purrdf_rdf_core::blank_label::is_valid_blank_node_label`,
/// which implements the same production, so a label accepted here and refused
/// there could be read in and never written back out.
#[test]
fn the_name_head_classes_reach_the_turtle_path() {
    let parse = |text: &str| {
        DocParser::new(text, BaseScope::empty(), false, &mut NoSpans)
            .expect("native parser initialization")
            .parse()
    };
    for label in ["-a", ".a", "\u{300}a", "\u{b7}a"] {
        let text = format!("_:{label} <urn:ex:p> <urn:ex:o> .\n");
        assert!(
            parse(&text).is_err(),
            "_:{label} opens no BLANK_NODE_LABEL, and the writer would refuse it"
        );
        assert!(
            !purrdf_core::blank_label::is_valid_blank_node_label(label),
            "egress refuses _:{label}, so ingress must too"
        );
    }
    for local in ["-a", ".a", "\u{300}a"] {
        let text = format!("@prefix ex: <urn:ex:> .\n<urn:ex:s> ex:{local} <urn:ex:o> .\n");
        assert!(parse(&text).is_err(), "ex:{local} opens no PN_LOCAL");
    }
    // The lawful neighbours, each of which the egress validator also accepts.
    for label in ["0a", "_a", "a-b", "a.b", "cafe\u{301}", "a\u{feff}b"] {
        let text = format!("_:{label} <urn:ex:p> <urn:ex:o> .\n");
        assert_eq!(
            parse(&text).expect("a lawful label").len(),
            1,
            "_:{label} is a lawful BLANK_NODE_LABEL"
        );
        assert!(
            purrdf_core::blank_label::is_valid_blank_node_label(label),
            "ingress accepts _:{label}, so egress must too"
        );
    }
    for local in ["", "0a", "_a", ":a", "a-b", "a.b", "%20a", "report/x"] {
        let text = format!("@prefix ex: <urn:ex:> .\n<urn:ex:s> ex:{local} <urn:ex:o> .\n");
        assert_eq!(
            parse(&text).expect("a lawful local name").len(),
            1,
            "ex:{local} is a lawful prefixed name here"
        );
    }
}

/// [`column_in_raw`] and [`parse_one_line`] measure the SAME leading run.
///
/// Nothing else in the crate would notice if they drifted: the parse outcome is
/// unchanged and only the reported column moves, so this is the one place that
/// pins it. The two halves are asserted separately and then against each other.
#[test]
fn the_diagnostic_column_and_the_trim_move_in_lockstep() {
    // Half one — the column's own view of the leading run. `WS` members are part
    // of it; Unicode whitespace that is not `WS` is the first CONTENT scalar.
    assert_eq!(column_in_raw("  <urn:ex:s>", 0), 3);
    assert_eq!(column_in_raw("\t<urn:ex:s>", 0), 2);
    assert_eq!(column_in_raw("\r\n<urn:ex:s>", 0), 3);
    assert_eq!(column_in_raw("\u{a0}<urn:ex:s>", 0), 1);
    assert_eq!(column_in_raw("  \u{a0}<urn:ex:s>", 0), 3);
    assert_eq!(column_in_raw("\u{b}<urn:ex:s>", 0), 1);
    assert_eq!(column_in_raw("\u{c}<urn:ex:s>", 0), 1);
    assert_eq!(column_in_raw("\u{3000}<urn:ex:s>", 0), 1);

    // Half two — the parser's. Two SPACEs then a NO-BREAK SPACE: the refusal must
    // land on scalar 3, the NO-BREAK SPACE, not on the `<` after it.
    let diagnostic = every_line_path_refuses("  \u{a0}<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n");
    assert_eq!(located(&diagnostic), (1, 3));

    // The neighbour: the same indentation without the NO-BREAK SPACE parses, and a
    // refusal further along that line is reported at the right scalar too.
    every_line_path_accepts("  <urn:ex:s> <urn:ex:p> <urn:ex:o> .\n", 1);
    let short = every_line_path_refuses("  <urn:ex:s> <urn:ex:p> .\n");
    assert_eq!(located(&short), (1, 3));
}

// ───────────────────────────────────────────────────────────────────────────
// The line grammar's `EOL`, on ALL THREE line paths
//
// `EOL ::= [#xD#xA]+` decides where one statement ends and the next begins, so a
// splitter that answers it with `str::lines` — `#xA` only, with a `#xD` before it
// absorbed — does not misparse a document, it DROPS statements out of one. Every
// vector below runs on the sequential path, the chunk-parallel path (at a 1-byte
// chunk target, so every line boundary is also a chunk boundary) and the streaming
// parser, and asserts they answer identically.
// ───────────────────────────────────────────────────────────────────────────

/// The defect itself: two statements separated by a LONE `#xD` are two statements.
///
/// `str::lines` treats a lone `#xD` as ordinary text, so the pair arrived as ONE
/// line; the parser then took the tokens up to the first `.` and threw the rest
/// away, so the second statement was lost with exit zero and no diagnostic.
#[test]
fn a_lone_carriage_return_terminates_a_line_on_every_path() {
    every_line_path_accepts(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\r<urn:ex:s2> <urn:ex:p> <urn:ex:o> .\r",
        2,
    );
    // The same pair with no terminator after the last statement.
    every_line_path_accepts(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\r<urn:ex:s2> <urn:ex:p> <urn:ex:o> .",
        2,
    );
    // Three statements, one terminator of each shape.
    every_line_path_accepts(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\r\
         <urn:ex:s2> <urn:ex:p> <urn:ex:o> .\n\
         <urn:ex:s3> <urn:ex:p> <urn:ex:o> .\r\n",
        3,
    );
    // A lone `#xD` also ends a COMMENT, which otherwise swallows the statement
    // after it — the silent-drop shape one layer up from the statement case.
    every_line_path_accepts("# a comment\r<urn:ex:s> <urn:ex:p> <urn:ex:o> .\r", 1);
}

/// `#xD#xA` is ONE terminator, not two: a CRLF document holds no empty line between
/// consecutive statements, and its line NUMBERS are the numbers an editor shows.
///
/// Splitting the pair into two terminators is silent in the statement count (an
/// empty line carries no statement) and loud only here, in the diagnostic: every
/// line after the first would be reported at twice its true number.
#[test]
fn a_crlf_pair_is_one_terminator_not_two() {
    every_line_path_accepts(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\r\n\
         <urn:ex:s2> <urn:ex:p> <urn:ex:o> .\r\n\
         <urn:ex:s3> <urn:ex:p> <urn:ex:o> .\r\n",
        3,
    );
    // An error on the THIRD line of a CRLF document is reported at line 3.
    let diagnostic = every_line_path_refuses(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\r\n\
         <urn:ex:s2> <urn:ex:p> <urn:ex:o> .\r\n\
         <urn:ex:s3> <urn:ex:p> .\r\n",
    );
    assert_eq!(located(&diagnostic), (3, 1));
    // And the same document with LF endings answers identically, which is the
    // property that makes a file portable between editors.
    let lf = every_line_path_refuses(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\n\
         <urn:ex:s2> <urn:ex:p> <urn:ex:o> .\n\
         <urn:ex:s3> <urn:ex:p> .\n",
    );
    assert_eq!(lf, diagnostic, "CRLF and LF must read the SAME document");
}

/// A longer run of `[#xD#xA]` separates two statements exactly as a single
/// terminator does — the `+` in the production — while the 1-based line numbers keep
/// counting PHYSICAL lines, which is what every editor and every diagnostic means.
#[test]
fn a_run_of_terminators_separates_statements_and_still_counts_physical_lines() {
    for separator in ["\r\r", "\n\n", "\r\n\r\n", "\n\r", "\r\n\n\r"] {
        let text = format!(
            "<urn:ex:s> <urn:ex:p> <urn:ex:o> .{separator}<urn:ex:s2> <urn:ex:p> \
             <urn:ex:o> .\n"
        );
        every_line_path_accepts(&text, 2);
    }
    // Two blank lines between the statements: the bad line is document line 4.
    let diagnostic = every_line_path_refuses(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> .\r\n\r\n\r\n<urn:ex:s2> <urn:ex:p> .\r\n",
    );
    assert_eq!(located(&diagnostic), (4, 1));
}

/// A trailing terminator at end of file yields no phantom final line, whatever shape
/// it took, and a document with NO trailing terminator still yields its last line.
#[test]
fn a_trailing_terminator_adds_no_phantom_line() {
    for tail in ["", "\n", "\r", "\r\n"] {
        let text = format!("<urn:ex:s> <urn:ex:p> <urn:ex:o> .{tail}");
        every_line_path_accepts(&text, 1);
    }
    // The empty document, and a document of nothing but terminators.
    for text in ["", "\n", "\r", "\r\n", "\r\n\r\n", "\n\r\n\r"] {
        every_line_path_accepts(text, 0);
    }
}

/// [`physical_lines`] IS `str::lines` on every document that holds no lone `#xD` —
/// which is the whole of the change, stated as a property rather than as a list of
/// examples, so a future edit to the splitter cannot quietly move the LF case too.
#[test]
fn the_splitter_reproduces_str_lines_wherever_no_lone_carriage_return_appears() {
    for text in [
        "",
        "a",
        "a\n",
        "a\nb",
        "a\nb\n",
        "a\r\nb\r\n",
        "a\r\n\r\nb",
        "\n\n\n",
        "a\n\nb\n",
        "no trailing newline",
    ] {
        let split: Vec<&str> = physical_lines(text).map(|line| line.text).collect();
        let expected: Vec<&str> = text.lines().collect();
        assert_eq!(split, expected, "{text:?}");
        // And the partition is exact: every byte is either line content or one of
        // the terminators the splitter measured.
        let total: usize = physical_lines(text)
            .map(|line| line.text.len() + line.terminator)
            .sum();
        assert_eq!(total, text.len(), "{text:?} must partition exactly");
    }
    // The one document where the two DIFFER, which is the defect this splitter
    // exists to fix.
    assert_eq!(
        physical_lines("a\rb").map(|l| l.text).collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    assert_eq!("a\rb".lines().collect::<Vec<_>>(), vec!["a\rb"]);
}

/// A chunk boundary must never fall BETWEEN `#xD` and `#xA`, or a CRLF document
/// would parse into a different number of lines depending on the chunk size — the
/// machine's memory geometry deciding what a document means.
#[test]
fn split_line_chunks_never_splits_a_crlf_pair() {
    let text = "aaa\r\nbb\r\n\r\nccccc\r\nno-trailing-terminator";
    for target in 1..=text.len() + 1 {
        let chunks = split_line_chunks(text, target);
        assert_eq!(chunks.concat(), text, "target {target} must partition");
        for (index, chunk) in chunks.iter().enumerate() {
            if index + 1 == chunks.len() {
                continue;
            }
            assert!(
                chunk.ends_with('\n') || chunk.ends_with('\r'),
                "non-final chunk {chunk:?} (target {target}) must end at a terminator"
            );
            assert!(
                !(chunk.ends_with('\r') && chunks[index + 1].starts_with('\n')),
                "target {target} split a `#xD#xA` pair across chunks {chunk:?}"
            );
        }
        // The invariant that makes the parallel path equal the sequential one:
        // concatenating the chunks' line streams reproduces the document's.
        let per_chunk: Vec<&str> = chunks
            .iter()
            .flat_map(|chunk| physical_lines(chunk).map(|line| line.text))
            .collect();
        let whole: Vec<&str> = physical_lines(text).map(|line| line.text).collect();
        assert_eq!(per_chunk, whole, "target {target} must re-join exactly");
    }
    // A CR-only document has no `#xA` at all: the chunker must still find a
    // boundary, or the parallel path would degenerate to a single chunk.
    let cr_only = "aaa\rbb\r\rccccc\r";
    assert!(
        split_line_chunks(cr_only, 4).len() > 1,
        "a `#xD`-terminated document must still chunk"
    );
}

/// Chunk geometry never changes a CRLF document's parse — asserted at EVERY chunk
/// size, including one byte, so every boundary in the fixture is exercised.
#[test]
fn crlf_chunk_geometry_never_changes_output() {
    let text = "# comment\r\n\r\n<https://e/s> <https://e/p> \"a\" .\r\n\
                <https://e/s> <https://e/p> \"b\"@en <https://e/g> .\r\
                _:b0 <https://e/p> <<( <https://e/x> <https://e/y> <https://e/z> )>> .\r\n";
    let expected = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        text,
        true,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect("sequential");
    assert_eq!(expected.len(), 3, "the fixture holds three statements");
    for target in 1..=text.len() + 1 {
        let actual = parse_lines_parallel_with_chunk_size(
            SyntaxProfile::Rdf12,
            text,
            true,
            target,
            &BaseScope::empty(),
        )
        .expect("parallel parse");
        assert!(
            actual == expected,
            "chunk size {target} must not change the parse"
        );
    }
}

/// Tokens after the statement terminator are REFUSED, naming what was found and
/// where. They used to be discarded silently — a statement a user typed, dropped
/// with exit zero.
#[test]
fn tokens_after_the_terminator_are_refused_not_discarded() {
    let diagnostic = every_line_path_refuses(
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> . <urn:ex:s2> <urn:ex:p> <urn:ex:o> .\n",
    );
    assert_eq!(
        located(&diagnostic),
        (1, 36),
        "the column must name the first leftover token"
    );
    assert!(
        diagnostic.message.contains("urn:ex:s2"),
        "the diagnostic must name what was found: {}",
        diagnostic.message
    );
    // A stray `.` mid-statement ends it early; the remainder is leftover, not lost.
    let early = every_line_path_refuses("<urn:ex:s> <urn:ex:p>. <urn:ex:o> .\n");
    assert!(
        early.message.contains("after the statement terminator"),
        "the diagnostic must say what it is refusing: {}",
        early.message
    );
    // The over-refusal side, executed: everything the grammar DOES allow after the
    // `.` still parses. A comment, `WS`, a `#xD`-terminated line, and (N-Quads) the
    // graph label, which comes BEFORE the terminator and is not leftover at all.
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> <urn:ex:o> . # a comment\n", 1);
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> <urn:ex:o> .\t \n", 1);
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> <urn:ex:o> . # a comment\r", 1);
    let quads = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        "<urn:ex:s> <urn:ex:p> <urn:ex:o> <urn:ex:g> . # a comment\n",
        true,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect("a graph label precedes the terminator and is not leftover");
    assert_eq!(quads.len(), 1);
    assert_eq!(quads[0].len(), 4);
}

/// The over-refusal direction of the `EOL` split: a `#xD` INSIDE a token.
///
/// The productions make this unrepresentable rather than merely unusual —
/// `STRING_LITERAL_QUOTE ::= '"' ([^#x22#x5C#xA#xD] | ECHAR | UCHAR)* '"'` names
/// `#xD` in its exclusion set, and ``IRIREF ::= '<' ([^#x00-#x20<>"{}|^`\] | UCHAR)*
/// '>'`` excludes all of `#x00-#x20` — so a RAW `#xD` between quotes or between
/// angle brackets was ALREADY refused, by the shared lexer, before this splitter
/// existed. Splitting there therefore takes no lawful document away; this test pins
/// that by refusing both shapes, and then executes the spellings that ARE lawful.
#[test]
fn a_carriage_return_inside_a_token_is_not_content_of_that_token() {
    // Refused, on every path, in both token bodies.
    every_line_path_refuses("<urn:ex:s> <urn:ex:p> \"a\rb\" .\n");
    every_line_path_refuses("<urn:ex:a\rb> <urn:ex:p> <urn:ex:o> .\n");
    // The lawful neighbours: the ESCAPED carriage return, which is how the scalar is
    // written into a literal, parses AND survives into the term verbatim.
    every_line_path_accepts("<urn:ex:s> <urn:ex:p> \"a\\rb\" .\n", 1);
    let statements = parse_lines_sequential(
        SyntaxProfile::Rdf12,
        "<urn:ex:s> <urn:ex:p> \"a\\rb\" .\n",
        false,
        1,
        &BaseScope::empty(),
        &mut NoSpans,
    )
    .expect("`\\r` is ECHAR and parses");
    assert_eq!(
        statements[0][2],
        Node::Literal {
            value: "a\rb".to_owned(),
            lang: None,
            direction: None,
            datatype: None,
        },
        "the escape must decode to the scalar, which the splitter never sees"
    );
}
