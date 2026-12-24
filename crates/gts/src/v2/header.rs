// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::fields::{Fields, WireError, write_option};
use super::{BLAKE3_256, DIGEST_LENGTH, GENERATION, HEADER_KIND, Item, MalformedReason};

pub(super) const HEADER_CONTEXT: &str = "gts2 header";

mod resync;

pub(in crate::v2) use resync::{
    ApplicableMark, MarkTarget, OversizedResync, RESYNC_PLACE_BYTES, ResyncMarker, forward_place,
    forward_tail, inspect_marks, resync_offset_from_prefix,
};
pub use resync::{
    ResyncCandidate, ResyncDiagnostic, ResyncRefusal, ResyncScan, inspect_resync_diagnostics,
};

/// P2 profile codes for authored headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum Profile {
    /// Distribution file.
    Dist = 1,
    /// Signed custody chain.
    Evidence = 2,
    /// Live event stream.
    Stream = 3,
    /// Nested files.
    Bundle = 4,
    /// File tree.
    Files = 5,
    /// Container archive.
    Container = 6,
    /// Catalogue of rolled segment files.
    RollSet = 7,
}

/// Canonical form claims available to the writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum CanonicalForm {
    /// Canonical form with blank-node labelling version 1.
    V1 = 1,
}

/// The header's declared link to a previous segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lineage<D> {
    /// Previous segment head in the selected digest algorithm.
    pub previous_head: D,
    /// The declared lineage ordinal.
    pub ordinal: NonZeroU64,
}

impl<D> Lineage<D> {
    pub(super) fn next(previous_head: D, previous_ordinal: Option<u64>) -> Option<Self> {
        let ordinal = previous_ordinal.unwrap_or(0).checked_add(1)?;
        Some(Self {
            previous_head,
            ordinal: NonZeroU64::new(ordinal)?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) struct ResyncDeclaration<'a> {
    pub(in crate::v2) offset: u64,
    pub(in crate::v2) past: Option<&'a [u8]>,
    pub(in crate::v2) marks_ignored: u64,
    pub(in crate::v2) hostile_scope: bool,
}

/// An accepted P1 §2.4 header and its original lineage digest bytes.
///
/// A newer registry can name an unavailable hash algorithm. Such a header
/// retains its fields and has no identifier. A profile number is independent
/// of the registry and its admission makes no claim of profile validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header<'a> {
    registry_version: NonZeroU64,
    hash_algorithm: NonZeroU64,
    profile: Option<NonZeroU64>,
    canonical: Option<NonZeroU64>,
    lineage: Option<Lineage<&'a [u8]>>,
    resync: Option<ResyncDeclaration<'a>>,
    identifier: Option<[u8; DIGEST_LENGTH]>,
}

impl<'a> Header<'a> {
    /// Decode the fields of a structurally framed header in wire order.
    ///
    /// # Errors
    /// Returns the first closed-grammar violation, including its byte offset
    /// relative to the start of the item.
    pub fn decode(item: Item<'a>) -> Result<Self, WireError> {
        let mut reader = Fields::new(item.bytes());
        let mut header = Self::read_fixed_fields(&mut reader)?;
        let holds_hash = header.hash_algorithm.get() == BLAKE3_256;
        header.lineage = read_lineage(&mut reader, holds_hash)?;
        header.identifier =
            holds_hash.then(|| purrdf_hash::blake3::derive_key(HEADER_CONTEXT, item.bytes()));
        Ok(header)
    }

    fn read_fixed_fields(reader: &mut Fields<'_>) -> Result<Self, WireError> {
        read_header_prefix(reader)?;
        let (registry_version, hash_algorithm) = read_registry_hash(reader, false)?;
        let profile = read_profile(reader)?;
        let canonical = reader.option(|reader| {
            reader.registry_value(registry_version, u64::from(CanonicalForm::V1 as u8))
        })?;
        Ok(Self {
            registry_version,
            hash_algorithm,
            profile,
            canonical,
            lineage: None,
            resync: None,
            identifier: None,
        })
    }

    /// The segment's declared registry version.
    #[must_use]
    pub const fn registry_version(self) -> NonZeroU64 {
        self.registry_version
    }

    /// The segment's declared hash algorithm code.
    #[must_use]
    pub const fn hash_algorithm(self) -> NonZeroU64 {
        self.hash_algorithm
    }

    /// The declared profile code, which may be unknown to this reader.
    #[must_use]
    pub const fn profile(self) -> Option<NonZeroU64> {
        self.profile
    }

    /// The optional canonical form claim as a registry code.
    #[must_use]
    pub const fn canonical(self) -> Option<NonZeroU64> {
        self.canonical
    }

    /// The declared lineage, before any comparison with a previous segment.
    #[must_use]
    pub const fn lineage(self) -> Option<Lineage<&'a [u8]>> {
        self.lineage
    }

    /// Compare only the fields available from readable neighboring segments.
    pub(super) fn check_lineage(
        self,
        segment: u64,
        previous: Option<(&[u8; DIGEST_LENGTH], Option<u64>)>,
    ) -> ([Option<super::LineageFinding>; 2], bool) {
        use super::LineageFinding::{Begins, HeadMismatch, OrdinalMismatch};
        let Some(lineage) = self.lineage else {
            return ([(segment > 0).then_some(Begins), None], false);
        };
        if self.identifier.is_none() {
            return ([None; 2], false);
        }
        let Some((head, ordinal)) = previous else {
            return ([None, (segment == 0).then_some(OrdinalMismatch)], false);
        };
        let findings = [
            (lineage.previous_head != head).then_some(HeadMismatch),
            ordinal
                .is_some_and(|n| n.checked_add(1) != Some(lineage.ordinal.get()))
                .then_some(OrdinalMismatch),
        ];
        (findings, findings == [None; 2])
    }

    pub(in crate::v2) const fn resync(self) -> Option<ResyncDeclaration<'a>> {
        self.resync
    }

    /// The segment's opening identifier when its hash algorithm is available.
    #[must_use]
    pub const fn identifier(self) -> Option<[u8; DIGEST_LENGTH]> {
        self.identifier
    }
}

/// Grammar of a header that outgrows the recovery prefix. Its only
/// unbounded field is the lineage digest of an unavailable hash.
#[derive(Debug)]
pub(super) struct ElidedHeader {
    pub(super) registry: NonZeroU64,
    pub(super) hash: NonZeroU64,
    pub(super) profile: Option<NonZeroU64>,
    pub(super) canonical: Option<NonZeroU64>,
    ordinal_at: u64,
    ordinal_head: [u8; 9],
    filled: usize,
}

impl ElidedHeader {
    pub(super) fn from_prefix(bytes: &[u8]) -> Result<Self, WireError> {
        let mut fields = Fields::new(bytes);
        let header = Header::read_fixed_fields(&mut fields)?;
        let ordinal_at = fields.option(|fields| {
            fields.record(2)?;
            let at = fields.offset();
            let length = fields.argument(head::BYTES)?;
            if header.hash_algorithm.get() == BLAKE3_256 && length != DIGEST_LENGTH as u64 {
                return Err(WireError::new(MalformedReason::WrongLength, at));
            }
            (fields.offset() as u64)
                .checked_add(length)
                .ok_or_else(|| WireError::new(MalformedReason::OutOfRange, at))
        })?;
        let ordinal_at = ordinal_at
            .ok_or_else(|| WireError::new(MalformedReason::WrongLength, fields.offset()))?;
        let mut result = Self {
            registry: header.registry_version,
            hash: header.hash_algorithm,
            profile: header.profile,
            canonical: header.canonical,
            ordinal_at,
            ordinal_head: [0; 9],
            filled: 0,
        };
        result.receive(0, bytes);
        Ok(result)
    }

    pub(super) fn receive(&mut self, at: u64, bytes: &[u8]) {
        let wanted = self.ordinal_at + self.filled as u64;
        let Some(skip) = wanted
            .checked_sub(at)
            .and_then(|skip| usize::try_from(skip).ok())
        else {
            return;
        };
        if let Some(bytes) = bytes.get(skip..) {
            let take = bytes.len().min(self.ordinal_head.len() - self.filled);
            self.ordinal_head[self.filled..self.filled + take].copy_from_slice(&bytes[..take]);
            self.filled += take;
        }
    }

    pub(super) fn lineage_ordinal(&self) -> Result<NonZeroU64, WireError> {
        let at = usize::try_from(self.ordinal_at).unwrap_or(usize::MAX);
        let ordinal = Fields::new(&self.ordinal_head[..self.filled])
            .positive(MalformedReason::OutOfRange)
            .map_err(|error| WireError::new(error.reason, at))?;
        // A header with the held hash and a valid lineage is much smaller
        // than the minimum recovery prefix.
        if self.hash.get() == BLAKE3_256 {
            return Err(WireError::new(MalformedReason::WrongLength, at));
        }
        Ok(ordinal)
    }
}

fn read_header_prefix(reader: &mut Fields<'_>) -> Result<(), WireError> {
    reader.record(7)?;
    reader.fixed_uint(HEADER_KIND, MalformedReason::WrongType)?;
    reader.fixed_uint(GENERATION, MalformedReason::OutOfRange)
}

// Recovery may encounter damage after the registry declaration. Establish
// the declaration from the supplied bytes alone, before any filler.
pub(super) fn registry_before_damage(bytes: &[u8]) -> Result<NonZeroU64, WireError> {
    let mut fields = if let Some(rest) = bytes.strip_prefix(ResyncMarker::BYTES) {
        Fields::new(rest)
    } else {
        let mut fields = Fields::new(bytes);
        read_header_prefix(&mut fields)?;
        fields
    };
    fields.positive(MalformedReason::OutOfRange)
}

fn read_registry_hash(
    fields: &mut Fields<'_>,
    require_held_hash: bool,
) -> Result<(NonZeroU64, NonZeroU64), WireError> {
    let registry = fields.positive(MalformedReason::OutOfRange)?;
    let hash_registry = if require_held_hash {
        NonZeroU64::MIN
    } else {
        registry
    };
    let algorithm = fields.registry_value(hash_registry, BLAKE3_256)?;
    Ok((registry, algorithm))
}

fn read_profile(fields: &mut Fields<'_>) -> Result<Option<NonZeroU64>, WireError> {
    fields.option(|fields| fields.positive(MalformedReason::UnregisteredValue))
}

fn read_digest<'a>(fields: &mut Fields<'a>, holds_hash: bool) -> Result<&'a [u8], WireError> {
    if holds_hash {
        fields.bytes_with_length(DIGEST_LENGTH as u64, MalformedReason::WrongLength)
    } else {
        fields.bytes()
    }
}

fn read_lineage<'a>(
    fields: &mut Fields<'a>,
    holds_hash: bool,
) -> Result<Option<Lineage<&'a [u8]>>, WireError> {
    fields.option(|fields| {
        fields.record(2)?;
        let previous_head = read_digest(fields, holds_hash)?;
        let ordinal = fields.positive(MalformedReason::OutOfRange)?;
        Ok(Lineage {
            previous_head,
            ordinal,
        })
    })
}

/// Write a deterministic registry 3 header (P2-15).
///
/// The caller supplies any previously checked lineage and selects any
/// canonical form claim according to the rest of the segment it writes.
///
/// # Errors
/// Returns the writer's original I/O error.
pub fn write_header<W: Write + ?Sized>(
    writer: &mut W,
    profile: Option<Profile>,
    canonical: Option<CanonicalForm>,
    lineage: Option<Lineage<&[u8; DIGEST_LENGTH]>>,
) -> io::Result<()> {
    head::write_head(writer, head::ARRAY, 7)?;
    for value in [HEADER_KIND, GENERATION, super::REGISTRY_VERSION, BLAKE3_256] {
        head::write_head(writer, head::UNSIGNED, value)?;
    }
    write_option(writer, profile, |writer, profile| {
        head::write_head(writer, head::UNSIGNED, u64::from(profile as u8))
    })?;
    write_option(writer, canonical, |writer, canonical| {
        head::write_head(writer, head::UNSIGNED, u64::from(canonical as u8))
    })?;
    write_option(writer, lineage, |writer, lineage| {
        head::write_head(writer, head::ARRAY, 2)?;
        head::write_bytes(writer, lineage.previous_head)?;
        head::write_head(writer, head::UNSIGNED, lineage.ordinal.get())
    })
}
