// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{borrow::Cow, fmt};

use purrdf_lex::allocation::{Admission, Memory, OrderedTable};

use crate::{ModelError, ModelPath, Scalar};

#[derive(Debug)]
pub(super) enum Refusal {
    Repeated { first: usize, repeated: usize },
    Number,
    CollectionKey,
    NullOption,
    Depth { limit: usize },
    Output { limit: usize },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repeated { first, repeated } => write!(
                f,
                "YAML key at byte {repeated} repeats the key at byte {first}"
            ),
            Self::Number => f.write_str("number is not representable by the selected type"),
            Self::CollectionKey => f.write_str("a YAML model key must be a scalar"),
            Self::NullOption => f.write_str("a present YAML option cannot encode as null"),
            Self::Depth { limit } => write!(f, "YAML output depth exceeds {limit}"),
            Self::Output { limit } => write!(f, "YAML document output exceeds {limit} bytes"),
        }
    }
}

impl std::error::Error for Refusal {}

impl purrdf_hash::error::StructuredError for Refusal {
    purrdf_hash::error_visit! {
        Repeated { first, repeated } => "yaml-model-duplicate-key" { "first" => ByteCount(*first as u128), "repeated" => ByteCount(*repeated as u128) },
        Number => "yaml-model-number-range" {},
        CollectionKey => "yaml-model-collection-key" {},
        NullOption => "yaml-model-null-option" {},
        Depth { limit } => "yaml-model-depth" { "limit" => Unsigned(*limit as u128) },
        Output { limit } => "yaml-model-output" { "limit" => ByteCount(*limit as u128) },
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Null,
    Bool(bool),
    Negative(i128),
    Nonnegative(u128),
    Float(u64),
    Text(Cow<'static, str>),
}

#[derive(Default)]
pub(super) struct Keys {
    table: OrderedTable<Key, usize>,
    text_bytes: usize,
}

impl Keys {
    pub(super) fn remember<S: Admission + ?Sized>(
        &mut self,
        path: &ModelPath<'_>,
        scalar: &Scalar<'_>,
        at: usize,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), ModelError> {
        let store = |cause| ModelError::storage(path, cause);
        let (key, payload, total) = memory.try_scope(|memory| {
            let key = match scalar {
                Scalar::None | Scalar::Unit => Key::Null,
                Scalar::Bool(value) => Key::Bool(*value),
                Scalar::Signed(value) if *value < 0 => Key::Negative(*value),
                Scalar::Signed(value) => Key::Nonnegative(value.unsigned_abs()),
                Scalar::Unsigned(value) => Key::Nonnegative(*value),
                Scalar::Float32(value) => Key::Float(float_key(f64::from(*value))),
                Scalar::Float64(value) => Key::Float(float_key(*value)),
                Scalar::Text(value) => Key::Text(path.retain_name(value, memory).map_err(store)?),
                Scalar::Char(value) => Key::Text(
                    memory
                        .string(value.encode_utf8(&mut [0; 4]))
                        .map_err(store)?
                        .into(),
                ),
                Scalar::Bytes(_) => {
                    return Err(ModelError::mismatch(
                        path,
                        "YAML scalar key other than bytes",
                    ));
                }
                Scalar::Temporal { .. } => {
                    return Err(ModelError::mismatch(path, "non-temporal YAML Core key"));
                }
            };
            if let Some(&first) = self.table.get(&key) {
                return Err(ModelError::malformed(
                    path,
                    "unique YAML scalar key",
                    Refusal::Repeated {
                        first,
                        repeated: at,
                    },
                ));
            }
            let payload = match &key {
                Key::Text(Cow::Owned(text)) => text.capacity(),
                _ => 0,
            };
            let total = self
                .text_bytes
                .checked_add(payload)
                .ok_or_else(|| store(crate::StorageError::SizeOverflow))?;
            Ok((key, payload, total))
        })?;
        if let Err(cause) = self.table.insert(key, at, memory) {
            // The failed insertion destroyed the new payload. Any array
            // capacity retained by the table remains admitted.
            let _ = memory.release_bytes(payload);
            return Err(store(cause));
        }
        self.text_bytes = total;
        Ok(())
    }

    pub(super) fn field<S: Admission + ?Sized>(
        &mut self,
        path: &ModelPath<'_>,
        value: &str,
        at: usize,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), ModelError> {
        self.remember(path, &Scalar::Text(Cow::Borrowed(value)), at, memory)
    }

    pub(super) fn release<S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), crate::StorageError> {
        self.table.release(memory)?;
        memory.release_bytes(self.text_bytes)
    }
}

fn float_key(value: f64) -> u64 {
    if value == 0.0 { 0 } else { value.to_bits() }
}
