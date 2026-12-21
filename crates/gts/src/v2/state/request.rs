// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The recovery selector is a local control, outside the P4 request digest.

use super::{Digest, Error, Meter, RequestId, Resource, ValueName};
use crate::v2::{
    fields::write_option,
    rdf::UNIT_CONTEXT,
    signature::{hash_bytes, hash_head},
    working::{BYTE_STRING_LIMIT, IRI_LIMIT, MEMBER_LIMIT},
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

/// An operation and all external values supplied before dispatch.
/// The descriptor is the effective identifier from the admitted release.
#[derive(Clone, Copy)]
pub struct Invocation<'a> {
    /// Exact P3 operation IRI.
    pub operation: &'a str,
    /// Expected descriptor identifier.
    pub descriptor: Digest,
    /// Ordered values in the declared parameter widths.
    pub inputs: &'a [&'a [u8]],
    /// Ordered host observations, fixed for this invocation.
    pub observations: &'a [&'a [u8]],
}
purrdf_hash::debug_non_exhaustive!(['a] Invocation<'a> {});

/// Original command bound into the decision. A guest's writes never
/// replace its input or observations in the request digest.
#[derive(Clone, Copy, Debug)]
pub enum Action<'a> {
    /// Nonempty direct edits in field and index order.
    Changes(&'a [Change<'a>]),
    /// A single release-bound operation.
    Invoke(Invocation<'a>),
}

/// A complete working state request. Reuse the exact request, including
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
    /// Original direct edits or guest invocation.
    pub action: Action<'a>,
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
            .finish_non_exhaustive()
    }
}

pub(super) fn list_size(count: u64) -> Result<(), Error> {
    if count > MEMBER_LIMIT {
        return Err(Error::Capacity {
            resource: Resource::Fields,
            requested: count,
        });
    }
    Ok(())
}

fn transfer_size(bytes: &[u8]) -> Result<usize, Error> {
    let length = bytes.len() as u64;
    if length > BYTE_STRING_LIMIT {
        return Err(Error::Capacity {
            resource: Resource::Decoded,
            requested: length,
        });
    }
    Ok(bytes.len() + head::head_len(length))
}

impl Action<'_> {
    fn charge(self, prefix: usize, meter: &mut Meter) -> Result<(), Error> {
        match self {
            Self::Changes(changes) => {
                if changes.is_empty() {
                    return Err(Error::Invalid);
                }
                let count = changes.len() as u64;
                meter.debit(Resource::Fields, count)?;
                let fixed = prefix + 8 + head::head_len(count);
                meter.debit(Resource::Input, fixed as u64)?;
                let mut previous = None;
                for change in changes {
                    let key = (change.field, change.index);
                    if change.field == 0 || previous.is_some_and(|p| p >= key) {
                        return Err(Error::Invalid);
                    }
                    previous = Some(key);
                    let size = change.value.map_or(Ok(0), transfer_size)?;
                    let extent =
                        3 + head::head_len(change.field) + head::head_len(change.index) + size;
                    meter.debit(Resource::Input, extent as u64)?;
                }
            }
            Self::Invoke(call) => {
                // P3 compares IRI text bytewise. P12-1 adds only the byte bounds.
                let size = call.operation.len();
                if size == 0 || size > IRI_LIMIT {
                    return Err(Error::Invalid);
                }
                let fixed = prefix + 7 + 1 + head::head_len(size as u64) + size + 34;
                meter.debit(Resource::Input, fixed as u64)?;
                for list in [call.inputs, call.observations] {
                    let count = list.len() as u64;
                    list_size(count)?;
                    meter.debit(Resource::Fields, count)?;
                    meter.debit(Resource::Input, head::head_len(count) as u64)?;
                    for value in list {
                        meter.debit(Resource::Input, transfer_size(value)? as u64)?;
                    }
                }
            }
        }
        Ok(())
    }
}

impl Request<'_> {
    /// Check the original request structure and compute its P4 identity.
    /// This grants no authority and never runs guest code.
    ///
    /// # Errors
    /// Reject a zero invocation ID, empty or unordered edits, repeated
    /// field coordinates, invalid operation names and exhausted limits.
    pub fn identity(&self, meter: &mut Meter) -> Result<RequestId, Error> {
        if self.invocation == [0; 32] {
            return Err(Error::Invalid);
        }
        // Record head, four identifiers, P4 pin, generation and action pair.
        let prefix = 1
            + 4 * 34
            + 37
            + head::head_len(self.definition.length)
            + head::head_len(self.expected)
            + 1;
        let start = meter.charges()[Resource::Input];
        self.action.charge(prefix, meter)?;
        let total = meter.charges()[Resource::Input] - start;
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
        match self.action {
            Action::Changes(changes) => {
                head::write_text(&mut bytes, "changes")?;
                hash_head(&mut bytes, head::ARRAY, changes.len() as u64);
                for change in changes {
                    hash_head(&mut bytes, head::ARRAY, 3);
                    hash_head(&mut bytes, head::UNSIGNED, change.field);
                    hash_head(&mut bytes, head::UNSIGNED, change.index);
                    write_option::<_, _, std::io::Error>(
                        &mut bytes,
                        change.value,
                        |hash, value| {
                            hash_bytes(hash, value);
                            Ok(())
                        },
                    )?;
                }
            }
            Action::Invoke(call) => {
                head::write_text(&mut bytes, "invoke")?;
                hash_head(&mut bytes, head::ARRAY, 4);
                head::write_text(&mut bytes, call.operation)?;
                hash_bytes(&mut bytes, &call.descriptor);
                for list in [call.inputs, call.observations] {
                    hash_head(&mut bytes, head::ARRAY, list.len() as u64);
                    for value in list {
                        hash_bytes(&mut bytes, value);
                    }
                }
            }
        }
        Ok(RequestId {
            invocation: self.invocation,
            digest: *bytes.finalize().as_bytes(),
        })
    }
}
