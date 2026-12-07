// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! PurRDF's first-party, byte-deterministic Parquet bridge.
//!
//! The codec projects an RDF 1.2 [`purrdf_core::DatasetView`] plus a
//! [`purrdf_core::ContentStore`] into the fixed five-table schema exposed by
//! [`schema`]. Its deliberately narrow Parquet subset keeps the implementation
//! wasm-clean and auditable: `INT64`/`BYTE_ARRAY` columns, flat `OPTIONAL` fields,
//! PLAIN values, RLE definition levels, Data Page V2, and UNCOMPRESSED or ZSTD
//! page bodies.
//!
//! No vocabulary is built into this crate. Every IRI is carried from the caller's
//! dataset verbatim.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/columnar.html>
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![doc(
    html_favicon_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![forbid(unsafe_code)]

mod column;
mod compact;
mod dictionary;
pub mod error;
mod files;
mod manifest;
mod options;
mod ordinal;
mod parquet;
#[doc(hidden)]
pub mod plain_bench;
mod projection;
mod reader;
pub mod schema;
mod writer;

pub use dictionary::ProjectionTermGraph;
pub use error::{
    CanonicalReason, ColumnarError, ColumnarSinkError, ColumnarWriteError, CompactReason,
    ConstructionReason, EncodingReason, MetadataReason, PageBodyReason, ProjectionReason,
    ReaderReason, ValueBodyReason, ZstdReason,
};
pub use files::ParquetFiles;
pub use manifest::source_manifest;
pub use options::{
    BloomOptions, ColumnOptions, EncodingPolicy, TableWriteReport, WriteOptions, WriteReport,
};
pub use ordinal::{ColumnarOrdinal, ColumnarOrdinalRead, ColumnarOrdinalValue};
pub use parquet::Compression;
pub use projection::{ColumnarProjection, ProjectionCell, ProjectionRows};
pub use reader::{ColumnarRead, read, read_with_ordinals};
pub use schema::{ColumnSchema, PhysicalType, Repetition, Table, TableSchema};
pub use writer::{
    BlobSource, ColumnarWrite, project, write, write_to, write_with_blob_sources_to,
    write_with_options,
};
