// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The parse-only census records exact written variants without changing RDF identity.

use purrdf_rdf::{
    LanguageTagForms, SerializeGraph, parse_dataset,
    parse_dataset_from_reader_with_language_tag_forms, parse_dataset_with_language_tag_forms,
    serialize_dataset,
};

fn counts(forms: LanguageTagForms) -> (u64, u64, u64) {
    (forms.lower, forms.upper, forms.mixed)
}

fn assert_counts(source: &str, media: &str, expected: (u64, u64, u64)) {
    let (dataset, forms) = parse_dataset_with_language_tag_forms(source.as_bytes(), media, None)
        .expect("buffered observed parse");
    let (streamed, streaming_forms) =
        parse_dataset_from_reader_with_language_tag_forms(source.as_bytes(), media, None)
            .expect("reader observed parse");
    assert_eq!(counts(forms), expected, "buffered: {media}");
    assert_eq!(streaming_forms, forms, "reader: {media}");
    let original = parse_dataset(source.as_bytes(), media, None).expect("ordinary parse");
    let nquads = |dataset| {
        serialize_dataset(dataset, "application/n-quads", SerializeGraph::Dataset)
            .expect("serialize normalized dataset")
    };
    assert_eq!(nquads(&*original), nquads(&*dataset));
    assert_eq!(nquads(&*original), nquads(&*streamed));
}

#[test]
fn zero_single_and_repeated_written_variants_are_distinct_from_occurrences() {
    let s = "<https://example.org/s>";
    let p = "<https://example.org/p>";
    let a = "<https://example.org/a>";
    let b = "<https://example.org/b>";
    for (object, expected) in [(r#""hello""#, (0, 0, 0)), (r#""hello"@EN"#, (0, 1, 0))] {
        let document = format!("{s} {p} {object} {a} .\n{s} {p} {object} {b} .\n");
        assert_counts(&document, "application/n-quads", expected);
    }
    let document = format!(
        "{s} {p} \"hello\"@en-us {a} .\n{s} {p} \"hello\"@EN-US {a} .\n\
         {s} {p} \"hello\"@eN-US {a} .\n{s} {p} \"hello\"@en-Us {a} .\n\
         {s} {p} \"hello\"@eN-US {b} .\n{s} {p} \"hello\"@eN-US--ltr {b} .\n",
    );
    assert_counts(&document, "application/n-quads", (1, 1, 3));
}

#[test]
fn classic_xml_and_hex_tuple_codecs_report_written_tags() {
    let xml = format!(
        r#"<rdf:RDF xmlns:rdf="{}" xmlns:e="https://example.org/">
          <rdf:Description rdf:about="https://example.org/s" xml:lang="en">
            <e:p>word</e:p><e:p xml:lang="EN">word</e:p><e:p>word</e:p>
          </rdf:Description>
        </rdf:RDF>"#,
        purrdf_iri::vocab::rdf::NS,
    );
    let trix = concat!(
        r#"<TriX xmlns="http://www.w3.org/2004/03/trix/trix-1/"><graph>"#,
        r#"<triple><uri>https://example.org/s</uri><uri>https://example.org/p</uri><plainLiteral xml:lang="en">word</plainLiteral></triple>"#,
        r#"<triple><uri>https://example.org/s</uri><uri>https://example.org/p</uri><plainLiteral xml:lang="EN">word</plainLiteral></triple>"#,
        "</graph></TriX>",
    );
    let hex = ["en", "EN", "en"].map(|tag| {
        format!(
            "[\"https://example.org/s\",\"https://example.org/p\",\"word\",\"{}\",\"{tag}\",\"\"]\n",
            purrdf_iri::vocab::rdf::LANG_STRING,
        )
    }).concat();
    for (source, media) in [
        (xml.as_str(), "application/rdf+xml"),
        (trix, "application/trix"),
        (&hex, "application/x-hextuples"),
    ] {
        assert_counts(source, media, (1, 1, 0));
    }
}

#[test]
fn linked_data_observes_used_language_spellings_before_value_deduplication() {
    let json = r#"{
      "@context": {
        "@language": "eN-us",
        "p": "https://example.org/p",
        "typed": {"@id": "https://example.org/t", "@language": "EN-us"},
        "unused": {"@id": "https://example.org/u", "@language": "ZZ"},
        "labels": {"@id": "https://example.org/l", "@container": "@language"}
      },
      "@id": "https://example.org/s",
      "p": ["word", {"@value": "word", "@language": "EN-US"},
        {"@value": "word", "@language": "en-US"},
        {"@value": "word", "@language": "en-us"}],
      "typed": "other",
      "labels": {"eN-US": "map", "EN-us": [null, "map"], "@none": "plain", "xx": null},
      "https://example.org/json": {
        "@type": "@json", "@value": {"@value": "ignored", "@writtenLanguage": "ZZ"}
      }
    }"#;
    for media in ["application/ld+json", "application/ld+yaml"] {
        assert_counts(json, media, (1, 1, 5));
    }
}

/// An equivalent definition replaces the written spelling, not the
/// protected meaning. An explicit opt-out cannot unprotect the term.
#[test]
fn equivalent_protected_redefinition_updates_only_the_written_language() {
    let json = r#"{
      "@context": [
        {"p": {"@id": "https://example.org/p", "@language": "en", "@protected": true}},
        {"p": {"@id": "https://example.org/p", "@language": "EN", "@protected": false}}
      ],
      "@id": "https://example.org/s",
      "p": "value"
    }"#;
    for media in ["application/ld+json", "application/ld+yaml"] {
        assert_counts(json, media, (0, 1, 0));
        let conflicting = json.replacen(
            r#""@protected": false}}"#,
            r#""@protected": false}}, {"p": {"@id": "https://example.org/p", "@language": "fr"}}"#,
            1,
        );
        let error = parse_dataset_with_language_tag_forms(conflicting.as_bytes(), media, None)
            .expect_err("the original protected definition remains in force");
        assert!(error.message.contains("cannot be redefined"), "{error}");
    }
}
