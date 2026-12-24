// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{PageReadCause, PageSummaryError};
use crate::RdfStoreCapabilities;
use std::fmt;

/// The first structural field that differs from a page's seal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageSummaryField {
    /// Named graphs on the page.
    Graphs,
    /// Occurrences in the base subject position.
    Subject,
    /// Occurrences in the base predicate position.
    Predicate,
    /// Occurrences in the base object position.
    Object,
    /// Reifier occurrences in the reifier table.
    Reifier,
    /// Reifier occurrences in the annotation table.
    Annotation,
    /// Base row counts by named graph.
    GraphBaseRows,
    /// Reifier row counts by named graph.
    GraphReifierRows,
    /// Annotation row counts by named graph.
    GraphAnnotationRows,
    /// Base rows in the default graph.
    DefaultBaseRows,
    /// Reifier rows in the default graph.
    DefaultReifierRows,
    /// Annotation rows in the default graph.
    DefaultAnnotationRows,
    /// Local statistics including source row locations.
    Statistics,
    /// Value intervals for annotation range queries.
    AnnotationValueIntervals,
}

impl PageSummaryField {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Graphs => "graphs",
            Self::Subject => "subject",
            Self::Predicate => "predicate",
            Self::Object => "object",
            Self::Reifier => "reifier",
            Self::Annotation => "annotation",
            Self::GraphBaseRows => "graph_base_rows",
            Self::GraphReifierRows => "graph_reifier_rows",
            Self::GraphAnnotationRows => "graph_annotation_rows",
            Self::DefaultBaseRows => "default_base_rows",
            Self::DefaultReifierRows => "default_reifier_rows",
            Self::DefaultAnnotationRows => "default_annotation_rows",
            Self::Statistics => "statistics",
            Self::AnnotationValueIntervals => "annotation_value_intervals",
        }
    }
}

impl fmt::Display for PageSummaryField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AnnotationValueIntervals => "annotation value intervals",
            field => field.label(),
        })
    }
}

/// Evidence that materialized data differs from its sealed metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageDrift {
    /// Different byte charge.
    ByteCharge {
        /// Value at sealing.
        expected: u64,
        /// Materialized value.
        actual: u64,
    },
    /// Different term count.
    TermCount {
        /// Value at sealing.
        expected: usize,
        /// Materialized value.
        actual: usize,
    },
    /// Different quad count.
    QuadCount {
        /// Value at sealing.
        expected: u64,
        /// Materialized value.
        actual: u64,
    },
    /// Different store capabilities.
    Capabilities {
        /// Flags at sealing.
        expected: RdfStoreCapabilities,
        /// Materialized flags.
        actual: RdfStoreCapabilities,
    },
    /// The translated term at this local index differs from the global term.
    TermValue(usize),
    /// The complete structural comparison found a difference.
    Field(PageSummaryField),
    /// The admission comparison found different summary digests.
    Digest {
        /// Digest at sealing.
        expected: u64,
        /// Materialized digest.
        actual: u64,
        /// First differing field when the detailed comparison is available.
        field: Result<Option<PageSummaryField>, PageSummaryError>,
    },
}

impl fmt::Display for PageDrift {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ByteCharge { expected, actual } => write!(
                f,
                "byte charge changed from sealed {expected} to materialized {actual}"
            ),
            Self::TermCount { expected, actual } => write!(
                f,
                "term count changed from sealed {expected} to materialized {actual}"
            ),
            Self::QuadCount { expected, actual } => write!(
                f,
                "quad count changed from sealed {expected} to materialized {actual}"
            ),
            Self::Capabilities { .. } => f.write_str("page capabilities changed after sealing"),
            Self::TermValue(index) => write!(f, "term value changed at local index {index}"),
            Self::Field(field) => write!(
                f,
                "the summary sealed at construction time does not match the \
                 summary re-derived from the page's current materialized content — the \
                 fields disagree first at `{field}`, and a pruning decision trusting the \
                 sealed summary could skip or misroute rows this page actually holds"
            ),
            Self::Digest {
                expected,
                actual,
                field,
            } => {
                write!(
                    f,
                    "materialized content no longer matches the summary it was sealed with: the sealed \
                     summary digests to {expected:#018x}, the materialized page to {actual:#018x}"
                )?;
                match field {
                    Ok(Some(field)) => write!(f, " (the summaries disagree first at `{field}`)")?,
                    Ok(None) => {}
                    Err(cause) => write!(f, " (summary comparison failed: {cause})")?,
                }
                Ok(())
            }
        }
    }
}
purrdf_hash::error_sources!(PageDrift, patterns Self::Digest { field:Err(cause),.. }=>cause,);
impl purrdf_hash::error::StructuredError for PageDrift {
    purrdf_hash::error_visit! {
        ByteCharge { expected, actual } => "page-drift-byte-charge" {
            "expected" => ByteCount(u128::from(*expected)), "actual" => ByteCount(u128::from(*actual)),
        },
        TermCount { expected, actual } => "page-drift-term-count" {
            "expected" => Unsigned(*expected as u128), "actual" => Unsigned(*actual as u128),
        },
        QuadCount { expected, actual } => "page-drift-quad-count" {
            "expected" => Unsigned(u128::from(*expected)), "actual" => Unsigned(u128::from(*actual)),
        },
        Capabilities { expected, actual } => "page-drift-capabilities" {
            "expected" => Record(expected), "actual" => Record(actual),
        },
        TermValue(index) => "page-drift-term-value" { "local_index" => Unsigned(*index as u128) },
        Field(field) => "page-drift-field" { "field" => Code(field.label()) },
        Digest { expected, actual, field } => "page-drift-digest" {
            "expected" => Unsigned(u128::from(*expected)), "actual" => Unsigned(u128::from(*actual)),
            "field" => Value(match field {
                Ok(Some(field))=>purrdf_hash::error::ErrorValue::Code(field.label()),
                _=>purrdf_hash::error::ErrorValue::Absent,
            }),
            "comparison_error" => Value(match field {
                Err(cause)=>purrdf_hash::error::ErrorValue::Cause(cause),
                Ok(_)=>purrdf_hash::error::ErrorValue::Absent,
            }),
        },
    }
}

/// A provider's own refusal or an independently observed discrepancy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageDataError {
    /// Original provider text.
    Provider(String),
    /// A semantic refusal identified by the provider.
    Native(PageReadCause),
    /// A discrepancy detected while admitting a page.
    Drift(PageDrift),
}
impl fmt::Display for PageDataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Provider(message) => f.write_str(message),
            Self::Native(cause) => fmt::Display::fmt(cause.error(), f),
            Self::Drift(cause) => cause.fmt(f),
        }
    }
}
impl std::error::Error for PageDataError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Drift(cause) => Some(cause),
            Self::Native(cause) => Some(cause.error()),
            Self::Provider(_) => None,
        }
    }
}
impl purrdf_hash::error::StructuredError for PageDataError {
    purrdf_hash::error_visit! {
        Provider(message) => "page-data-provider" { "message" => Message(message) },
        Native(cause) => "page-data-native" {
            "cause" => Value(cause.structured().map_or(purrdf_hash::error::ErrorValue::Absent,purrdf_hash::error::ErrorValue::Cause)),
        },
        Drift(cause) => "page-data-drift" { "cause" => Cause(cause) },
    }
}
