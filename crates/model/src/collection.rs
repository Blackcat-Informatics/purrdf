// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Built-in mappings for maps, tuples, fixed arrays and boxes.
//!
//! Maps keep their keys typed: a key is a model value, and the format adapter
//! decides whether it has a wire representation. A map is written in key
//! order, so a hash map writes the same bytes for the same entries whatever
//! its insertion history. A key read twice is refused at its entry. Tuples and
//! arrays refuse input of another arity or length.

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;

use purrdf_hash::fixed::FixedState;
use purrdf_lex::allocation::{Admission, Memory, OrderedTable, Resident, StorageError};

use crate::record::decode_from_event;
use crate::{
    Compound, Decode, Describe, Description, Encode, Event, ModelError, ModelPath, ReadHint, Shape,
    ValueReader, ValueWriter, read_model_end, read_position,
};

impl<T: Describe + ?Sized> Describe for Box<T> {
    fn describe() -> Description {
        T::describe()
    }
}

impl<T: Encode + ?Sized> Encode for Box<T> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        (**self).encode(path, writer)
    }
}

impl<'de, T: Decode<'de>> Decode<'de> for Box<T> {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        let value = T::decode(path, reader)?;
        Memory::new(&mut Resident)
            .boxed(value)
            .map_err(|cause| ModelError::storage(path, cause))
    }
}

impl<T: Describe, const N: usize> Describe for [T; N] {
    fn describe() -> Description {
        Description {
            name: None,
            shape: Shape::Sequence(T::describe),
        }
    }
}

impl<T: Encode, const N: usize> Encode for [T; N] {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Sequence,
                members: Some(N),
            },
        )?;
        for (index, value) in self.iter().enumerate() {
            value.encode(&path.index(index), writer)?;
        }
        writer.write(path, Event::End)
    }
}

impl<'de, T: Decode<'de> + Describe, const N: usize> Decode<'de> for [T; N] {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        Vec::<T>::decode(path, reader)?
            .try_into()
            .map_err(|_| ModelError::mismatch(path, "array of the declared length"))
    }
}

fn tuple_member<'de, T: Decode<'de> + Describe>(
    ended: &mut bool,
    path: &ModelPath<'_>,
    reader: &mut dyn ValueReader<'de>,
) -> Result<T, ModelError> {
    read_position(ended, path, reader, T::describe().shape, T::decode)?
        .ok_or_else(|| ModelError::mismatch(path, "tuple member"))
}

macro_rules! tuples {
    ($( ($($member:ident $index:tt),+) )+) => {$(
        impl<$($member: Describe),+> Describe for ($($member,)+) {
            fn describe() -> Description {
                Description {
                    name: None,
                    shape: Shape::Tuple(&[$($member::describe),+]),
                }
            }
        }

        impl<$($member: Encode),+> Encode for ($($member,)+) {
            fn encode(
                &self,
                path: &ModelPath<'_>,
                writer: &mut dyn ValueWriter,
            ) -> Result<(), ModelError> {
                writer.write(
                    path,
                    Event::Begin {
                        kind: Compound::Tuple,
                        members: Some([$($index),+].len()),
                    },
                )?;
                $(self.$index.encode(&path.index($index), writer)?;)+
                writer.write(path, Event::End)
            }
        }

        impl<'de, $($member: Decode<'de> + Describe),+> Decode<'de> for ($($member,)+) {
            fn decode(
                path: &ModelPath<'_>,
                reader: &mut dyn ValueReader<'de>,
            ) -> Result<Self, ModelError> {
                let Some(Event::Begin {
                    kind: Compound::Tuple,
                    members,
                }) = reader.read(path, ReadHint::Value(Self::describe().shape))?
                else {
                    return Err(ModelError::mismatch(path, "tuple"));
                };
                if members.is_some_and(|count| count != [$($index),+].len()) {
                    return Err(ModelError::mismatch(path, "tuple of the declared arity"));
                }
                let mut ended = false;
                let value = ($(tuple_member::<$member>(&mut ended, &path.index($index), reader)?,)+);
                read_model_end(path, reader)?;
                Ok(value)
            }
        }
    )+};
}

tuples! {
    (A 0)
    (A 0, B 1)
    (A 0, B 1, C 2)
    (A 0, B 1, C 2, D 3)
    (A 0, B 1, C 2, D 3, E 4)
    (A 0, B 1, C 2, D 3, E 4, F 5)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10, L 11)
}

fn map_description<K: Describe, V: Describe>() -> Description {
    Description {
        name: None,
        shape: Shape::Map {
            key: K::describe,
            value: V::describe,
        },
    }
}

fn encode_entries<'a, K: Encode + 'a, V: Encode + 'a>(
    path: &ModelPath<'_>,
    writer: &mut dyn ValueWriter,
    len: usize,
    entries: impl Iterator<Item = (&'a K, &'a V)>,
) -> Result<(), ModelError> {
    writer.write(
        path,
        Event::Begin {
            kind: Compound::Map,
            members: Some(len),
        },
    )?;
    for (index, (key, value)) in entries.enumerate() {
        let at = path.index(index);
        key.encode(&at, writer)?;
        value.encode(&at, writer)?;
    }
    writer.write(path, Event::End)
}

fn decode_entries<'de, K: Decode<'de> + Describe, V: Decode<'de> + Describe>(
    path: &ModelPath<'_>,
    reader: &mut dyn ValueReader<'de>,
    mut insert: impl FnMut(&ModelPath<'_>, K, V) -> Result<(), ModelError>,
) -> Result<(), ModelError> {
    let Some(Event::Begin {
        kind: Compound::Map,
        members,
    }) = reader.read(path, ReadHint::Value(map_description::<K, V>().shape))?
    else {
        return Err(ModelError::mismatch(path, "map"));
    };
    let mut count = 0_usize;
    loop {
        let at = path.index(count);
        match reader.read(&at, ReadHint::Value(K::describe().shape))? {
            Some(Event::End) if members.is_none_or(|expected| expected == count) => {
                return Ok(());
            }
            Some(Event::End) | None => return Err(ModelError::mismatch(&at, "map entry")),
            Some(event) => {
                if members == Some(count) {
                    return Err(ModelError::mismatch(&at, "end of map"));
                }
                let key = decode_from_event(event, &at, reader, "consumed map key", K::decode)?;
                let value = V::decode(&at, reader)?;
                insert(&at, key, value)?;
                count = count
                    .checked_add(1)
                    .ok_or_else(|| ModelError::mismatch(path, "representable map entry count"))?;
            }
        }
    }
}

fn repeated_key(path: &ModelPath<'_>) -> ModelError {
    ModelError::mismatch(path, "map key supplied once")
}

/// An ordered map whose storage is admitted before it is allocated.
///
/// Entries are kept in key order, and an insertion that the storage account or
/// the allocator refuses is a [`ModelError`] with a storage cause and leaves
/// every existing entry unchanged. Decoding a map admits its storage as
/// resident memory; [`OrderedMap::insert`] takes the account of a caller that
/// bounds its own storage.
pub struct OrderedMap<K, V> {
    table: OrderedTable<K, V>,
}

impl<K, V> Default for OrderedMap<K, V> {
    fn default() -> Self {
        Self {
            table: OrderedTable::default(),
        }
    }
}

impl<K, V> OrderedMap<K, V> {
    /// The number of entries.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.table.len()
    }

    /// Whether the map has no entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// The entries in ascending key order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&K, &V)> + DoubleEndedIterator {
        self.table.ordered()
    }
}

impl<K: Ord, V> OrderedMap<K, V> {
    /// The value stored under `key`.
    #[must_use]
    pub fn get(&self, key: &K) -> Option<&V> {
        self.table.get(key)
    }

    /// Store `value` under `key`, returning the value it replaces. Storage for
    /// a new key is admitted through `memory` before it is allocated.
    ///
    /// # Errors
    /// Returns a storage error at `path` when the account or the allocator
    /// refuses the entry. The map is unchanged.
    pub fn insert<S: Admission + ?Sized>(
        &mut self,
        path: &ModelPath<'_>,
        key: K,
        value: V,
        memory: &mut Memory<'_, S>,
    ) -> Result<Option<V>, ModelError> {
        self.table
            .insert(key, value, memory)
            .map_err(|cause| ModelError::storage(path, cause))
    }

    /// Build a map from entries in resident storage; a later entry replaces
    /// an earlier one with the same key.
    ///
    /// # Errors
    /// Returns a storage error at `path` when the allocator refuses an entry.
    pub fn from_entries(
        path: &ModelPath<'_>,
        entries: impl IntoIterator<Item = (K, V)>,
    ) -> Result<Self, ModelError> {
        let mut map = Self::default();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        for (key, value) in entries {
            map.insert(path, key, value, &mut memory)?;
        }
        Ok(map)
    }

    /// Store a value under a key that must not be present yet.
    fn insert_new<S: Admission + ?Sized>(
        &mut self,
        path: &ModelPath<'_>,
        key: K,
        value: V,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), ModelError> {
        let entry = self
            .table
            .prepare_insert(key, memory, |a, b| Ok::<_, StorageError>(a.cmp(b)))
            .map_err(|cause| ModelError::storage(path, cause))?;
        if entry.is_occupied() {
            return Err(repeated_key(path));
        }
        entry.publish(value);
        Ok(())
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for OrderedMap<K, V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_map().entries(self.table.ordered()).finish()
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for OrderedMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.table.ordered().eq(other.table.ordered())
    }
}

impl<K: Eq, V: Eq> Eq for OrderedMap<K, V> {}

impl<K: Describe, V: Describe> Describe for OrderedMap<K, V> {
    fn describe() -> Description {
        map_description::<K, V>()
    }
}

impl<K: Encode, V: Encode> Encode for OrderedMap<K, V> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        encode_entries(path, writer, self.len(), self.table.ordered())
    }
}

impl<'de, K, V> Decode<'de> for OrderedMap<K, V>
where
    K: Decode<'de> + Describe + Ord,
    V: Decode<'de> + Describe,
{
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        let mut map = Self::default();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        decode_entries(path, reader, |at, key: K, value: V| {
            map.insert_new(at, key, value, &mut memory)
        })?;
        Ok(map)
    }
}

/// A hash map on the workspace's fixed-key hasher. Maps on a randomly seeded
/// hasher have no mapping, because their order is not reproducible.
impl<K: Describe, V: Describe> Describe for HashMap<K, V, FixedState> {
    fn describe() -> Description {
        map_description::<K, V>()
    }
}

/// Entries are written in key order, independently of insertion history.
impl<K: Encode + Ord, V: Encode> Encode for HashMap<K, V, FixedState> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        let mut entries = Memory::new(&mut Resident)
            .collect(self.iter())
            .map_err(|cause| ModelError::storage(path, cause))?;
        entries.sort_unstable_by_key(|(key, _)| *key);
        encode_entries(path, writer, entries.len(), entries.into_iter())
    }
}

impl<'de, K, V> Decode<'de> for HashMap<K, V, FixedState>
where
    K: Decode<'de> + Describe + Eq + Hash,
    V: Decode<'de> + Describe,
{
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        let mut map = Self::default();
        decode_entries(path, reader, |at, key: K, value: V| {
            if map.contains_key(&key) {
                return Err(repeated_key(at));
            }
            map.try_reserve(1)
                .map_err(|_| ModelError::storage(at, StorageError::AllocationFailed))?;
            map.insert(key, value);
            Ok(())
        })?;
        Ok(map)
    }
}
