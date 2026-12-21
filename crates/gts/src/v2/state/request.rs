// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The recovery selector is a local control, outside the P4 request digest.

use super::{Digest, Error, Meter, RequestId, Resource, ValueName};
use crate::v2::{
    fields::write_option,
    rdf::UNIT_CONTEXT,
    signature::{hash_bytes, hash_head},
};
use purrdf_lex::cbor::head;

/// A direct field change. An absent value clears a presence-governed
/// field. A present value uses its exact little-endian transfer width.
#[derive(Clone, Copy)]
pub struct Change<'a> {
    /// Positive schema identifier.
    pub field: u64,
    /// Zero-based element index.
    pub index: u64,
    /// Optional value bytes without a presence byte.
    pub value: Option<&'a [u8]>,
}

/// A complete ordered change request. Reuse the exact request, including
/// its original expected generation, when recovering a lost reply.
#[derive(Clone, Copy)]
pub struct Request<'a> {
    /// Independently admitted P5 release identifier.
    pub release: Digest,
    /// Exact P4 state definition.
    pub definition: ValueName,
    /// Generation against which the edits were prepared.
    pub expected: u64,
    /// Unique nonzero invocation identifier.
    pub invocation: Digest,
    /// Authenticated principal.
    pub actor: Digest,
    /// Authorized audience.
    pub audience: Digest,
    /// Nonempty changes in field and index order.
    pub changes: &'a [Change<'a>],
}

impl std::fmt::Debug for Change<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Change")
            .field("field", &self.field)
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("expected", &self.expected)
            .field("changes", &self.changes.len())
            .finish_non_exhaustive()
    }
}

impl Request<'_> {
    /// Check request ordering and compute its P4 identity. The result
    /// asserts neither field validity nor write authority.
    ///
    /// # Errors
    /// Reject empty, unordered or repeated requests, zero identifiers
    /// and exhausted caller limits.
    pub fn identity(&self, meter: &mut Meter) -> Result<RequestId, Error> {
        if self.invocation == [0; 32] || self.changes.is_empty() {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::Fields, self.changes.len() as u64)?;
        // Record head, four identifiers, the fixed part of the P4 pin,
        // changes pair and label, then the variable heads and edits.
        let fixed = 1
            + 4 * 34
            + 37
            + 1
            + 8
            + head::head_len(self.definition.length)
            + head::head_len(self.expected)
            + head::head_len(self.changes.len() as u64);
        meter.debit(Resource::Input, fixed as u64)?;
        let mut total = fixed as u64;
        let mut previous = None;
        for change in self.changes {
            let key = (change.field, change.index);
            if change.field == 0 || previous.is_some_and(|p| p >= key) {
                return Err(Error::Invalid);
            }
            previous = Some(key);
            let size = if let Some(bytes) = change.value {
                if bytes.len() > 65536 {
                    return Err(Error::Capacity {
                        resource: Resource::Decoded,
                        requested: bytes.len() as u64,
                    });
                }
                bytes.len() + head::head_len(bytes.len() as u64)
            } else {
                0
            };
            let extent =
                (3 + head::head_len(change.field) + head::head_len(change.index) + size) as u64;
            meter.debit(Resource::Input, extent)?;
            total = total.checked_add(extent).ok_or(Error::Overflow)?;
        }
        meter.debit(Resource::Work, total)?;
        meter.hash(total)?;
        let mut bytes = purrdf_hash::blake3::Hasher::new_derive_key(UNIT_CONTEXT);
        hash_head(&mut bytes, head::ARRAY, 7);
        hash_bytes(&mut bytes, &self.release);
        super::definition::write_pin(&mut bytes, self.definition)?;
        hash_head(&mut bytes, head::UNSIGNED, self.expected);
        for id in [&self.invocation, &self.actor, &self.audience] {
            hash_bytes(&mut bytes, id);
        }
        hash_head(&mut bytes, head::ARRAY, 2);
        head::write_text(&mut bytes, "changes")?;
        hash_head(&mut bytes, head::ARRAY, self.changes.len() as u64);
        for change in self.changes {
            hash_head(&mut bytes, head::ARRAY, 3);
            hash_head(&mut bytes, head::UNSIGNED, change.field);
            hash_head(&mut bytes, head::UNSIGNED, change.index);
            write_option::<_, _, std::io::Error>(&mut bytes, change.value, |hash, value| {
                hash_bytes(hash, value);
                Ok(())
            })?;
        }
        Ok(RequestId {
            invocation: self.invocation,
            digest: *bytes.finalize().as_bytes(),
        })
    }
}
