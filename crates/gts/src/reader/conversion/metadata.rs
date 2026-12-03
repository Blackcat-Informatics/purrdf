// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shallow source metadata folds.

use purrdf_lex::cbor::{DecodeErrorKind, StructuralItem, Value, write_canonical_wide};

use super::terms::{Failure, Finding};
use crate::FastMap;

#[derive(Clone, Copy)]
pub(super) enum Keys {
    Text,
    #[cfg(test)]
    AnyValue,
}

#[derive(Default)]
pub(super) struct Metadata {
    entries: FastMap<Vec<u8>, (Value, Value)>,
}

impl Metadata {
    pub(super) fn merge_entries(&mut self, entries: Vec<(Value, Value)>) -> Result<(), Failure> {
        self.entries.try_reserve(entries.len())?;
        for (key, value) in entries {
            let mut identity = Vec::new();
            write_canonical_wide(&key, &mut identity)?;
            self.entries.insert(identity, (key, value));
        }
        Ok(())
    }

    /// Take the values at this source item, then replace whole existing
    /// entries by the deterministic, fully widened representation of the key.
    #[cfg(test)]
    pub(super) fn merge(&mut self, item: StructuralItem<'_>, keys: Keys) -> Result<(), Failure> {
        self.merge_entries(Self::read(item, keys)?)
    }

    pub(super) fn read(
        item: StructuralItem<'_>,
        keys: Keys,
    ) -> Result<Vec<(Value, Value)>, Failure> {
        let value = carried(item)?;
        let entries = value.into_map().map_err(|_| Finding::FrameShape)?;
        if matches!(keys, Keys::Text) && entries.iter().any(|(key, _)| key.as_text().is_none()) {
            return Err(Finding::FrameShape.into());
        }
        Ok(entries)
    }

    pub(super) fn into_entries(self) -> Result<Vec<(Value, Value)>, Failure> {
        let count = self.entries.len();
        let mut sorted = Vec::new();
        sorted.try_reserve_exact(count)?;
        sorted.extend(self.entries);
        sorted.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        let mut entries = Vec::new();
        entries.try_reserve_exact(count)?;
        entries.extend(sorted.into_iter().map(|(_, entry)| entry));
        Ok(entries)
    }
}

pub(super) fn carried(item: StructuralItem<'_>) -> Result<Value, Failure> {
    item.decode_bitwise().map_err(|error| {
        if error.kind() == DecodeErrorKind::InvalidUtf8 {
            Failure::Semantic(Finding::Shape)
        } else {
            error.into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::conversion::SOURCE_LIMITS;

    fn item(bytes: &[u8]) -> StructuralItem<'_> {
        StructuralItem::parse(bytes, SOURCE_LIMITS).unwrap()
    }

    #[test]
    fn metadata_replaces_the_whole_value_and_checks_only_top_level_text_keys() {
        let mut metadata = Metadata::default();
        metadata
            .merge(item(b"\xa2\x61b\x01\x61a\xa1\x61x\x01"), Keys::Text)
            .unwrap();
        let valid_nested_integer_key = b"\xa1\x61a\xa1\x00\x02";
        metadata
            .merge(item(valid_nested_integer_key), Keys::Text)
            .unwrap();
        assert!(matches!(
            metadata.merge(item(b"\xa1\x00\x01"), Keys::Text),
            Err(Failure::Semantic(Finding::FrameShape)),
        ));
        assert_eq!(
            metadata.into_entries().unwrap(),
            [
                ("a".into(), Value::Map(vec![(0_u64.into(), 2_u64.into())])),
                ("b".into(), 1_u64.into()),
            ]
        );
    }

    #[test]
    fn blob_metadata_compares_keys_by_float_bits_after_widening() {
        let mut metadata = Metadata::default();
        metadata
            .merge(
                item(b"\xa2\xf9\x80\x00\x01\xf9\x00\x00\x02"),
                Keys::AnyValue,
            )
            .unwrap();
        metadata
            .merge(item(b"\xa1\xfa\x80\x00\x00\x00\x03"), Keys::AnyValue)
            .unwrap();
        let entries = metadata.into_entries().unwrap();
        let [
            (Value::Float(positive), first),
            (Value::Float(negative), second),
        ] = entries.as_slice()
        else {
            panic!("positive and negative zero are distinct keys");
        };
        assert_eq!(positive.to_bits(), 0);
        assert_eq!(negative.to_bits(), 0x8000_0000_0000_0000);
        assert_eq!(first, &Value::from(2_u64));
        assert_eq!(second, &Value::from(3_u64));
    }
}
