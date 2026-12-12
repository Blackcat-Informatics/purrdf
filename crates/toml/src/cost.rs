// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The retained-model charges of the reader.
//!
//! The parser charges these against `Bounds::max_model_bytes` as it reads, and
//! the typed writer sums the same functions over the document it is about to
//! emit, so a document it writes is never one the same bounds refuse to read.

use crate::{Key, Node, Statement};

/// Sum charges without wrapping: a total beyond `u64::MAX` is a total beyond
/// every ceiling, so saturation keeps the typed refusal on narrow targets.
const fn total(terms: &[usize]) -> u64 {
    let mut sum = 0_u64;
    let mut index = 0;
    while index < terms.len() {
        sum = sum.saturating_add(terms[index] as u64);
        index += 1;
    }
    sum
}

/// Twice a key length, saturating.
const fn doubled(len: usize) -> usize {
    len.saturating_mul(2)
}

/// The charge for one node: the node and its two parallel records, the
/// retained JSON pointer, any string or temporal text, and the decoded key
/// held by the node and by the name index.
pub(crate) const fn node(path_len: usize, scalar_bytes: usize, key_len: Option<usize>) -> u64 {
    let key = match key_len {
        Some(len) => doubled(len),
        None => 0,
    };
    total(&[size_of::<Node>() * 3, path_len, scalar_bytes, key])
}

/// The charge for reading one key of a dotted key path.
pub(crate) const fn key(len: usize) -> u64 {
    total(&[size_of::<Key>() * 2, doubled(len)])
}

/// The charge for one table header or assignment, beyond its keys' own
/// [`key`] charges: the statement record and its copy of every key.
pub(crate) const fn statement(keys: usize, key_bytes: usize) -> u64 {
    total(&[
        size_of::<Statement>(),
        keys.saturating_mul(size_of::<Key>()),
        key_bytes,
    ])
}

/// The length of the JSON pointer of a child: the parent's pointer, a slash and
/// the escaped key, or the decimal array ordinal when the child has no key.
pub(crate) fn path_len(parent: usize, key: Option<&str>, ordinal: usize) -> usize {
    let token = key.map_or_else(
        || {
            ordinal
                .checked_ilog10()
                .map_or(1, |digits| digits as usize + 1)
        },
        |key| {
            key.len()
                + key
                    .bytes()
                    .filter(|byte| matches!(byte, b'~' | b'/'))
                    .count()
        },
    );
    parent.saturating_add(1).saturating_add(token)
}
