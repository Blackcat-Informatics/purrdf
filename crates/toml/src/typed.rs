// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Application-model mapping for TOML configurations.
//!
//! A document maps to a record or text-keyed map. The original TOML table
//! declarations and comments do not choose the application's model shape.
//! Missing keys are absent fields, which the application mapping can default
//! to `None`. Encoding a missing option omits its record field. TOML has
//! no null spelling for a map entry, an array element or a present option.
//!
//! Enums use the external representation of
//! [`ExternalEnumWriter`](purrdf_model::ExternalEnumWriter): a unit variant is
//! its name as a string, and any other variant is a table with one key, the
//! variant name, whose value is the payload. A document root is a table, so a
//! root enum value must be a variant with a payload.
//!
//! Fresh output uses deterministic key order. It preserves semantic table and
//! array values rather than their source presentation.

use purrdf_hash::error::{ErrorValue, ErrorVisitor, StructuredError};
use purrdf_lex::allocation::{Ceiling, Memory, StorageError};
use purrdf_model::{Codec, ModelError, ModelPath, Sink};

use crate::{Bounds, parse};

mod read;
mod temporal;
mod write;

pub use read::Reader;
pub use temporal::{LocalDate, LocalDateTime, LocalTime, OffsetDateTime};
pub use write::Writer;

/// A TOML codec with explicit limits and no source identifier or vocabulary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Toml {
    bounds: Bounds,
}

impl Toml {
    /// Construct a codec with these input and output limits.
    #[must_use]
    pub const fn new(bounds: Bounds) -> Self {
        Self { bounds }
    }
}

impl Default for Toml {
    fn default() -> Self {
        Self::new(Bounds::standard())
    }
}

impl Codec for Toml {
    type Reader<'codec, 'de> = Reader;
    type Writer<'codec, 'out, S: Sink + ?Sized + 'out> = Writer<'out, S>;

    fn reader(&self, input: &[u8]) -> Result<Reader, ModelError> {
        let (_, (nodes, _, _)) = parse::parse_bytes(input, self.bounds)
            .map_err(|cause| ModelError::malformed(&ModelPath::root(), "TOML document", cause))?;
        Ok(Reader::new(nodes, self.bounds.max_model_bytes))
    }

    fn writer<'out, S: Sink + ?Sized + 'out>(
        &self,
        sink: &'out mut S,
    ) -> Result<Writer<'out, S>, ModelError> {
        Ok(Writer::new(sink, self.bounds))
    }
}

#[derive(Debug)]
struct Account {
    ceiling: Ceiling,
    live: usize,
}

impl Account {
    fn new(maximum: u64) -> Self {
        Self {
            ceiling: Ceiling(usize::try_from(maximum).unwrap_or(usize::MAX)),
            live: 0,
        }
    }

    /// A copy with the same ceiling and live bytes, for a measuring pass.
    fn fork(&self) -> Self {
        Self {
            ceiling: Ceiling(self.ceiling.0),
            live: self.live,
        }
    }

    fn memory<T, E>(
        &mut self,
        use_memory: impl FnOnce(&mut Memory<'_, Ceiling>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut memory = Memory::resume(&mut self.ceiling, self.live);
        let result = use_memory(&mut memory);
        self.live = memory.admitted_bytes();
        result
    }

    fn admit<T>(
        &mut self,
        path: &ModelPath<'_>,
        use_memory: impl FnOnce(&mut Memory<'_, Ceiling>) -> Result<T, StorageError>,
    ) -> Result<T, ModelError> {
        self.memory(use_memory)
            .map_err(|cause| ModelError::storage(path, cause))
    }
}

#[derive(Debug)]
struct Limit {
    resource: &'static str,
    maximum: u64,
}

impl std::fmt::Display for Limit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TOML {} exceeds {}", self.resource, self.maximum)
    }
}

impl std::error::Error for Limit {}

impl StructuredError for Limit {
    fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
        visitor.variant("toml-typed-limit");
        visitor.value(Some("resource"), ErrorValue::Code(self.resource));
        visitor.value(
            Some("maximum"),
            ErrorValue::Unsigned(u128::from(self.maximum)),
        );
    }
}

fn limit(path: &ModelPath<'_>, resource: &'static str, maximum: u64) -> ModelError {
    ModelError::malformed(
        path,
        "TOML model within its limits",
        Limit { resource, maximum },
    )
}
