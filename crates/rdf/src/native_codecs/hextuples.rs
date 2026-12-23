// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! First-party HexTuples codec (NDJSON quads serialization).
//!
//! HexTuples is a line-oriented RDF serialization: one JSON array per line, six string
//! fields —
//! `[subject, predicate, value, datatype, language, graph]` — where
//!
//! * `subject` is an IRI or a `_:`-prefixed blank node,
//! * `predicate` is an IRI,
//! * `value` is the object's lexical value (an IRI / `_:` blank for node objects),
//! * `datatype` is the literal datatype IRI, or the sentinel `globalId` (IRI object) /
//!   `localId` (blank-node object),
//! * `language` is the BCP-47 language tag for a language-tagged literal (else empty),
//! * `graph` is the named-graph IRI / `_:` blank (empty for the default graph).
//!
//! Each line is read by [`purrdf_lex::json`] and its strings are written by
//! [`purrdf_lex::json_escape`], the workspace's one JSON reader and string spelling. Emission is byte-deterministic: quads are written in dataset
//! order, one canonical JSON array per line. HexTuples is a CLASSIC quad syntax with no
//! RDF-1.2 triple-term surface: a triple term in a serialize request is a HARD error.

use super::syntax::{
    ClassicRow, ClassicTerm, CodecName, check_absolute_iri, check_language_tag, freeze_classic_rows,
};
use purrdf_core::sink::{TextOut, TextSink};
use purrdf_lex::json_escape::JsonEscapes;
use std::borrow::Cow;
use std::sync::Arc;

use super::codec::RdfCodec;
use super::media_type::NativeRdfFormat;
use super::ser_model::{SerGraph, SerTermKind};
use super::text_parse::LineParseMode;
use crate::{RdfDataset, RdfDiagnostic, RdfLiteral};
use purrdf_core::blank_label::{LabelAlphabet, is_valid_label};
use purrdf_iri::terminals::is_ws;

/// The HexTuples codec: a standalone (non-line-family) [`RdfCodec`] over the
/// line-oriented NDJSON quads syntax. A classic quad syntax with no RDF-1.2 triple-term
/// surface, so it is star-INcapable, and its NDJSON parser carries no span-recording
/// tokenizer.
pub(super) struct HexTuplesCodec;

impl RdfCodec for HexTuplesCodec {
    fn parse(
        &self,
        text: &str,
        // HexTuples has no base directive, so the scope is left EXACTLY as handed in: the
        // base in force at the end of a HexTuples document is the caller's, and this codec
        // says so by touching nothing.
        base: &mut purrdf_iri::BaseScope,
        _mode: LineParseMode,
        census: Option<&mut crate::language_tag_forms::LanguageTagCensus>,
    ) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
        super::parse::catch_codec_panic(NativeRdfFormat::HexTuples, || {
            parse_hextuples_to_dataset(text, base, census)
        })
    }

    fn serialize_into(
        &self,
        graph: &SerGraph,
        out: &mut TextSink<'_>,
    ) -> Result<(), RdfDiagnostic> {
        // Appended row by row. HexTuples is NDJSON — one flat array per line, with no
        // document-scope structure at all — so the writer never needs to know what
        // follows, and nothing is held but the row being written. The ingress side
        // already treats it as line-oriented; this is the egress half of the same fact.
        write_hextuples(graph, out)
    }
}

use purrdf_iri::vocab::rdf::LANG_STRING as RDF_LANG_STRING;
use purrdf_xsd::datatype::XSD_STRING;

/// This codec's name, which its diagnostics lead with.
const HEXTUPLES: CodecName = CodecName("HexTuples");
/// HexTuples datatype sentinel for an IRI object.
const GLOBAL_ID: &str = "globalId";
/// HexTuples datatype sentinel for a blank-node object.
const LOCAL_ID: &str = "localId";

// ───────────────────────────────────────────────────────────────────────────────
// Parse: HexTuples NDJSON → frozen RdfDataset IR (via the shared statement fold)
// ───────────────────────────────────────────────────────────────────────────────

/// Parse HexTuples `text` into a frozen [`RdfDataset`].
pub(super) fn parse_hextuples_to_dataset(
    text: &str,
    base: &purrdf_iri::BaseScope,
    census: Option<&mut crate::language_tag_forms::LanguageTagCensus>,
) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
    let mut parser = HexTuplesStreamParser::new(base.clone());
    for line in text.lines() {
        parser.push_line(line)?;
    }
    parser.finish(census)
}

/// Whether `line` carries no JSON value at all — i.e. holds nothing but the
/// insignificant whitespace JSON itself defines:
///
/// > `ws = *( %x20 / %x09 / %x0A / %x0D )`
///
/// — RFC 8259 §2 *JSON Grammar*. Four code points, and (not by coincidence) the same four
/// that Turtle's `WS` and XML's `S` name, so the single
/// [`purrdf_iri::terminals::is_ws`] transcription answers this production too.
///
/// Deliberately NOT [`str::trim`], which is defined over [`char::is_whitespace`] — the
/// Unicode `White_Space` property, twenty-six scalars — and therefore answers a question
/// JSON did not ask. The difference is a SILENT DROP, not a widening: a line holding
/// nothing but U+00A0 NO-BREAK SPACE trimmed to the empty string and was skipped as
/// BLANK, when it is in fact a line the JSON grammar has no reading for. HexTuples is NDJSON
/// — every non-blank line must be a six-element JSON array — so the only honest answers
/// are "blank" and "invalid JSON", and U+00A0 is not blank by any rule JSON states.
/// This is the same defect, in the same directory, that the line/Turtle front-end's
/// `WS` work removed from `text_parse`; the sibling codec kept its copy.
fn is_blank_json_line(line: &str) -> bool {
    line.as_bytes().iter().all(|&byte| is_ws(byte))
}

#[derive(Debug)]
enum LineError {
    BlankLabel {
        line: u64,
        label: String,
    },
    Json {
        line: u64,
        cause: purrdf_lex::json::Error,
    },
    ExpectedArray {
        line: u64,
        kind: purrdf_lex::json::Kind,
    },
    ExpectedString {
        line: u64,
        index: usize,
        kind: purrdf_lex::json::Kind,
    },
    FieldCount {
        line: u64,
        actual: usize,
    },
}

impl std::fmt::Display for LineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BlankLabel { label, .. } => write!(f, "invalid blank-node identifier {label:?}"),
            Self::Json { line, cause } => write!(f, "line {line}: invalid JSON array: {cause}"),
            Self::ExpectedArray { line, .. } => {
                write!(f, "line {line}: invalid JSON array: expected an array")
            }
            Self::ExpectedString { line, kind, .. } => write!(
                f,
                "line {line}: invalid JSON array: expected a string, found {}",
                kind.name()
            ),
            Self::FieldCount { line, actual } => {
                write!(f, "line {line}: expected 6 fields, found {actual}")
            }
        }
    }
}

purrdf_hash::error_sources!(LineError, patterns Self::Json { cause, .. } => cause);

impl purrdf_hash::error::StructuredError for LineError {
    purrdf_hash::error_visit! {
        BlankLabel {line,label} => "hextuples-blank-label" {"line"=>Unsigned(u128::from(*line)),"label"=>Text(label)},
        Json { line, cause } => "hextuples-json" { "line" => Unsigned(u128::from(*line)), "cause" => Cause(cause) },
        ExpectedArray { line, kind } => "hextuples-expected-array" { "line" => Unsigned(u128::from(*line)), "kind" => Record(kind) },
        ExpectedString { line, index, kind } => "hextuples-expected-string" {
            "line" => Unsigned(u128::from(*line)), "index" => Unsigned(*index as u128), "kind" => Record(kind),
        },
        FieldCount { line, actual } => "hextuples-field-count" { "line" => Unsigned(u128::from(*line)), "actual" => Unsigned(*actual as u128) },
    }
}

/// The six strings of one line's JSON array.
fn line_fields(text: &str, line: u64) -> Result<[String; 6], LineError> {
    let mut value =
        purrdf_lex::json::read(text).map_err(|cause| LineError::Json { line, cause })?;
    let Some(items) = value.as_array_mut() else {
        return Err(LineError::ExpectedArray {
            line,
            kind: value.kind(),
        });
    };
    let fields = std::mem::take(items)
        .into_iter()
        .enumerate()
        .map(|(index, mut item)| match &mut item {
            purrdf_lex::json::Value::String(text) => Ok(std::mem::take(text)),
            other => Err(LineError::ExpectedString {
                line,
                index,
                kind: other.kind(),
            }),
        })
        .collect::<Result<Vec<_>, _>>()?;
    fields
        .try_into()
        .map_err(|fields: Vec<_>| LineError::FieldCount {
            line,
            actual: fields.len(),
        })
}

/// Decode ONE physical HexTuples line, or `None` when the line is blank.
///
/// The one copy of the per-line grammar: both [`parse_hextuples_to_dataset`] (which
/// holds the whole document) and [`HexTuplesStreamParser`] (which never does) call it
/// with the same 1-based `lineno`, so a malformed line produces the same diagnostic
/// whichever way the document arrived.
fn parse_hextuples_line(
    line: &str,
    lineno: u64,
    base: &purrdf_iri::BaseScope,
) -> Result<Option<ClassicRow>, RdfDiagnostic> {
    if is_blank_json_line(line) {
        return Ok(None);
    }
    let [subject, predicate, value, datatype, language, graph] = line_fields(line, lineno)
        .map_err(|cause| super::syntax::with_parse_cause(HEXTUPLES.parse_err(&cause), cause))?;
    let subject = node_term(&subject, base, lineno)?;
    validate_iri(&predicate, base)?;
    let object = object_term(&value, &datatype, &language, base, lineno)?;
    let graph = if graph.is_empty() {
        None
    } else {
        Some(node_term(&graph, base, lineno)?)
    };
    Ok(Some((subject, predicate, object, graph)))
}

/// The HexTuples parser driven ONE LINE AT A TIME, for a caller reading from a `Read`.
///
/// HexTuples is NDJSON: one self-contained JSON array per line, with no cross-line
/// state at all, so a streamed parse is the buffered parse with the source buffer
/// removed. Term interning still happens once, over the accumulated rows in document
/// order, in [`freeze_rows`] — that is the sequential point that fixes every term id,
/// and moving it would change the frozen IR, so it is left exactly where it was.
pub(super) struct HexTuplesStreamParser {
    rows: Vec<ClassicRow>,
    /// The 1-based document line number of the NEXT line to be pushed.
    lineno: u64,
    /// The base in scope, carried for the DIAGNOSTIC only — see [`validate_iri`].
    base: purrdf_iri::BaseScope,
}

impl HexTuplesStreamParser {
    pub(super) fn new(base: purrdf_iri::BaseScope) -> Self {
        Self {
            rows: Vec::new(),
            lineno: 1,
            base,
        }
    }

    /// Feed the next physical line, in document order (without its terminator).
    pub(super) fn push_line(&mut self, line: &str) -> Result<(), RdfDiagnostic> {
        if let Some(row) = parse_hextuples_line(line, self.lineno, &self.base)? {
            self.rows.push(row);
        }
        self.lineno = self.lineno.checked_add(1).ok_or_else(|| {
            RdfDiagnostic::error("native-codec-limit", "source line number exceeds u64::MAX")
        })?;
        Ok(())
    }

    /// Intern and freeze once the stream is exhausted.
    pub(super) fn finish(
        self,
        census: Option<&mut crate::language_tag_forms::LanguageTagCensus>,
    ) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
        freeze_classic_rows(self.rows, LabelAlphabet::BlankNodeLabel, census)
    }
}

/// A subject / graph node: an IRI or a `_:`-prefixed blank node.
fn node_term(
    value: &str,
    base: &purrdf_iri::BaseScope,
    lineno: u64,
) -> Result<ClassicTerm, RdfDiagnostic> {
    if let Some(label) = value.strip_prefix("_:") {
        validate_blank_label(label, lineno)?;
        Ok(ClassicTerm::Blank(label.to_owned()))
    } else {
        validate_iri(value, base)?;
        Ok(ClassicTerm::Iri(value.to_owned()))
    }
}

/// The HexTuples language-field contract: the concrete syntaxes' `LANGTAG`
/// terminal under the RFC 5646 §2.1 eight-character subtag ceiling, decided by
/// [`purrdf_iri::langtag`].
///
/// There was NO contract here before. Field 5 was moved into the literal
/// unexamined whenever field 4 was `rdf:langString`, so this reader admitted
/// `1`, `9-9`, `123-456`, `en-`, `-` and `!!!` — and `en us`, whose embedded
/// space is not expressible in `LANGTAG` at all, which converted to N-Quads with
/// exit 0 and produced a line no parser can read back.
///
/// The profile is [`langtag::Profile::ConcreteSyntaxLangtagBounded`], the one
/// acceptance language every codec in this crate names — `text_parse`'s two
/// parsers, `rdfxml`, `jsonld`'s expander and the term projection in
/// `projections::term` all name the same one. It has to be shared: HexTuples
/// writes whatever `@lang` a dataset carries into field 5 verbatim and every
/// other serializer does the same into its own surface, so a tag one reader
/// takes is a tag the others are handed.
///
/// The failure reports the module's
/// [`langtag::LanguageTagError::diagnostic_code`], so the user learns which
/// production refused, and keeps the `line {lineno}:` prefix this codec's other
/// per-line diagnostics carry — HexTuples is NDJSON, so the line number is the
/// whole of the position information it has (there is no column: the parser is
/// a JSON read over a whole line and records no intra-line span).
fn validate_language_tag(language: &str, lineno: u64) -> Result<(), RdfDiagnostic> {
    check_language_tag(language, |error| {
        format!("HexTuples: line {lineno}: invalid language tag {language:?}: {error}")
    })
    .map_err(|error| error.with_location(crate::RdfLocation::default().with_line(lineno)))
}

/// The object term, keyed by the `datatype` sentinel / IRI and the language field.
///
/// Language and blank-node refusals retain the input line.
fn object_term(
    value: &str,
    datatype: &str,
    language: &str,
    base: &purrdf_iri::BaseScope,
    lineno: u64,
) -> Result<ClassicTerm, RdfDiagnostic> {
    match datatype {
        GLOBAL_ID => {
            validate_iri(value, base)?;
            Ok(ClassicTerm::Iri(value.to_owned()))
        }
        LOCAL_ID => {
            let label = value.strip_prefix("_:").unwrap_or(value);
            validate_blank_label(label, lineno)?;
            Ok(ClassicTerm::Blank(label.to_owned()))
        }
        // The empty-language guard stays where it was: an empty field 5 means "no
        // language", not "a language that is the empty string", and falls through to
        // the datatype arm exactly as before. Validating it would refuse documents
        // that carry no language tag at all.
        RDF_LANG_STRING if !language.is_empty() => {
            validate_language_tag(language, lineno)?;
            Ok(ClassicTerm::Literal(RdfLiteral {
                lexical_form: value.to_owned(),
                datatype: None,
                language: Some(language.to_owned()),
                direction: None,
            }))
        }
        "" | XSD_STRING => Ok(ClassicTerm::Literal(RdfLiteral::simple(value.to_owned()))),
        datatype => {
            validate_iri(datatype, base)?;
            Ok(ClassicTerm::Literal(RdfLiteral::typed(value, datatype)))
        }
    }
}

/// Validate an IRI-position cell against the shared IRI layer.
///
/// HexTuples' row in `FORMATS` sets `admits_relative_iri: false`, so this routes through
/// [`BaseScope::resolve_absolute_only`](purrdf_iri::BaseScope::resolve_absolute_only):
/// a relative reference reports `iri-not-absolute-by-grammar` — the code that says
/// "supplying a base will not help" — and no base is ever applied, because none may be.
///
/// This replaces a hand-rolled check that tested only for the PRESENCE of a `:`, which
/// admitted a `path-noscheme` reference whose first segment merely contained one (RFC-3986
/// §4.2) as though it were absolute, and reported everything else as a generic parse
/// error. TriX and RDF/XML carried the byte-identical check; all three are gone.
///
/// The scope handed in is the CALLER'S, not a locally minted empty one. It is still never
/// applied — `resolve_absolute_only` refuses a relative reference whatever is in scope —
/// but the refusal can now say WHICH base is in scope and that it is deliberately not
/// applied here. The empty stand-in could only say "no base IRI is in scope", which was
/// false for anyone who had passed `--base`, and sent them looking for a dropped
/// parameter instead of at their document.
fn validate_iri(value: &str, base: &purrdf_iri::BaseScope) -> Result<(), RdfDiagnostic> {
    check_absolute_iri(HEXTUPLES, value, base)
}

/// Blank-node label contract for a `_:`-prefixed HexTuples identifier: the same
/// [`LabelAlphabet::BlankNodeLabel`] alphabet this codec EMITS, so every document
/// the HexTuples serializer writes re-parses here.
fn validate_blank_label(label: &str, line: u64) -> Result<(), RdfDiagnostic> {
    if is_valid_label(label, LabelAlphabet::BlankNodeLabel) {
        Ok(())
    } else {
        let label = purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident)
            .string(label)?;
        let cause = LineError::BlankLabel { line, label };
        Err(
            super::syntax::with_parse_cause(HEXTUPLES.parse_err(&cause), cause)
                .with_location(crate::RdfLocation::default().with_line(line)),
        )
    }
}

// ───────────────────────────────────────────────────────────────────────────────
// Serialize: SerGraph → HexTuples NDJSON text (deterministic)
// ───────────────────────────────────────────────────────────────────────────────

/// Serialize a [`SerGraph`] to HexTuples NDJSON text. Quads are emitted in dataset
/// order (one canonical JSON array per line); annotation rows follow as plain triples.
/// A quoted-triple (RDF-1.2) term is a HARD error — HexTuples has no triple-term
/// surface.
fn write_hextuples<W: TextOut + ?Sized>(
    graph: &SerGraph,
    out: &mut W,
) -> Result<(), RdfDiagnostic> {
    for &(s, p, o, g) in &graph.quads {
        if out.failed() {
            return Ok(());
        }
        write_line(out, graph, s, p, o, g)?;
    }
    for &(rid, _, _) in &graph.reifiers {
        if graph.is_self_reifier(rid) {
            continue;
        }
        return Err(HEXTUPLES.serialize_err(
            "cannot serialize an RDF-1.2 reifier binding (no triple-term surface)",
        ));
    }
    for &(r, p, v, g) in &graph.annotations {
        if out.failed() {
            return Ok(());
        }
        write_line(out, graph, r, p, v, g)?;
    }
    Ok(())
}

fn write_line<W: TextOut + ?Sized>(
    out: &mut W,
    graph: &SerGraph,
    s: usize,
    p: usize,
    o: usize,
    g: Option<usize>,
) -> Result<(), RdfDiagnostic> {
    // Every field is a `Cow` borrowed from the term table (or a constant) except the
    // `_:` blank forms, which are the only ones that need building. Each is written
    // straight into the line as a JSON string, so no value tree is built.
    let subject = node_string(graph, s)?;
    let predicate = iri_string(graph, p)?;
    let (value, datatype, language) = object_fields(graph, o)?;
    let graph_field = match g {
        Some(gid) => node_string(graph, gid)?,
        None => Cow::Borrowed(""),
    };
    let fields: [Cow<'_, str>; 6] = [subject, predicate, value, datatype, language, graph_field];
    let mut line =
        String::with_capacity(fields.iter().map(|field| field.len() + 3).sum::<usize>() + 2);
    line.push('[');
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            line.push(',');
        }
        purrdf_lex::json_escape::push_string(&mut line, field, JsonEscapes::ShortForms);
    }
    line.push_str("]\n");
    out.push_str(&line);
    Ok(())
}

/// A node term's HexTuples string: an IRI verbatim, or a `_:`-prefixed blank label.
fn node_string(graph: &SerGraph, tid: usize) -> Result<Cow<'_, str>, RdfDiagnostic> {
    let term = HEXTUPLES.term(graph, tid)?;
    match term.kind {
        SerTermKind::Iri => Ok(Cow::Borrowed(HEXTUPLES.value(term)?)),
        SerTermKind::Bnode => Ok(Cow::Owned(format!("_:{}", HEXTUPLES.value(term)?))),
        other => Err(HEXTUPLES.serialize_err(format!(
            "a subject / graph node must be an IRI or blank node, got {other:?}"
        ))),
    }
}

fn iri_string(graph: &SerGraph, tid: usize) -> Result<Cow<'_, str>, RdfDiagnostic> {
    let term = HEXTUPLES.term(graph, tid)?;
    match term.kind {
        SerTermKind::Iri => Ok(Cow::Borrowed(HEXTUPLES.value(term)?)),
        other => Err(HEXTUPLES.serialize_err(format!("a predicate must be an IRI, got {other:?}"))),
    }
}

/// The `(value, datatype, language)` triplet for an object term.
type ObjectFields<'a> = (Cow<'a, str>, Cow<'a, str>, Cow<'a, str>);

fn object_fields(graph: &SerGraph, tid: usize) -> Result<ObjectFields<'_>, RdfDiagnostic> {
    let term = HEXTUPLES.term(graph, tid)?;
    match term.kind {
        SerTermKind::Iri => Ok((
            Cow::Borrowed(HEXTUPLES.value(term)?),
            Cow::Borrowed(GLOBAL_ID),
            Cow::Borrowed(""),
        )),
        SerTermKind::Bnode => Ok((
            Cow::Owned(format!("_:{}", HEXTUPLES.value(term)?)),
            Cow::Borrowed(LOCAL_ID),
            Cow::Borrowed(""),
        )),
        SerTermKind::Literal => {
            let value = Cow::Borrowed(HEXTUPLES.value(term)?);
            if let Some(language) = &term.lang {
                Ok((
                    value,
                    Cow::Borrowed(RDF_LANG_STRING),
                    Cow::Borrowed(language.as_str()),
                ))
            } else if let Some(datatype) = term.datatype {
                let datatype_iri = HEXTUPLES.value(HEXTUPLES.term(graph, datatype)?)?;
                Ok((value, Cow::Borrowed(datatype_iri), Cow::Borrowed("")))
            } else {
                Ok((value, Cow::Borrowed(XSD_STRING), Cow::Borrowed("")))
            }
        }
        SerTermKind::Triple => Err(HEXTUPLES
            .serialize_err("cannot serialize an RDF-1.2 triple term (no triple-term surface)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_codecs::{parse_dataset, serialize_dataset};
    use crate::{SerializeGraph, datasets_isomorphic};

    fn round_trip_isomorphic(nq: &str) {
        let ds = parse_dataset(nq.as_bytes(), "application/n-quads", None).expect("parse nq");
        let hext = serialize_dataset(&ds, "application/x-hextuples", SerializeGraph::Dataset)
            .expect("serialize hext");
        let reparsed =
            parse_dataset(&hext, "application/x-hextuples", None).expect("re-parse hext");
        assert!(
            datasets_isomorphic(
                &ds,
                &reparsed,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None
                )
            )
            .unwrap(),
            "HexTuples round-trip must be isomorphic; produced:\n{}",
            String::from_utf8_lossy(&hext)
        );
    }

    #[test]
    fn iri_bnode_literal_round_trip() {
        round_trip_isomorphic(concat!(
            "<https://example.org/s> <https://example.org/p> <https://example.org/o> .\n",
            "<https://example.org/s> <https://example.org/lit> \"plain\" .\n",
            "<https://example.org/s> <https://example.org/typed> ",
            "\"42\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n",
            "<https://example.org/s> <https://example.org/lang> \"hi\"@en .\n",
            "_:b0 <https://example.org/p> \"v\" .\n",
        ));
    }

    #[test]
    fn named_graph_round_trip() {
        round_trip_isomorphic(concat!(
            "<https://example.org/s> <https://example.org/p> <https://example.org/o> .\n",
            "<https://example.org/s2> <https://example.org/p> <https://example.org/o2> ",
            "<https://example.org/g> .\n",
        ));
    }

    #[test]
    fn each_line_is_a_six_element_json_array() {
        let nq = "<https://example.org/s> <https://example.org/p> \"v\"@en .\n";
        let ds = parse_dataset(nq.as_bytes(), "application/n-quads", None).expect("parse");
        let bytes =
            serialize_dataset(&ds, "application/x-hextuples", SerializeGraph::Dataset).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let line = text.lines().next().expect("one line");
        let fields = line_fields(line, 1).expect("json array");
        assert_eq!(fields[2], "v");
        assert_eq!(fields[3], RDF_LANG_STRING);
        assert_eq!(fields[4], "en");
        assert_eq!(fields[5], "");
        let malformed = format!("\n{}", line.replace("\"en\"", "\"toolongprimary\""));
        let error =
            parse_dataset(malformed.as_bytes(), "application/x-hextuples", None).unwrap_err();
        assert_eq!(
            error.location.as_deref().and_then(|location| location.line),
            Some(2)
        );
        let attachments = purrdf_testkit::error_capture::Capture::read(&error).child("attachments");
        assert!(matches!(
            attachments.field("language_tag"),
            purrdf_hash::error::ErrorValue::Text("toolongprimary")
        ));
        assert_eq!(
            attachments.child("native_cause").code,
            "langtag-subtag-length-over-eight"
        );
        let malformed = line.replace("https://example.org/s", "_:has space");
        let error =
            parse_dataset(malformed.as_bytes(), "application/x-hextuples", None).unwrap_err();
        let cause = purrdf_testkit::error_capture::Capture::read(&error)
            .child("attachments")
            .child("native_cause");
        assert!(matches!(
            cause.field("label"),
            purrdf_hash::error::ErrorValue::Text("has space")
        ));
    }

    #[test]
    fn output_is_deterministic() {
        let nq = concat!(
            "<https://example.org/s> <https://example.org/p> <https://example.org/o> ",
            "<https://example.org/g> .\n",
            "<https://example.org/a> <https://example.org/b> \"c\" .\n",
        );
        let ds = parse_dataset(nq.as_bytes(), "application/n-quads", None).expect("parse");
        let first =
            serialize_dataset(&ds, "application/x-hextuples", SerializeGraph::Dataset).unwrap();
        let second =
            serialize_dataset(&ds, "application/x-hextuples", SerializeGraph::Dataset).unwrap();
        assert_eq!(
            first, second,
            "HexTuples emission must be byte-deterministic"
        );
    }

    /// One well-formed row, for the blankness vectors below.
    fn row() -> String {
        "[\"https://example.org/s\",\"https://example.org/p\",\
         \"https://example.org/o\",\"globalId\",\"\",\"\"]"
            .to_owned()
    }

    /// A line of nothing but U+00A0 is NOT a blank HexTuples line.
    ///
    /// JSON's insignificant whitespace is `ws = *( %x20 / %x09 / %x0A / %x0D )` (RFC 8259
    /// §2) — four code points — and U+00A0 NO-BREAK SPACE is none of them. `str::trim`
    /// said otherwise, so such a line was silently SKIPPED as blank instead of being
    /// refused as the invalid JSON it is: a row a user wrote, dropped with exit zero.
    #[test]
    fn a_no_break_space_only_line_is_not_a_blank_hextuples_line() {
        let offending = format!("{}\n\u{a0}\n", row());
        let error = parse_dataset(offending.as_bytes(), "application/x-hextuples", None)
            .expect_err("a U+00A0-only line carries no JSON value and is not blank");
        assert_eq!(error.code, "native-codec-parse");
        let cause = purrdf_testkit::error_capture::Capture::read(&error)
            .child("attachments")
            .child("native_cause");
        assert_eq!(cause.code, "hextuples-json");
        assert!(matches!(
            cause.field("line"),
            purrdf_hash::error::ErrorValue::Unsigned(2)
        ));
        assert_eq!(cause.child("cause").code, "json-document");
        assert!(
            error.message.contains("line 2") && error.message.contains("invalid JSON"),
            "the refusal must name the line and what is wrong with it: {}",
            error.message
        );

        // The over-refusal side, executed: every line JSON's `ws` DOES make blank is
        // still blank, so the document still parses and still holds exactly one quad.
        for blank in ["", " ", "\t", " \t ", "\r"] {
            let text = format!("{}\n{blank}\n", row());
            let dataset = parse_dataset(text.as_bytes(), "application/x-hextuples", None)
                .unwrap_or_else(|e| panic!("a {blank:?} line is blank by JSON's `ws`: {e}"));
            assert_eq!(dataset.quads().count(), 1);
        }
    }

    /// U+00A0 INSIDE a JSON string is CONTENT — this is a rule about the line, not about
    /// what a value may hold — and it must reach the frozen dataset verbatim.
    #[test]
    fn a_no_break_space_inside_a_json_string_is_content() {
        let text = "[\"https://example.org/s\",\"https://example.org/p\",\
                    \"a\u{a0}b\",\"http://www.w3.org/2001/XMLSchema#string\",\"\",\"\"]\n";
        let dataset =
            parse_dataset(text.as_bytes(), "application/x-hextuples", None).expect("parse");
        let bytes = serialize_dataset(&dataset, "application/n-quads", SerializeGraph::Dataset)
            .expect("serialize");
        assert!(
            String::from_utf8_lossy(&bytes).contains("a\u{a0}b"),
            "the NO-BREAK SPACE must survive into the literal"
        );
    }
}
