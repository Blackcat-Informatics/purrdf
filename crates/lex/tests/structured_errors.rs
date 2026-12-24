// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Inspect real logical refusals and parser failures without matching their enums.

use purrdf_hash::error::{ErrorValue, ErrorVisitor, StructuredError};
use purrdf_lex::allocation::{CapacityError, CapacitySpace, StorageError};

#[derive(Default)]
struct Fields<'error> {
    entries: Vec<(&'static str, ErrorValue<'error>)>,
    lists: Vec<(Option<&'static str>, usize)>,
    list_ends: usize,
}

struct RefusingRead {
    kind: std::io::ErrorKind,
    interrupted_once: bool,
}

#[test]
fn json_string_extent_refusal_precedes_payload_admission() {
    use purrdf_lex::{
        allocation::{Ceiling, Memory},
        json::{ErrorKind, Limits, Reader, Value},
    };

    let limits = Limits {
        max_string_bytes: 1,
        ..Limits::DEFAULT
    };
    let mut rejected = Reader::new(r#""\u0061\u0062""#, limits);
    let error = rejected
        .read_value_with_memory(&mut Memory::new(&mut Ceiling(0)))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::StringBytes { limit: 1 });
    assert_eq!(error.offset(), 1);

    let mut accepted = Reader::new(r#""\u0061""#, limits);
    let value = accepted
        .read_value_with_memory(&mut Memory::new(&mut Ceiling(1)))
        .unwrap();
    assert_eq!(value, Value::String("a".to_owned()));
}

purrdf_lex::message_error! {
    /// Exercise the exported macro from a downstream crate without the accessor.
    #[derive(Debug)]
    struct CallerMessage;
}
purrdf_lex::message_error! {
    /// Exercise the accessor arm and original Unicode/text preservation.
    #[derive(Debug)]
    struct DetailedCallerMessage, detail;
}

#[test]
fn message_macro_and_debug_refusals_keep_original_borrowed_payloads() {
    use purrdf_testkit::error_capture::Capture;

    let plain = CallerMessage::new("a\n\"b\" 🐈");
    let detailed = DetailedCallerMessage::new("caller context");
    for (error, code, original) in [
        (
            &plain as &dyn StructuredError,
            "message-CallerMessage",
            "a\n\"b\" 🐈",
        ),
        (
            &detailed as &dyn StructuredError,
            "message-DetailedCallerMessage",
            detailed.detail(),
        ),
    ] {
        let captured = Capture::read(error);
        assert_eq!(captured.code, code);
        assert!(matches!(captured.field("detail"), ErrorValue::Message(text) if text == original));
    }
    let storage = purrdf_lex::walk::DebugWriteError::Storage(StorageError::SizeOverflow);
    let captured = Capture::read(&storage);
    assert_eq!(captured.code, "debug-storage");
    assert_eq!(captured.child("cause").code, "storage-size-overflow");
    let format = purrdf_lex::walk::DebugWriteError::Format(core::fmt::Error);
    let captured = Capture::read(&format);
    assert_eq!(captured.code, "debug-format");
    assert_eq!(captured.child("cause").code, "std-format");
}

#[test]
fn record_failures_keep_native_values_names_lists_and_external_messages() {
    use purrdf_lex::json::{
        Value,
        record::{DecodeError, FromJson, Within},
    };
    use purrdf_testkit::error_capture::{Capture, Event};

    let original = Value::String("a\n\"b".to_owned());
    let error = bool::from_json(&original)
        .expect_err("a string is not a boolean")
        .within("a/b~c");
    let record = Capture::read(&error);
    assert!(matches!(
        record.field("pointer"),
        ErrorValue::Text("/a~1b~0c")
    ));
    assert!(matches!(
        record.field("external_message"),
        ErrorValue::Absent
    ));
    let cause = record.child("cause");
    assert_eq!(cause.code, "json-record-invalid-type");
    assert!(matches!(
        cause.field("expected"),
        ErrorValue::Text("a boolean")
    ));
    let found = cause.child("found");
    assert_eq!(found.code, "json-record-found-string");
    assert!(matches!(found.field("value"), ErrorValue::Text("a\n\"b")));

    let error = DecodeError::unknown_variant("unlisted", &["first", "second", "third"]);
    let cause = Capture::read(&error).child("cause");
    assert_eq!(cause.code, "json-record-unknown-variant");
    assert!(matches!(
        cause.events.as_slice(),
        [
            Event::Value(Some("variant"), ErrorValue::Text("unlisted")),
            Event::BeginList(Some("expected"), 3),
            Event::Value(None, ErrorValue::Text("first")),
            Event::Value(None, ErrorValue::Text("second")),
            Event::Value(None, ErrorValue::Text("third")),
            Event::EndList,
        ]
    ));
    let empty = DecodeError::unknown_field("extra", &[]);
    assert!(matches!(
        Capture::read(&empty).child("cause").events.as_slice(),
        [
            Event::Value(Some("field"), ErrorValue::Text("extra")),
            Event::BeginList(Some("expected"), 0),
            Event::EndList,
        ]
    ));
    let external = DecodeError::custom("a genuine external message");
    assert!(matches!(
        Capture::read(&external).field("external_message"),
        ErrorValue::Message("a genuine external message")
    ));
}

#[test]
fn record_json_transport_keeps_original_parser_cause_and_offset() {
    use purrdf_lex::json::{self, record};
    use purrdf_testkit::error_capture::Capture;

    let input = b"\"\\uDEAD\"";
    let original = json::read_slice(input, json::Limits::DEFAULT).expect_err("unpaired surrogate");
    let error = record::from_slice::<String>(input).expect_err("the original document is invalid");
    let parser = Capture::read(&error).child("cause").child("cause");
    assert_eq!(parser.code, "json-document");
    assert!(
        matches!(parser.field("offset"), ErrorValue::ByteCount(offset) if offset == original.offset() as u128)
    );
    assert_eq!(
        parser.child("kind").child("cause").code,
        "json-escape-unpaired-low"
    );
}

impl std::io::Read for RefusingRead {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        if self.interrupted_once {
            self.interrupted_once = false;
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        Err(purrdf_hash::error::io_error(
            self.kind,
            purrdf_testkit::error_capture::CallerRefusal { limit: u128::MAX },
        ))
    }
}

impl<'error> ErrorVisitor<'error> for Fields<'error> {
    fn variant(&mut self, code: &'static str) {
        self.entries.push(("variant", ErrorValue::Code(code)));
    }

    fn value(&mut self, name: Option<&'static str>, value: ErrorValue<'error>) {
        self.entries.push((name.unwrap_or("entry"), value));
    }

    fn begin_list(&mut self, name: Option<&'static str>, length: usize) {
        self.lists.push((name, length));
    }

    fn end_list(&mut self) {
        self.list_ends += 1;
    }

    fn begin_record(&mut self, name: Option<&'static str>, code: &'static str) {
        self.entries
            .push((name.unwrap_or("record"), ErrorValue::Code(code)));
    }

    fn end_record(&mut self) {
        self.entries.push(("record-end", ErrorValue::Absent));
    }
}

#[test]
fn original_capacity_counts_survive_storage_and_json_transport() {
    let widest = CapacityError::check(CapacitySpace::Quads, u128::MAX, u128::MAX - 1)
        .expect_err("the original producer retains all 128 bits");
    let mut wide_fields = Fields::default();
    widest.visit(&mut wide_fields);
    assert!(matches!(
        wide_fields.entries[2],
        ("attempted", ErrorValue::Unsigned(u128::MAX))
    ));
    assert!(
        matches!(wide_fields.entries[3], ("limit", ErrorValue::Unsigned(n)) if n == u128::MAX - 1)
    );
    let capacity = CapacityError::slot(CapacitySpace::GlobalTerms, u64::MAX, u64::MAX)
        .expect_err("the exclusive count exceeds the full-width address space");
    let storage = StorageError::from(capacity);
    let json = purrdf_lex::json::Error::new(purrdf_lex::json::ErrorKind::Storage(storage), 17);
    let mut pending: Vec<&dyn StructuredError> = vec![&json];
    let mut observed = Vec::new();
    while let Some(error) = pending.pop() {
        let mut fields = Fields::default();
        error.visit(&mut fields);
        for (name, value) in fields.entries {
            if let ErrorValue::Cause(cause) = value {
                pending.push(cause);
            } else {
                observed.push((name, value));
            }
        }
    }
    assert_eq!(observed.len(), 8);
    assert!(matches!(
        observed[0],
        ("variant", ErrorValue::Code("json-document"))
    ));
    assert!(matches!(observed[1], ("offset", ErrorValue::ByteCount(17))));
    assert!(matches!(
        observed[2],
        ("variant", ErrorValue::Code("json-storage"))
    ));
    assert!(matches!(
        observed[3],
        ("variant", ErrorValue::Code("storage-capacity"))
    ));
    assert!(matches!(
        observed[4],
        ("variant", ErrorValue::Code("capacity-exceeded"))
    ));
    assert!(matches!(
        observed[5],
        ("space", ErrorValue::Code("rdf-global-terms"))
    ));
    assert!(
        matches!(observed[6], ("attempted", ErrorValue::Unsigned(n)) if n == u128::from(u64::MAX) + 1)
    );
    assert!(matches!(observed[7], ("limit", ErrorValue::Unsigned(n)) if n == u128::from(u64::MAX)));
}

#[test]
fn parser_reports_original_escape_reason_and_byte_offset() {
    let error = purrdf_lex::json::read(r#""\uDC00""#).expect_err("a lone low surrogate is invalid");
    let mut fields = Fields::default();
    error.visit(&mut fields);
    assert_eq!(fields.entries.len(), 3);
    assert!(
        matches!(fields.entries[2], ("offset", ErrorValue::ByteCount(n)) if n == error.offset() as u128)
    );
    let ErrorValue::Cause(kind) = fields.entries[1].1 else {
        panic!("JSON must preserve its typed cause");
    };
    let mut reason = Fields::default();
    kind.visit(&mut reason);
    assert!(matches!(
        reason.entries[0],
        ("variant", ErrorValue::Code("json-invalid-escape"))
    ));
    let ErrorValue::Cause(escape) = reason.entries[1].1 else {
        panic!("the escape reason must remain typed");
    };
    let mut detail = Fields::default();
    escape.visit(&mut detail);
    assert_eq!(detail.entries.len(), 1);
    assert!(matches!(
        detail.entries[0],
        ("variant", ErrorValue::Code("json-escape-unpaired-low"))
    ));
}

#[test]
fn yaml_and_scalar_decoders_publish_native_positions_and_limits() {
    let yaml = purrdf_lex::yaml::read_with(
        "[[0]]",
        purrdf_lex::yaml::Limits {
            max_depth: 1,
            ..purrdf_lex::yaml::Limits::DEFAULT
        },
    )
    .expect_err("the nested sequence exceeds the original depth limit");
    let mut location = Fields::default();
    yaml.visit(&mut location);
    assert_eq!(location.entries.len(), 5);
    assert!(
        matches!(location.entries[2], ("offset", ErrorValue::ByteCount(n)) if n == yaml.offset() as u128)
    );
    assert!(
        matches!(location.entries[3], ("line", ErrorValue::Unsigned(n)) if n == yaml.line() as u128)
    );
    assert!(
        matches!(location.entries[4], ("column", ErrorValue::Unsigned(n)) if n == yaml.column() as u128)
    );
    let ErrorValue::Cause(kind) = location.entries[1].1 else {
        panic!("YAML must retain its original limit refusal");
    };
    let mut limit = Fields::default();
    kind.visit(&mut limit);
    assert!(matches!(
        limit.entries[0],
        ("variant", ErrorValue::Code("yaml-depth-limit"))
    ));
    assert!(matches!(
        limit.entries[1],
        ("limit", ErrorValue::Unsigned(1))
    ));

    // The parser transfers admitted decoded text out of its failed document;
    // original byte coordinates remain absolute across Unicode and CRLF.
    let source = String::from("---\r\n\"é\": 1\r\n\"\\u00e9\": 2");
    let first = source.find('"').unwrap();
    let repeated = source.find("\"\\u00e9\"").unwrap();
    let duplicate = purrdf_lex::yaml::read(&source).unwrap_err();
    assert_eq!(duplicate.offset(), repeated);
    drop(source);
    let purrdf_lex::yaml::ErrorKind::DuplicateKey {
        key,
        first: original,
        repeated: again,
    } = duplicate.kind()
    else {
        panic!("the repeated decoded key is retained");
    };
    assert_eq!((key.as_str(), *original, *again), ("é", first, repeated));
    let captured = purrdf_testkit::error_capture::Capture::read(&duplicate);
    let kind = captured.child("kind");
    assert_eq!(kind.code, "yaml-duplicate-key");
    assert!(matches!(kind.field("key"), ErrorValue::Text(text) if text == "é"));
    assert!(matches!(kind.field("first"), ErrorValue::ByteCount(n) if n == first as u128));
    assert!(matches!(kind.field("repeated"), ErrorValue::ByteCount(n) if n == repeated as u128));

    let off = purrdf_lex::yaml::Limits {
        aliases: false,
        ..purrdf_lex::yaml::Limits::DEFAULT
    };
    for (source, anchor) in [("&naïve x", true), ("*naïve", false), ("&", true)] {
        let error = purrdf_lex::yaml::read_with(source, off).unwrap_err();
        let purrdf_lex::yaml::ErrorKind::Alias {
            anchor: actual,
            name,
        } = error.kind()
        else {
            panic!("disabled policy precedes name grammar and lookup");
        };
        assert_eq!(*actual, anchor);
        assert_eq!(
            &source[name.start..name.end],
            if source == "&" { "" } else { "naïve" }
        );
        let captured = purrdf_testkit::error_capture::Capture::read(&error);
        assert_eq!(captured.child("kind").code, "yaml-alias-disabled");
        assert!(matches!(
            captured.child("kind").child("name").field("start"),
            ErrorValue::ByteCount(1)
        ));
    }
    assert!(purrdf_lex::yaml::read("&naïve x").is_ok());
    assert!(purrdf_lex::yaml::read("[&naïve x, *naïve]").is_ok());

    for (source, code, valid) in [
        (r#""\uD800""#, "yaml-escape", r#""\uD7FF""#),
        ("'unfinished", "yaml-unfinished-quote", "'finished'"),
        ("\"unfinished", "yaml-unfinished-quote", "\"finished\""),
        ("[{}", "yaml-unfinished-flow", "[{}]"),
        ("[{", "yaml-unfinished-flow", "[{}]"),
        ("[] trailing", "yaml-trailing-content", "[] # trailing"),
        (
            "a: [] trailing",
            "yaml-trailing-content",
            "a: [] # trailing",
        ),
        ("[]\n{}", "yaml-trailing-content", "[]\n---\n{}"),
        (
            "[]\n... trailing",
            "yaml-trailing-content",
            "[]\n... # trailing",
        ),
    ] {
        let limits = purrdf_lex::yaml::StreamLimits {
            core: purrdf_lex::yaml::Limits::DEFAULT,
            max_documents: 4,
            max_input_bytes: 1024,
            max_allocation_bytes: 1 << 20,
        };
        // End-marker validation is a stream obligation; the legacy single-read
        // door deliberately reports its earlier multiple-document refusal.
        let error = if source.contains("...") {
            purrdf_lex::yaml::read_stream(source, limits).unwrap_err()
        } else {
            purrdf_lex::yaml::read(source).unwrap_err()
        };
        let captured = purrdf_testkit::error_capture::Capture::read(&error);
        assert_eq!(captured.child("kind").code, code, "{source}");
        match error.kind() {
            purrdf_lex::yaml::ErrorKind::Escape { span } => {
                assert_eq!(&source[span.start..span.end], r"\uD800");
            }
            purrdf_lex::yaml::ErrorKind::UnfinishedQuote { quote, span } => {
                assert_eq!(*quote, source.chars().next().unwrap());
                assert_eq!((span.start, span.end), (0, source.len()));
            }
            purrdf_lex::yaml::ErrorKind::UnfinishedFlow { opener, expected } => {
                assert_eq!(
                    &source[opener.start..opener.end],
                    if source == "[{" { "{" } else { "[" }
                );
                assert_eq!(*expected, if source == "[{" { '}' } else { ']' });
                assert_eq!(error.offset(), source.len());
            }
            purrdf_lex::yaml::ErrorKind::TrailingContent { span, context } => {
                assert_eq!(span.start, error.offset());
                let expected = if source.contains("...") {
                    purrdf_lex::yaml::TrailingContext::EndMarker
                } else if source.starts_with("a:") {
                    purrdf_lex::yaml::TrailingContext::Node
                } else {
                    purrdf_lex::yaml::TrailingContext::Document
                };
                assert_eq!(*context, expected);
            }
            _ => panic!("the native grammar category is preserved"),
        }
        // The multi-document neighbour uses the existing stream door.
        assert!(
            purrdf_lex::yaml::read_stream(valid, limits).is_ok(),
            "{valid}"
        );
    }

    let percent = purrdf_lex::percent::decode("%G0").expect_err("not a hexadecimal pair");
    let crockford = purrdf_lex::crockford::parse_u128("x").expect_err("not 26 digits");
    let uchar = purrdf_lex::terminals::decode_uchar(br"\uD800")
        .expect_err("a surrogate is not a Unicode scalar");
    let cases: [(&dyn StructuredError, &str); 3] = [
        (&percent, "percent-malformed"),
        (&crockford, "crockford-length"),
        (&uchar, "uchar-not-a-scalar"),
    ];
    for (error, expected) in cases {
        let mut fields = Fields::default();
        error.visit(&mut fields);
        assert!(
            matches!(fields.entries[0], ("variant", ErrorValue::Code(code)) if code == expected)
        );
        match expected {
            "percent-malformed" => assert!(matches!(
                fields.entries[1],
                ("offset", ErrorValue::ByteCount(0))
            )),
            "crockford-length" => assert!(matches!(
                fields.entries[1],
                ("found", ErrorValue::ByteCount(1))
            )),
            _ => assert_eq!(fields.entries.len(), 1),
        }
    }
}

#[test]
fn diagnostic_inspection_retains_typed_arguments_and_optional_detail() {
    use purrdf_lex::diagnostic::{DiagnosticParameter, DiagnosticPresentation, DiagnosticValue};
    use purrdf_testkit::error_capture::{Capture, Event};

    let detail = DiagnosticPresentation::new("example-detail", "detail", vec![])
        .expect("a fixed template without arguments");
    let presentation = DiagnosticPresentation::new(
        "example-count",
        "count {count}",
        vec![DiagnosticParameter::new(
            "count",
            DiagnosticValue::Unsigned(u64::MAX),
        )],
    )
    .expect("the named counter exists")
    .with_detail(detail)
    .expect("one detail level is allowed");
    let fields = Capture::read(&presentation);
    assert_eq!(fields.code, "diagnostic-presentation");
    assert!(matches!(
        fields.field("message_id"),
        ErrorValue::Code("example-count")
    ));
    assert!(matches!(
        fields.events[1],
        Event::BeginList(Some("parameters"), 1)
    ));
    let Event::Value(None, ErrorValue::Record(parameter)) = fields.events[2] else {
        panic!("the list must retain structured parameters");
    };
    assert!(matches!(fields.events[3], Event::EndList));
    let argument = Capture::read(parameter);
    assert!(matches!(argument.field("name"), ErrorValue::Text("count")));
    let counter = argument.child("value");
    assert!(matches!(counter.field("value"), ErrorValue::Unsigned(n) if n == u128::from(u64::MAX)));
    let secondary = fields.child("detail");
    assert!(matches!(
        secondary.events[1],
        Event::BeginList(Some("parameters"), 0)
    ));
    assert!(matches!(secondary.events[2], Event::EndList));
    assert!(matches!(secondary.field("detail"), ErrorValue::Absent));
}

#[test]
fn xml_namespace_producers_retain_typed_reasons_and_existing_messages() {
    use purrdf_lex::xml::{Document, XML_NAMESPACE, XMLNS_NAMESPACE};

    let cases = [
        (
            "<a xmlns:xmlns='https://example.org/'/>".to_owned(),
            "xml-xmlns-prefix-declaration",
            "the `xmlns` prefix cannot be declared",
        ),
        (
            "<a xmlns:xml='https://example.org/'/>".to_owned(),
            "xml-prefix-namespace-mismatch",
            "the `xml` prefix may be bound only to the XML namespace",
        ),
        (
            format!("<a xmlns:x='{XML_NAMESPACE}'/>"),
            "xml-namespace-prefix-mismatch",
            "only `xml` may be bound to the XML namespace",
        ),
        (
            format!("<a xmlns='{XML_NAMESPACE}'/>"),
            "xml-namespace-prefix-mismatch",
            "only `xml` may be bound to the XML namespace",
        ),
        (
            format!("<a xmlns:x='{XMLNS_NAMESPACE}'/>"),
            "xml-xmlns-namespace-declaration",
            "the xmlns namespace cannot be declared",
        ),
        (
            "<xmlns:a/>".to_owned(),
            "xml-xmlns-element-prefix",
            "an element cannot have the `xmlns` prefix",
        ),
    ];
    for (text, expected, message) in cases {
        let error = Document::parse(&text).expect_err("a reserved namespace is refused");
        assert_eq!(
            error.kind().to_string(),
            format!("reserved namespace misuse: {message}")
        );
        let mut document = Fields::default();
        error.visit(&mut document);
        assert!(
            matches!(document.entries[2], ("offset", ErrorValue::ByteCount(n)) if n == error.offset() as u128)
        );
        let ErrorValue::Cause(kind) = document.entries[1].1 else {
            panic!("XML must retain its typed kind");
        };
        let mut refusal = Fields::default();
        kind.visit(&mut refusal);
        assert!(matches!(
            refusal.entries[0],
            ("variant", ErrorValue::Code("xml-reserved-namespace"))
        ));
        let ErrorValue::Cause(reason) = refusal.entries[1].1 else {
            panic!("namespace refusals must retain the producer's reason");
        };
        let mut reason_fields = Fields::default();
        reason.visit(&mut reason_fields);
        assert_eq!(reason_fields.entries.len(), 1);
        assert!(
            matches!(reason_fields.entries[0], ("variant", ErrorValue::Code(code)) if code == expected)
        );
    }
}

#[test]
fn html_inspection_preserves_reference_ranges_and_destination_refusal() {
    use purrdf_lex::html::{Mode, resolution_layout, resolve_preallocated, resolve_strict};

    let diagnostics =
        resolve_strict("a&#0;b", Mode::Text).expect_err("a null reference is diagnosed");
    assert_eq!(diagnostics.len(), 1);
    let mut diagnostic = Fields::default();
    diagnostics[0].visit(&mut diagnostic);
    assert!(matches!(
        diagnostic.entries[2],
        ("source_start", ErrorValue::ByteCount(1))
    ));
    assert!(matches!(
        diagnostic.entries[3],
        ("source_end", ErrorValue::ByteCount(5))
    ));
    let ErrorValue::Cause(kind) = diagnostic.entries[1].1 else {
        panic!("HTML must retain the standard reference classification");
    };
    let mut classification = Fields::default();
    kind.visit(&mut classification);
    assert!(matches!(
        classification.entries[0],
        ("variant", ErrorValue::Code("null-character-reference"))
    ));

    let layout = resolution_layout("&#65;", Mode::Text).expect("a finite reference");
    let refusal = resolve_preallocated("&#65;", Mode::Text, layout, String::new(), vec![], vec![])
        .expect_err("the original caller destination has no capacity");
    let mut destination = Fields::default();
    refusal.visit(&mut destination);
    assert_eq!(destination.entries.len(), 1);
    assert!(matches!(
        destination.entries[0],
        ("variant", ErrorValue::Code("html-destination-capacity"))
    ));
}

#[test]
fn cbor_reader_preserves_original_io_category_and_depth_limit() {
    use purrdf_lex::cbor::{Limits, decode, read_from};

    let error = read_from(
        &mut RefusingRead {
            kind: std::io::ErrorKind::PermissionDenied,
            interrupted_once: false,
        },
        Limits::DEFAULT,
    )
    .expect_err("the actual caller's reader refuses");
    let mut outer = Fields::default();
    error.visit(&mut outer);
    assert!(matches!(
        outer.entries[2],
        ("offset", ErrorValue::ByteCount(0))
    ));
    let ErrorValue::Cause(kind) = outer.entries[1].1 else {
        panic!("the CBOR document must retain its typed refusal");
    };
    let mut refusal = Fields::default();
    kind.visit(&mut refusal);
    assert!(matches!(
        refusal.entries[0],
        ("variant", ErrorValue::Code("cbor-io"))
    ));
    let ErrorValue::Cause(original) = refusal.entries[1].1 else {
        panic!("the native I/O refusal must retain its original cause");
    };
    let mut native = Fields::default();
    original.visit(&mut native);
    let ErrorValue::Record(category) = native.entries[1].1 else {
        panic!("the native I/O category must remain a typed record");
    };
    let mut io = Fields::default();
    category.visit(&mut io);
    assert!(matches!(
        io.entries[1],
        ("name", ErrorValue::Code("permission-denied"))
    ));
    assert!(
        matches!(io.entries[2], ("native_discriminant", ErrorValue::Unsigned(n)) if n == std::io::ErrorKind::PermissionDenied as u128)
    );

    let error = decode(&[0x81, 0], Limits { max_depth: 0 })
        .expect_err("the original depth limit refuses the outer array");
    let mut document = Fields::default();
    error.visit(&mut document);
    let ErrorValue::Cause(kind) = document.entries[1].1 else {
        panic!("the caller's limit must remain structured");
    };
    let mut depth = Fields::default();
    kind.visit(&mut depth);
    assert!(matches!(
        depth.entries[0],
        ("variant", ErrorValue::Code("cbor-depth-limit"))
    ));
    assert!(matches!(
        depth.entries[1],
        ("limit", ErrorValue::Unsigned(0))
    ));
}

#[test]
fn cbor_stream_and_sequence_keep_original_native_causes() {
    use purrdf_lex::cbor::{Limits, decode_sequence, decode_sequence_checked, read_from};
    use purrdf_testkit::error_capture::Capture;
    use std::io::Read as _;
    for (prefix, kind, interrupted_once) in [
        (vec![], std::io::ErrorKind::Other, false),
        (vec![0x43, 1], std::io::ErrorKind::Other, false),
        (vec![], std::io::ErrorKind::UnexpectedEof, false),
        (vec![], std::io::ErrorKind::Other, true),
    ] {
        let error = {
            let mut reader = std::io::Cursor::new(prefix).chain(RefusingRead {
                kind,
                interrupted_once,
            });
            read_from(&mut reader, Limits::DEFAULT)
                .expect_err("the terminal reader failure is not clean EOF")
        };
        let retained = error.clone();
        let original = std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<purrdf_hash::error::IoFailure>()
            .unwrap();
        let copied = std::error::Error::source(&retained)
            .unwrap()
            .downcast_ref::<purrdf_hash::error::IoFailure>()
            .unwrap();
        assert!(core::ptr::eq(original.original(), copied.original()));
        assert_eq!(original.kind(), kind);
        assert!(error.to_string().contains("read failed:"));
        drop(error);
        let fields = Capture::read(&retained).child("kind");
        assert_eq!(fields.code, "cbor-io");
        let io = fields.child("cause");
        assert_eq!(io.code, "std-io");
        assert!(matches!(io.field("message"), ErrorValue::Absent));
        let caller = io.child("cause").child("cause");
        assert_eq!(caller.code, "caller-refused");
        assert!(matches!(
            caller.field("limit"),
            ErrorValue::Unsigned(u128::MAX)
        ));
    }
    assert!(
        read_from(&mut std::io::empty(), Limits::DEFAULT)
            .unwrap()
            .is_none()
    );
    let bytes = [0x01, 0x5a];
    let decoded = decode_sequence_checked(&bytes, Limits::DEFAULT);
    assert_eq!(
        decoded.items,
        vec![(0, purrdf_lex::cbor::Value::from(1_u8))]
    );
    let error = *decoded.failure.unwrap();
    assert_eq!(
        decode_sequence(&bytes, Limits::DEFAULT),
        (decoded.items, Some(1))
    );
    let fields = Capture::read(&error);
    assert_eq!(fields.code, "cbor-sequence-refusal");
    assert!(matches!(fields.field("offset"), ErrorValue::ByteCount(1)));
    let cause = fields.child("cause");
    assert!(matches!(cause.field("offset"), ErrorValue::ByteCount(1)));
    assert_eq!(cause.child("kind").code, "cbor-truncated");
    assert!(
        std::error::Error::source(&error)
            .unwrap()
            .is::<purrdf_lex::cbor::DecodeError>()
    );
}
