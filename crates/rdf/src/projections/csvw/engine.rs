// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Public CSVW read/validate pipeline.

use std::sync::Arc;

use purrdf_core::{LossLedger, RdfDataset};

use super::super::ProjectionError;
use super::config::CsvwConfig;
use super::input::{CsvwInput, CsvwWarning, CsvwWarningKind};
use super::metadata::load_metadata;
use super::model::CsvwTableGroup;
use super::rdf::table_group_to_rdf;
use super::table::annotate_tables;

/// Result of processing a complete CSVW resource package.
#[derive(Debug, Clone)]
pub struct CsvwReadOutcome {
    /// Fully normalized annotated-table model retained for deterministic writing.
    pub group: CsvwTableGroup,
    /// Normative RDF conversion in the configured standard/minimal mode.
    pub dataset: Arc<RdfDataset>,
    /// Deterministically ordered metadata and cell diagnostics.
    pub warnings: Vec<CsvwWarning>,
    /// Always-computed conversion ledger; normative CSVW conversion is lossless.
    pub loss_ledger: LossLedger,
}

impl CsvwReadOutcome {
    /// Whether no cell/schema validation error was observed.
    ///
    /// Metadata fallback warnings do not by themselves make a table invalid.
    pub fn is_valid(&self) -> bool {
        !self
            .warnings
            .iter()
            .any(|warning| warning.kind == CsvwWarningKind::Validation)
    }
}

/// Parse metadata and tables, validate them, and run the normative RDF mapping.
///
/// # Errors
///
/// Returns a typed hard failure for structurally invalid metadata, missing or
/// malformed resources, ambiguous references, unsafe IRIs/templates, configured
/// resource-limit breaches, or an invalid RDF result. Recommendation-defined
/// recoverable conditions are returned as [`CsvwWarning`] values.
pub fn read_csvw(
    input: &CsvwInput,
    config: &CsvwConfig,
) -> Result<CsvwReadOutcome, ProjectionError> {
    let mut metadata = load_metadata(input, config)?;
    annotate_tables(&mut metadata.group, input, config, &mut metadata.warnings)?;
    metadata.warnings.sort();
    metadata.warnings.dedup();
    let dataset = table_group_to_rdf(&metadata.group, config)?;
    Ok(CsvwReadOutcome {
        group: metadata.group,
        dataset,
        warnings: metadata.warnings,
        loss_ledger: LossLedger::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use purrdf_core::datasets_isomorphic;

    use super::*;
    use crate::{
        CsvwAction, CsvwContext, CsvwMode, CsvwVocabulary, ProjectionLimits, parse_dataset,
    };

    fn config(mode: CsvwMode) -> CsvwConfig {
        CsvwConfig::new(
            "http://example.org/",
            CsvwContext::new("http://www.w3.org/ns/csvw", BTreeMap::new()).expect("context"),
            "http://example.org/package",
            CsvwVocabulary::new(
                "http://www.w3.org/ns/csvw#",
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#",
                "http://www.w3.org/2000/01/rdf-schema#",
                "http://www.w3.org/2001/XMLSchema#",
            )
            .expect("vocabulary"),
            mode,
            ProjectionLimits::new(64, 1_000_000, 4_000_000, 5_000_000, 16).expect("limits"),
            10_000,
        )
        .expect("config")
    }

    #[test]
    fn metadata_resolution_keeps_the_native_reference_error() {
        use std::error::Error;

        let config = config(CsvwMode::Standard);
        let metadata = "http://example.org/metadata.json";
        let read = |base: &str, url: &str| {
            let document = format!(
                r#"{{"@context":["http://www.w3.org/ns/csvw",{{"@base":"{base}"}}],"url":"{url}"}}"#
            );
            let input = CsvwInput::new(
                CsvwAction::Metadata {
                    metadata_iri: metadata.to_owned(),
                },
                BTreeMap::from([
                    (metadata.to_owned(), document.into_bytes()),
                    (
                        "http://example.org/data%20dir/a%20b.csv".to_owned(),
                        b"name\nAlice\n".to_vec(),
                    ),
                ]),
                config.limits(),
            )
            .unwrap();
            read_csvw(&input, &config)
        };
        let base = "data%20dir/";
        let url = "a%20b.csv";
        read(base, url).expect("valid relative base and table URL");
        for (base, url, path) in [("data%2/", url, Some(metadata)), (base, "a%2.csv", None)] {
            let error = read(base, url).expect_err("incomplete percent escape");
            assert_eq!(error.kind(), crate::ProjectionErrorKind::Syntax);
            assert_eq!(error.path(), path);
            assert!(
                error
                    .source()
                    .unwrap()
                    .source()
                    .unwrap()
                    .is::<purrdf_iri::IriError>()
            );
        }
    }

    #[test]
    fn embedded_table_matches_the_normative_standard_mapping() {
        let table = "http://example.org/test.csv";
        let input = CsvwInput::new(
            CsvwAction::Table {
                table_iri: table.to_owned(),
                metadata_iri: None,
            },
            BTreeMap::from([(table.to_owned(), b"name,age\nAlice,42\n".to_vec())]),
            config(CsvwMode::Standard).limits(),
        )
        .expect("input");
        let outcome = read_csvw(&input, &config(CsvwMode::Standard)).expect("CSVW");
        assert_eq!(outcome.warnings, [] as [_; 0]);
        assert!(outcome.loss_ledger.is_empty());
        let expected = parse_dataset(
            br#"@prefix csvw: <http://www.w3.org/ns/csvw#> .
                @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
                @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
                [ a csvw:TableGroup; csvw:table [ a csvw:Table;
                    csvw:url <http://example.org/test.csv>;
                    csvw:row [ a csvw:Row; csvw:rownum 1;
                        csvw:url <http://example.org/test.csv#row=2>;
                        csvw:describes [
                            <http://example.org/test.csv#name> "Alice";
                            <http://example.org/test.csv#age> "42"
                        ]
                    ]
                ] ] ."#,
            "text/turtle",
            Some("http://example.org/"),
        )
        .expect("expected RDF");
        assert!(
            datasets_isomorphic(
                &outcome.dataset,
                &expected,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None
                )
            )
            .unwrap()
        );
    }

    #[test]
    fn column_formats_keep_list_warnings_and_row_identity_across_columns() {
        let metadata_iri = "http://example.org/metadata.json";
        let metadata = br#"{
            "@context":"http://www.w3.org/ns/csvw",
            "url":"http://example.org/items.csv",
            "tableSchema":{"rowTitles":"left","columns":[
                {"name":"left","titles":"left","separator":"|",
                 "datatype":{"base":"token","format":"a+"}},
                {"name":"right","titles":"right","datatype":{"base":"token","format":"b+"}},
                {"name":"extra","virtual":true,"default":"cc",
                 "datatype":{"base":"token","format":"c+"}}
            ]}
        }"#;
        let config = config(CsvwMode::Standard);
        let input = CsvwInput::new(
            CsvwAction::Metadata {
                metadata_iri: metadata_iri.to_owned(),
            },
            BTreeMap::from([
                (metadata_iri.to_owned(), metadata.to_vec()),
                (
                    "http://example.org/items.csv".to_owned(),
                    b"left,right\na|aa,a\na|b,bb\n".to_vec(),
                ),
            ]),
            config.limits(),
        )
        .unwrap();
        let outcome = read_csvw(&input, &config).unwrap();
        assert_eq!(
            outcome
                .warnings
                .iter()
                .map(|w| w.location.as_str())
                .collect::<Vec<_>>(),
            ["row=2,column=2", "row=3,column=1"]
        );
        let rows = &outcome.group.tables[0].rows;
        assert_eq!(rows[0].titles, ["a|aa"]);
        let string = config.vocabulary().xsd("string");
        let token = config.vocabulary().xsd("token");
        assert_eq!(rows[0].cells[1].values[0].datatype, string);
        assert_eq!(rows[1].cells[0].values[0].datatype, token);
        assert_eq!(rows[1].cells[0].values[1].datatype, string);
        assert_eq!(rows[1].cells[1].values[0].datatype, token);
        assert_eq!(rows[1].cells[2].values[0].lexical, "cc");
    }

    #[test]
    fn custom_record_dialect_preserves_quoted_line_data_and_source_numbers() {
        let metadata_iri = "http://example.org/metadata.json";
        let table_iri = "http://example.org/custom.csv";
        let metadata = br#"{
            "@context":"http://www.w3.org/ns/csvw",
            "url":"http://example.org/custom.csv",
            "dialect":{"lineTerminators":"\r","doubleQuote":false},
            "tableSchema":{"columns":[
                {"name":"name","titles":"name"},
                {"name":"note","titles":"note"}
            ]}
        }"#;
        let table = b"name,note\rAlice,\"first\\\" quote\nand\rcontinued\"\rBob,done\r";
        let config = config(CsvwMode::Standard);
        let input = CsvwInput::new(
            CsvwAction::Metadata {
                metadata_iri: metadata_iri.to_owned(),
            },
            BTreeMap::from([
                (metadata_iri.to_owned(), metadata.to_vec()),
                (table_iri.to_owned(), table.to_vec()),
            ]),
            config.limits(),
        )
        .expect("input");

        let outcome = read_csvw(&input, &config).expect("custom CSVW dialect");
        assert!(
            outcome.warnings.is_empty(),
            "unexpected warnings: {:#?}",
            outcome.warnings
        );
        let rows = &outcome.group.tables[0].rows;
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].number, rows[0].source_number), (1, 2));
        assert_eq!((rows[1].number, rows[1].source_number), (2, 3));
        assert_eq!(rows[0].cells[0].string_value, "Alice");
        assert_eq!(
            rows[0].cells[1].string_value,
            "first\" quote\nand\rcontinued"
        );
        assert_eq!(rows[1].cells[1].string_value, "done");
    }

    #[test]
    fn rfc_5646_private_use_language_flows_through_metadata() {
        let metadata_iri = "http://example.org/language-metadata.json";
        let table_iri = "http://example.org/language.csv";
        let metadata = br#"{
            "@context":"http://www.w3.org/ns/csvw",
            "url":"http://example.org/language.csv",
            "tableSchema":{"columns":[{
                "name":"label","titles":"label","lang":"x-private"
            }]}
        }"#;
        let config = config(CsvwMode::Standard);
        let input = CsvwInput::new(
            CsvwAction::Metadata {
                metadata_iri: metadata_iri.to_owned(),
            },
            BTreeMap::from([
                (metadata_iri.to_owned(), metadata.to_vec()),
                (table_iri.to_owned(), b"label\nHello\n".to_vec()),
            ]),
            config.limits(),
        )
        .expect("input");

        let outcome = read_csvw(&input, &config).expect("private-use language tag");
        assert_eq!(outcome.warnings, [] as [_; 0]);
        assert_eq!(
            outcome.group.tables[0].rows[0].cells[0].values[0]
                .language
                .as_deref(),
            Some("x-private")
        );
    }
}
