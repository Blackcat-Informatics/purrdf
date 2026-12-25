// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use std::borrow::Cow;

pub(in crate::v2) mod forward;
use std::collections::TryReserveError;

use super::{GraphReader, ReadError, ReadFailure, Segment, Unit, VerifiedBlob};
use crate::v2::fields::{Fields, push};
use crate::v2::terms::read_enum;
use crate::v2::{
    BLAKE3_256, ContentError, DIGEST_LENGTH, FoldError, FrameType, MalformedReason, ValueName,
    WireError,
};
use crate::{FastMap, FastSet};

type Digest = [u8; DIGEST_LENGTH];
type PackUnitLocations = Vec<(Digest, u64)>;
type Entry = (ValueName, usize);

/// A validated recipe's unit names in their original order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecipeEntries<'a> {
    name: ValueName,
    bytes: &'a [u8],
    offset: usize,
    count: u64,
    pack_units: Option<&'a FastMap<Digest, &'a [u8]>>,
}

impl RecipeEntries<'_> {
    /// Number of unit names in the recipe.
    pub const fn count(self) -> u64 {
        self.count
    }

    /// Read the validated entries without allocating a list.
    pub fn iter(&self) -> impl Iterator<Item = Result<ValueName, WireError>> + '_ {
        self.entries().map(|result| result.map(|(name, _)| name))
    }

    fn entries(&self) -> impl Iterator<Item = Result<Entry, WireError>> + '_ {
        let mut fields = Fields::at(self.bytes, self.offset);
        (0..self.count).map(move |_| read_entry(&mut fields))
    }
}

fn read_entry(fields: &mut Fields<'_>) -> Result<Entry, WireError> {
    fields.record(2)?;
    let digest = *fields.fixed_bytes()?;
    let offset = fields.offset();
    let length = fields.uint()?;
    Ok((ValueName { digest, length }, offset))
}

fn content_enum(
    fields: &mut Fields<'_>,
    last: u64,
    registry: NonZeroU64,
) -> Result<u64, ReadFailure> {
    read_enum(fields, last, registry).map_err(content_failure)
}

fn media_type<'a>(
    fields: &mut Fields<'a>,
    registry: NonZeroU64,
) -> Result<Option<&'a str>, ReadFailure> {
    Ok(fields
        .content_present(registry)
        .map_err(content_failure)?
        .then(|| fields.text())
        .transpose()?)
}

fn content_failure(error: ContentError) -> ReadFailure {
    match error {
        ContentError::Malformed(error) => ReadFailure::Wire(error),
        error => ReadFailure::Content(error),
    }
}

/// The name, length and media type of an external blob declaration.
#[derive(Debug)]
#[non_exhaustive]
pub struct ExternalBlob<'a> {
    /// Offset of the frame declaring this external name.
    pub(in crate::v2) offset: usize,
    /// BLAKE3 name and declared byte length.
    pub name: ValueName,
    /// Declared media type.
    pub media_type: Option<Cow<'a, str>>,
}

/// The canonical order of media type labels: CBOR text headers compare by
/// byte length before text, so a shorter label sorts first.
pub(crate) fn media_type_order(a: &str, b: &str) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// The union of declarations of one blob in the file fold.
#[derive(Debug)]
#[non_exhaustive]
pub struct BlobEntry<'a> {
    /// The qualified name and smallest declared length.
    pub name: ValueName,
    /// Whether any declaration carries or lists the blob's bytes.
    pub present: bool,
    /// Distinct declared media types in deterministic CBOR order.
    pub media_types: Vec<Cow<'a, str>>,
}

/// The rebuild outcome of one recipe or value declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RebuildState {
    /// Every unit and the completed bytes verified.
    Verified,
    /// No verified unit of a requested digest was available.
    MissingUnit,
    /// A verified unit had the wrong length.
    BlobLength,
    /// The completed bytes disagreed with the declared digest.
    BlobDigest,
    /// The rebuild budget for the whole read or the marked scope refused
    /// the declaration. The reader checks the whole read first.
    Refused {
        /// Bytes admitted by the refusing budget plus this declaration's
        /// length, saturated at `u64::MAX`. A scope refusal counts only
        /// bytes admitted in that scope.
        count: u64,
    },
}

/// The location and outcome of one recipe or value rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RebuildResult {
    /// File offset of the frame containing the declaration.
    pub offset: usize,
    /// Zero-based position in the pack directory, if any.
    pub member: Option<usize>,
    /// Declared digest and length.
    pub name: ValueName,
    /// Result of checking and rebuilding the declaration.
    pub state: RebuildState,
    pub(in crate::v2) is_value: bool,
    pub(in crate::v2) has_all_units: bool,
}

impl Segment<'_> {
    /// Keep what the reader holds of a clear blob or chunk body, for the
    /// comparison of a later `string_index`.
    fn retain_whole_unit(
        &mut self,
        position: u64,
        (digest, length): (Digest, u64),
        verified: bool,
    ) -> Result<(), TryReserveError> {
        if self.registry < crate::v2::snapshot::transport::REGISTRY {
            return Ok(());
        }
        let occurrence = unit_occurrence(digest, length, verified);
        self.summary_store
            .retain_units(position, crate::v2::summary::Units::Whole(occurrence))
    }

    /// Keep what the reader holds of each member of a clear pack.
    fn retain_pack_units<E>(
        &mut self,
        position: u64,
        members: &[Member<'_, E>],
    ) -> Result<(), TryReserveError> {
        if self.registry < crate::v2::snapshot::transport::REGISTRY {
            return Ok(());
        }
        let mut occurrences = Vec::new();
        occurrences.try_reserve_exact(members.len())?;
        for member in members {
            occurrences.push(match member {
                Member::Unit(unit, bytes) => unit_occurrence(unit.digest, bytes.len() as u64, true),
                Member::DamagedUnit(..) => crate::v2::summary::Occurrence::Unavailable,
                Member::Recipe(..) => crate::v2::summary::Occurrence::Ineligible,
            });
        }
        self.summary_store
            .retain_units(position, crate::v2::summary::Units::Members(occurrences))
    }
}

fn unit_occurrence(digest: Digest, length: u64, verified: bool) -> crate::v2::summary::Occurrence {
    if verified {
        crate::v2::summary::Occurrence::Verified { digest, length }
    } else {
        crate::v2::summary::Occurrence::Unavailable
    }
}

/// The blob declarations of a clear unit frame by ordinal: the blob frame, the
/// blob recipes and external declarations, and the blob members of a pack,
/// each with the digest it names. `None` when the frame does not read.
pub(in crate::v2) fn blob_declarations(
    kind: FrameType,
    content: Fields<'_>,
    bytes: &[u8],
    registry: NonZeroU64,
) -> Option<Vec<(u64, Digest)>> {
    let mut names = Vec::new();
    forward::inspect(kind, content, bytes, registry, |index, record| {
        if let forward::Record::Declaration {
            kind: FrameType::Blob | FrameType::Recipe | FrameType::External,
            name,
            ..
        } = record
        {
            push(&mut names, (index, name.digest))?;
        }
        Ok(())
    })
    .ok()?;
    Some(names)
}

pub(super) struct RefusedStateRecipe {
    result: usize,
    missing: FastSet<Digest>,
}

/// A chunk declaration whose digest has no reference in its segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnreferencedUnit {
    /// File offset of the frame that declares the chunk.
    pub offset: usize,
    /// Zero-based position in the pack directory, if any.
    pub member: Option<usize>,
    /// The digest claimed by the chunk.
    pub digest: Digest,
}

#[derive(Default)]
pub(super) struct UnitUsage {
    chunks: Vec<UnreferencedUnit>,
    referenced: FastSet<Digest>,
}

impl UnitUsage {
    fn unit(
        &mut self,
        unit: UnitDeclaration<'_>,
        offset: usize,
        member: Option<usize>,
    ) -> Result<(), TryReserveError> {
        match unit.kind {
            UnitKind::Chunk => push(
                &mut self.chunks,
                UnreferencedUnit {
                    offset,
                    member,
                    digest: unit.digest,
                },
            ),
            UnitKind::Blob(_) => self.reference(unit.digest),
        }
    }

    fn reference(&mut self, digest: Digest) -> Result<(), TryReserveError> {
        if !self.referenced.contains(&digest) {
            self.referenced.try_reserve(1)?;
            self.referenced.insert(digest);
        }
        Ok(())
    }

    pub(super) fn report(
        &mut self,
        output: &mut Vec<UnreferencedUnit>,
    ) -> Result<(), TryReserveError> {
        for chunk in self.chunks.drain(..) {
            if !self.referenced.contains(&chunk.digest) {
                push(output, chunk)?;
            }
        }
        Ok(())
    }
}

impl purrdf_hash::error::StructuredError for RebuildResult {
    purrdf_hash::error_visit! {
        @record self { offset, member, name, state, is_value, has_all_units } => "gts-v2-rebuild-result" {
            "offset" => ByteCount(self.offset as u128),
            "member" => Value(self.member.map_or(purrdf_hash::error::ErrorValue::Absent,
                |member| purrdf_hash::error::ErrorValue::Unsigned(member as u128))),
            "name" => Record(&self.name),
            "state" => Record(&self.state),
            "is_value" => Boolean(self.is_value),
            "has_all_units" => Boolean(self.has_all_units),
        }
    }
}

impl purrdf_hash::error::StructuredError for RebuildState {
    purrdf_hash::error_visit! {
        Verified => "gts-v2-rebuild-verified" {},
        MissingUnit => "gts-v2-rebuild-missing-unit" {},
        BlobLength => "gts-v2-rebuild-blob-length" {},
        BlobDigest => "gts-v2-rebuild-blob-digest" {},
        Refused { count } => "gts-v2-rebuild-refused" { "count" => ByteCount(u128::from(*count)) },
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RebuildBudget {
    scope: Option<super::ScopeTotal>,
    remaining: Option<u64>,
    admitted: u64,
}

impl RebuildBudget {
    pub(super) const fn new(limit: u64) -> Self {
        Self {
            remaining: Some(limit),
            scope: None,
            admitted: 0,
        }
    }

    pub(super) const fn total_refused(&self) -> bool {
        self.remaining.is_none()
    }

    pub(super) const fn admitted(&self) -> u64 {
        self.admitted
    }

    pub(super) fn begin_scope(&mut self, limits: Option<super::MarkLimits>) {
        self.scope = limits.map(|m| super::ScopeTotal::new(m.rebuilt_bytes));
    }

    fn charge(&mut self, length: u64) -> Result<(), u64> {
        let total = self.admitted.saturating_add(length);
        let Some(remaining) = self.remaining.and_then(|n| n.checked_sub(length)) else {
            self.remaining = None;
            return Err(total);
        };
        if let Some(scope) = &mut self.scope {
            scope.charge(length)?;
        }
        self.remaining = Some(remaining);
        self.admitted = total;
        Ok(())
    }
}

pub(super) struct BlobClaim<'a> {
    name: ValueName,
    present: bool,
    media_type: Option<Cow<'a, str>>,
    offset: usize,
}

#[derive(Clone, Copy)]
enum UnitKind<M> {
    Chunk,
    Blob(Option<M>),
}

#[derive(Clone, Copy)]
pub(in crate::v2) struct UnitDeclaration<'a> {
    pub(in crate::v2) digest: Digest,
    kind: UnitKind<&'a str>,
}

impl<'a> UnitDeclaration<'a> {
    pub(in crate::v2) const fn is_blob(self) -> bool {
        matches!(self.kind, UnitKind::Blob(_))
    }

    pub(in crate::v2) fn read(
        fields: &mut Fields<'a>,
        blob: bool,
        registry: NonZeroU64,
    ) -> Result<Self, ReadFailure> {
        fields.record(if blob { 2 } else { 1 })?;
        let digest = *fields.fixed_bytes()?;
        let kind = if blob {
            UnitKind::Blob(media_type(fields, registry)?)
        } else {
            UnitKind::Chunk
        };
        Ok(Self { digest, kind })
    }
}

#[derive(Clone, Copy)]
enum RecipeKind<M> {
    Blob(Option<M>),
    Value,
}

impl<'a> RecipeKind<&'a str> {
    fn hold<M>(
        self,
        retain: impl FnOnce(&'a str) -> Result<M, ReadFailure>,
    ) -> Result<RecipeKind<M>, ReadFailure> {
        Ok(match self {
            Self::Blob(media_type) => RecipeKind::Blob(media_type.map(retain).transpose()?),
            Self::Value => RecipeKind::Value,
        })
    }
}

#[derive(Clone, Copy)]
pub(in crate::v2) struct RecipeDeclaration<'a> {
    pub(in crate::v2) name: ValueName,
    kind: RecipeKind<&'a str>,
    entry_count: u64,
    count_offset: usize,
}

impl<'a> RecipeDeclaration<'a> {
    pub(in crate::v2) const fn is_blob(self) -> bool {
        matches!(self.kind, RecipeKind::Blob(_))
    }
    pub(in crate::v2) fn read(
        fields: &mut Fields<'a>,
        blob: bool,
        registry: NonZeroU64,
    ) -> Result<Self, ReadFailure> {
        fields.record(if blob { 4 } else { 3 })?;
        let digest = *fields.fixed_bytes()?;
        let length = fields.uint()?;
        let kind = if blob {
            RecipeKind::Blob(media_type(fields, registry)?)
        } else {
            RecipeKind::Value
        };
        let count_offset = fields.offset();
        let entry_count = fields.uint()?;
        Ok(Self {
            name: ValueName { digest, length },
            kind,
            entry_count,
            count_offset,
        })
    }

    fn entries(self, bytes: &[u8], offset: usize) -> Result<Vec<Entry>, ReadFailure> {
        self.collect_entries(bytes, offset, |entry, _| entry)
    }

    pub(in crate::v2) fn collect_entries<T>(
        self,
        bytes: &[u8],
        offset: usize,
        mut map: impl FnMut(Entry, u64) -> T,
    ) -> Result<Vec<T>, ReadFailure> {
        let mut entries = Vec::new();
        self.visit_entries(bytes, offset, |entry, end| {
            push(&mut entries, map(entry, end)).map_err(ReadFailure::from)
        })?;
        Ok(entries)
    }

    fn visit_entries(
        self,
        bytes: &[u8],
        offset: usize,
        mut visit: impl FnMut(Entry, u64) -> Result<(), ReadFailure>,
    ) -> Result<RecipeEntries<'_>, ReadFailure> {
        if self.entry_count < 1 + u64::from(matches!(self.kind, RecipeKind::Blob(_))) {
            return Err(WireError::new(MalformedReason::OutOfRange, self.count_offset).into());
        }
        let mut fields = Fields::at(bytes, offset);
        let count = fields.array()?;
        let recipe = RecipeEntries {
            name: self.name,
            bytes: fields.remaining(),
            offset: fields.offset(),
            count,
            pack_units: None,
        };
        let mut zero = None;
        let mut overflow = None;
        let mut total = 0_u64;
        for _ in 0..count {
            let (entry, offset) = read_entry(&mut fields)?;
            if entry.length == 0 {
                zero.get_or_insert(offset);
            }
            if let Some(next) = total.checked_add(entry.length) {
                total = next;
            } else {
                overflow.get_or_insert(offset);
            }
            visit((entry, offset), total)?;
        }
        fields.finish()?;
        if count != self.entry_count {
            return Err(WireError::new(MalformedReason::InconsistentCounts, offset).into());
        }
        if let Some(offset) = zero.or(overflow) {
            return Err(WireError::new(MalformedReason::OutOfRange, offset).into());
        }
        if total != self.name.length {
            return Err(WireError::new(MalformedReason::InconsistentCounts, offset).into());
        }
        Ok(recipe)
    }
}

impl<'a> GraphReader<'a, '_> {
    pub(super) fn observe_blob_frame(
        &mut self,
        kind: FrameType,
        mut content: Fields<'a>,
        bytes: Cow<'a, [u8]>,
        location: (usize, u64),
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadFailure> {
        match kind {
            FrameType::Chunk | FrameType::Blob => {
                let declared =
                    UnitDeclaration::read(&mut content, kind == FrameType::Blob, segment.registry)?;
                segment.unit_usage.unit(declared, location.0, None)?;
                if let UnitKind::Blob(media_type) = declared.kind {
                    self.claim_blob(
                        ValueName {
                            digest: declared.digest,
                            length: bytes.len() as u64,
                        },
                        true,
                        media_type.map(Cow::Borrowed),
                        location.0,
                    )?;
                }
                let verified = self.verify_blob_unit(declared, &bytes, location.0)?;
                segment.retain_whole_unit(
                    location.1,
                    (declared.digest, bytes.len() as u64),
                    verified.is_some(),
                )?;
                let Some(name) = verified else {
                    return Ok(());
                };
                let media = match declared.kind {
                    UnitKind::Chunk => UnitKind::Chunk,
                    UnitKind::Blob(media) => UnitKind::Blob(media.map(Cow::Borrowed)),
                };
                let target = super::SubstringTarget {
                    segment: segment.file_ordinal,
                    position: location.1,
                    member: None,
                    name,
                };
                self.store_unit(location.0, target, media, || Ok(bytes), segment)?;
            }
            FrameType::Recipe | FrameType::Value => {
                let recipe = RecipeDeclaration::read(
                    &mut content,
                    kind == FrameType::Recipe,
                    segment.registry,
                )?;
                let entries = recipe.entries(&bytes, 0)?;
                self.rebuild_and_store(
                    recipe.name,
                    recipe.kind.hold(|text| Ok(Cow::Borrowed(text)))?,
                    &entries,
                    segment,
                    |_| None,
                    (location.0, None),
                )?;
            }
            FrameType::Pack => match bytes {
                Cow::Borrowed(bytes) => {
                    self.read_pack(content, bytes, location, segment, |unit| {
                        Ok(Cow::Borrowed(unit))
                    })?;
                }
                Cow::Owned(bytes) => {
                    self.read_pack(content, &bytes, location, segment, copy_unit)?;
                }
            },
            FrameType::External => self.external(content, segment.registry, location.0, |s| {
                Ok(Cow::Borrowed(s))
            })?,
            _ => return Err(ReadFailure::Frame(kind)),
        }
        Ok(())
    }

    fn claim_blob(
        &mut self,
        name: ValueName,
        present: bool,
        media_type: Option<Cow<'a, str>>,
        offset: usize,
    ) -> Result<(), TryReserveError> {
        push(
            &mut self.blob_claims,
            BlobClaim {
                name,
                present,
                media_type,
                offset,
            },
        )
    }

    pub(super) fn fold_blob_claims(&mut self) -> Result<(), TryReserveError> {
        self.blob_claims
            .sort_unstable_by_key(|claim| (claim.name.digest, claim.name.length));
        for claim in self.blob_claims.drain(..) {
            let set = &mut self.graph.blob_set;
            if set
                .last()
                .is_none_or(|entry| entry.name.digest != claim.name.digest)
            {
                push(
                    set,
                    BlobEntry {
                        name: claim.name,
                        present: false,
                        media_types: Vec::new(),
                    },
                )?;
            }
            let entry = set
                .last_mut()
                .expect("each claim belongs to the current entry");
            entry.present |= claim.present;
            if claim.name.length != entry.name.length {
                push(&mut self.graph.blob_length_conflicts, claim.offset)?;
            }
            if let Some(media_type) = claim.media_type {
                push(&mut entry.media_types, media_type)?;
            }
        }
        for entry in &mut self.graph.blob_set {
            entry
                .media_types
                .sort_unstable_by(|a, b| media_type_order(a, b));
            entry.media_types.dedup();
        }
        self.graph.blob_length_conflicts.sort_unstable();
        Ok(())
    }

    fn note_incomplete_blob(&mut self, offset: usize) {
        let first = &mut self.graph.first_incomplete_blob;
        *first = Some(first.map_or(offset, |earlier| earlier.min(offset)));
    }

    fn verify_blob_unit(
        &mut self,
        unit: UnitDeclaration<'_>,
        bytes: &[u8],
        offset: usize,
    ) -> Result<Option<ValueName>, ReadFailure> {
        let name = ValueName::of(bytes);
        if name.digest == unit.digest {
            Ok(Some(name))
        } else {
            push(&mut self.graph.damaged_unit_offsets, offset)?;
            self.note_incomplete_blob(offset);
            push(
                &mut self.graph.frame_failures,
                ReadError {
                    offset,
                    failure: ReadFailure::BlobDigest,
                },
            )?;
            Ok(None)
        }
    }

    pub(super) fn opened_blob(
        &mut self,
        kind: FrameType,
        content: Fields<'_>,
        bytes: &[u8],
        location: (usize, u64),
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadFailure> {
        match kind {
            FrameType::Pack => self.read_pack(content, bytes, location, segment, copy_unit),
            FrameType::External => self.external(content, segment.registry, location.0, copy_text),
            _ => Err(ReadFailure::Frame(kind)),
        }
    }

    fn external<'content>(
        &mut self,
        content: Fields<'content>,
        registry: NonZeroU64,
        offset: usize,
        retain: impl Fn(&'content str) -> Result<Cow<'a, str>, ReadFailure>,
    ) -> Result<(), ReadFailure> {
        let (name, media) = read_external(content, registry)?;
        let media_type = media.map(&retain).transpose()?;
        self.claim_blob(name, false, media.map(retain).transpose()?, offset)?;
        push(
            &mut self.graph.external_blobs,
            ExternalBlob {
                offset,
                name,
                media_type,
            },
        )?;
        Ok(())
    }

    fn store_unit(
        &mut self,
        offset: usize,
        target: super::SubstringTarget,
        kind: UnitKind<Cow<'a, str>>,
        retain: impl FnOnce() -> Result<Cow<'a, [u8]>, ReadFailure>,
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadFailure> {
        let name = target.name;
        let clear = segment.opening_pack.is_none();
        if clear {
            segment.sealed_only_units.remove(&name.digest);
        } else if !segment.units.contains_key(&name.digest) {
            segment.sealed_only_units.try_reserve(1)?;
            segment.sealed_only_units.insert(name.digest);
        }
        segment.units.try_reserve(1)?;
        let substrings = self.graph.substrings.as_mut().filter(|_| clear);
        let unit = match kind {
            UnitKind::Blob(media_type) => {
                let index = self.graph.blobs.len();
                if let Some(key) = segment.opening_pack
                    && self.cryptographic.verification.is_some()
                {
                    let id = segment
                        .keys
                        .opened_id(key)
                        .ok_or(ReadFailure::SegmentKeyUnavailable)?;
                    push(&mut self.graph.private_members.0, (index, id))?;
                }
                push(
                    &mut self.graph.blobs,
                    VerifiedBlob {
                        offset,
                        name,
                        media_type,
                        bytes: retain()?,
                        protected: !clear,
                    },
                )?;
                if let Some(substrings) = substrings {
                    substrings.record(target, super::substrings::BodyLocation::Blob(index))?;
                }
                Unit::Blob(index)
            }
            UnitKind::Chunk => match substrings {
                Some(substrings) => {
                    Unit::ObservedChunk(substrings.record_retained_unit(target, retain()?)?)
                }
                None => Unit::Chunk(retain()?),
            },
        };
        segment.units.entry(name.digest).or_insert(unit);
        Ok(())
    }

    fn rebuild<'p>(
        entries: &[Entry],
        unit: impl Fn(&Digest) -> Option<&'p [u8]>,
    ) -> Result<Vec<u8>, ReadFailure> {
        let mut output = Vec::new();
        for &(entry, _) in entries {
            let bytes = unit(&entry.digest).ok_or(ReadFailure::MissingUnit(entry))?;
            if bytes.len() as u64 != entry.length {
                return Err(ReadFailure::UnitLength(entry));
            }
            output.try_reserve(bytes.len())?;
            output.extend_from_slice(bytes);
        }
        Ok(output)
    }

    pub(super) fn settle_state_recipe_units(&mut self, segment: &mut Segment<'_>) {
        for recipe in segment.refused_state_recipes.drain(..) {
            self.graph.rebuilds[recipe.result].has_all_units = recipe
                .missing
                .iter()
                .all(|digest| segment.units.contains_key(digest));
        }
    }

    fn rebuild_and_store<'p>(
        &mut self,
        name: ValueName,
        kind: RecipeKind<Cow<'a, str>>,
        entries: &[Entry],
        segment: &mut Segment<'a>,
        pack_unit: impl Fn(&Digest) -> Option<&'p [u8]>,
        (offset, member): (usize, Option<usize>),
    ) -> Result<(), ReadFailure> {
        for (entry, _) in entries {
            segment.unit_usage.reference(entry.digest)?;
            if segment.opening_pack.is_none()
                && segment.sealed_only_units.contains(&entry.digest)
                && pack_unit(&entry.digest).is_none()
                && self.graph.seal_scope_violations.last() != Some(&offset)
            {
                push(&mut self.graph.seal_scope_violations, offset)?;
            }
        }
        let is_value = matches!(kind, RecipeKind::Value);
        if let RecipeKind::Blob(media_type) = &kind {
            let media_type = match media_type {
                Some(Cow::Borrowed(text)) => Some(Cow::Borrowed(*text)),
                Some(Cow::Owned(text)) => Some(copy_text(text)?),
                None => None,
            };
            self.claim_blob(name, true, media_type, offset)?;
        }
        let refused = self.rebuilt.charge(name.length).err();
        // P8-40 and P8-42 keep opened units in the key holder's index.
        // A scope warning does not change the fold or grant substring access.
        let unit = |digest: &Digest| {
            segment
                .units
                .get(digest)
                .map_or_else(|| pack_unit(digest), |unit| self.unit_bytes(unit))
        };
        let mut missing = FastSet::default();
        let (result, has_all_units) = if refused.is_some() {
            // A refused recipe did not rebuild. For the named state's
            // classification, its segment's unit index runs through the commit.
            if self.state_replay && !is_value {
                for (entry, _) in entries {
                    if !missing.contains(&entry.digest) && unit(&entry.digest).is_none() {
                        missing.try_reserve(1)?;
                        missing.insert(entry.digest);
                    }
                }
            }
            (
                Err(ReadFailure::RebuildCapacity(name)),
                self.state_replay && !is_value && missing.is_empty(),
            )
        } else {
            let rebuilt = Self::rebuild(entries, unit);
            let has_all_units = match &rebuilt {
                Ok(_) => true,
                Err(ReadFailure::UnitLength(_)) if !is_value => {
                    // A length failure stops the rebuild. Compaction still
                    // needs to know whether all its units were available.
                    entries
                        .iter()
                        .all(|(entry, _)| unit(&entry.digest).is_some())
                }
                Err(_) => false,
            };
            (
                rebuilt.and_then(|bytes| self.store_rebuild(offset, name, kind, bytes)),
                has_all_units,
            )
        };
        let state = match result {
            Ok(()) => RebuildState::Verified,
            Err(failure) => {
                let state = match (&failure, refused) {
                    (ReadFailure::RebuildCapacity(_), Some(count)) => {
                        RebuildState::Refused { count }
                    }
                    (ReadFailure::MissingUnit(_), _) => RebuildState::MissingUnit,
                    (ReadFailure::UnitLength(_), _) => RebuildState::BlobLength,
                    (
                        ReadFailure::BlobDigest | ReadFailure::Fold(FoldError::ValueClaim { .. }),
                        _,
                    ) => RebuildState::BlobDigest,
                    _ => return Err(failure),
                };
                if is_value {
                    // The declaration remains a candidate for later terms.
                    if matches!(state, RebuildState::Refused { .. }) {
                        self.values.record_refusal(name)
                    } else {
                        self.values.record(name, None)
                    }
                    .map_err(ReadFailure::Fold)?;
                } else if matches!(state, RebuildState::Refused { .. }) {
                    self.graph.note_content_omission(offset);
                } else {
                    self.note_incomplete_blob(offset);
                }
                push(
                    &mut self.graph.frame_failures,
                    ReadError { offset, failure },
                )?;
                state
            }
        };
        let rebuild_index = self.graph.rebuilds.len();
        push(
            &mut self.graph.rebuilds,
            RebuildResult {
                offset,
                member,
                name,
                state,
                is_value,
                has_all_units,
            },
        )?;
        if !missing.is_empty() {
            push(
                &mut segment.refused_state_recipes,
                RefusedStateRecipe {
                    result: rebuild_index,
                    missing,
                },
            )?;
        }
        Ok(())
    }

    fn store_rebuild(
        &mut self,
        offset: usize,
        name: ValueName,
        kind: RecipeKind<Cow<'a, str>>,
        output: Vec<u8>,
    ) -> Result<(), ReadFailure> {
        match kind {
            RecipeKind::Blob(media_type) => {
                if ValueName::of(&output) != name {
                    return Err(ReadFailure::BlobDigest);
                }
                push(
                    &mut self.graph.blobs,
                    VerifiedBlob {
                        offset,
                        name,
                        media_type,
                        bytes: Cow::Owned(output),
                        protected: self.sealing.is_some(),
                    },
                )?;
            }
            RecipeKind::Value => self
                .values
                .record(name, Some(output))
                .map_err(ReadFailure::Fold)?,
        }
        Ok(())
    }

    fn read_pack<'p>(
        &mut self,
        content: Fields<'_>,
        bytes: &'p [u8],
        (offset, position): (usize, u64),
        segment: &mut Segment<'a>,
        retain: impl Fn(&'p [u8]) -> Result<Cow<'a, [u8]>, ReadFailure>,
    ) -> Result<(), ReadFailure> {
        let pack = Pack::from_frame(content, bytes, segment.registry)?;
        let mut members = pack.members()?;
        if self.stop_after_segment
            && segment.canonical_claim
            && let Some(region) = members.iter().find_map(|member| {
                use crate::v2::canonical::PackRegion;
                match member {
                    Member::Unit(
                        UnitDeclaration {
                            kind: UnitKind::Blob(_),
                            ..
                        },
                        _,
                    ) => Some(PackRegion::Blob),
                    Member::Recipe(recipe, _) => Some(match recipe.kind {
                        RecipeKind::Blob(_) => PackRegion::Blob,
                        RecipeKind::Value => PackRegion::Value,
                    }),
                    _ => None,
                }
            })
        {
            push(&mut self.graph.pack_regions, (offset, region))?;
        }
        let mut units = FastMap::default();
        let mut private_unit_count = 0;
        for (member_index, member) in members.iter_mut().enumerate() {
            if let Member::Unit(unit, bytes) = member {
                segment.unit_usage.unit(*unit, offset, Some(member_index))?;
                if let Some(key) = segment.opening_pack {
                    private_unit_count += 1;
                    segment
                        .members
                        .unit(key, unit.digest, position, member_index)?;
                }
                segment
                    .index_content
                    .record_unit(unit.digest, position, member_index)?;
                if let UnitKind::Blob(media_type) = unit.kind {
                    self.claim_blob(
                        ValueName {
                            digest: unit.digest,
                            length: bytes.len() as u64,
                        },
                        true,
                        media_type.map(copy_text).transpose()?,
                        offset,
                    )?;
                }
                if self.verify_blob_unit(*unit, bytes, offset)?.is_some() {
                    units.try_reserve(1)?;
                    units.entry(unit.digest).or_insert(*bytes);
                } else {
                    *member = Member::DamagedUnit(*unit, bytes);
                }
            }
        }
        if segment.opening_pack.is_some() {
            segment.members.layout.pack_count(private_unit_count);
        }
        if segment.opening_pack.is_none() {
            segment.retain_pack_units(position, &members)?;
        }
        for (member_index, member) in members.into_iter().enumerate() {
            match member {
                Member::DamagedUnit(..) => {}
                Member::Unit(unit, bytes) => {
                    let target = super::SubstringTarget {
                        segment: segment.file_ordinal,
                        position,
                        member: Some(member_index as u64),
                        name: ValueName {
                            digest: unit.digest,
                            length: bytes.len() as u64,
                        },
                    };
                    let kind = match unit.kind {
                        UnitKind::Chunk => {
                            if self.reuse_pack_chunk(target, bytes, segment)? {
                                continue;
                            }
                            UnitKind::Chunk
                        }
                        UnitKind::Blob(media) => UnitKind::Blob(media.map(copy_text).transpose()?),
                    };
                    self.store_unit(offset, target, kind, || retain(bytes), segment)?;
                }
                Member::Recipe(recipe, entries) => {
                    self.rebuild_and_store(
                        recipe.name,
                        recipe.kind.hold(copy_text)?,
                        &entries,
                        segment,
                        |id| units.get(id).copied(),
                        (offset, Some(member_index)),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn reuse_pack_chunk(
        &mut self,
        target: super::SubstringTarget,
        bytes: &[u8],
        segment: &mut Segment<'a>,
    ) -> Result<bool, TryReserveError> {
        let digest = &target.name.digest;
        let Some(previous) = segment.units.get(digest) else {
            return Ok(false);
        };
        if segment.opening_pack.is_some() {
            return Ok(true);
        }
        segment.sealed_only_units.remove(digest);
        self.graph
            .substrings
            .as_mut()
            .map_or(Ok(true), |substrings| {
                substrings.reuse_chunk(target, bytes, previous)
            })
    }
}

#[derive(Clone, Copy)]
enum Declaration<'a> {
    Unit(UnitDeclaration<'a>),
    Recipe(RecipeDeclaration<'a>),
}

struct DirectoryEntry<'a> {
    declaration: Declaration<'a>,
    length: u64,
    length_offset: usize,
}

pub(in crate::v2) enum Member<'a, E> {
    Unit(UnitDeclaration<'a>, &'a [u8]),
    DamagedUnit(UnitDeclaration<'a>, &'a [u8]),
    Recipe(RecipeDeclaration<'a>, E),
}

/// Only a future media option can leave a recipe without a shallow
/// grammar error. A value has no such option. Pack members also carry
/// their own tags and declarations before their opaque bodies.
pub(in crate::v2) fn precedes_depth(
    kind: FrameType,
    mut content: Fields<'_>,
    prefix: &[u8],
    registry: NonZeroU64,
) -> Result<bool, crate::v2::PayloadResourceError> {
    let error = if kind == FrameType::Recipe {
        RecipeDeclaration::read(&mut content, true, registry).err()
    } else {
        Pack::from_frame(content, prefix, registry).err()
    };
    match error {
        Some(ReadFailure::Content(ContentError::UnknownEnumeration { .. })) => Ok(false),
        Some(ReadFailure::Fold(FoldError::Resource(error))) => {
            Err(crate::v2::PayloadResourceError::Reserve(error))
        }
        _ => Ok(true),
    }
}

pub(in crate::v2) struct Pack<'a> {
    directory: Vec<DirectoryEntry<'a>>,
    bodies: &'a [u8],
    body_offset: usize,
}

impl<'a> Pack<'a> {
    pub(in crate::v2) fn from_frame(
        mut content: Fields<'_>,
        bytes: &'a [u8],
        registry: NonZeroU64,
    ) -> Result<Self, ReadFailure> {
        content.record(2)?;
        let declared_count = content.positive(MalformedReason::OutOfRange)?.get();
        let length_offset = content.offset();
        let declared_length = content.uint()?;
        let (pack, unit_length) = Self::decode(bytes, Some(declared_count), registry)?;
        if unit_length != u128::from(declared_length) {
            return Err(WireError::new(MalformedReason::InconsistentCounts, length_offset).into());
        }
        Ok(pack)
    }

    fn decode(
        bytes: &'a [u8],
        declared_count: Option<u64>,
        registry: NonZeroU64,
    ) -> Result<(Self, u128), ReadFailure> {
        let mut fields = Fields::new(bytes);
        fields.record(2)?;
        let count_offset = fields.offset();
        let count = fields.array()?;
        let mut directory = Vec::new();
        let mut total = 0_u128;
        let mut unit_length = 0_u128;
        for _ in 0..count {
            fields.record(3)?;
            let declaration = match content_enum(&mut fields, 4, registry)? {
                1 => Declaration::Unit(UnitDeclaration::read(&mut fields, false, registry)?),
                2 => Declaration::Unit(UnitDeclaration::read(&mut fields, true, registry)?),
                3 => Declaration::Recipe(RecipeDeclaration::read(&mut fields, true, registry)?),
                4 => Declaration::Recipe(RecipeDeclaration::read(&mut fields, false, registry)?),
                _ => unreachable!("content enum admits only member kinds 1 through 4"),
            };
            let length_offset = fields.offset();
            let length = fields.uint()?;
            total += u128::from(length);
            if matches!(declaration, Declaration::Unit(_)) {
                unit_length += u128::from(length);
            }
            push(
                &mut directory,
                DirectoryEntry {
                    declaration,
                    length,
                    length_offset,
                },
            )?;
        }
        let bodies_offset = fields.offset();
        let bodies = fields.bytes()?;
        let body_offset = fields.offset() - bodies.len();
        fields.finish()?;
        if declared_count.is_some_and(|declared| count != declared) {
            return Err(WireError::new(MalformedReason::InconsistentCounts, count_offset).into());
        }
        if total != bodies.len() as u128 {
            return Err(WireError::new(MalformedReason::InconsistentCounts, bodies_offset).into());
        }
        Ok((
            Self {
                directory,
                bodies,
                body_offset,
            },
            unit_length,
        ))
    }

    /// Derive the pack content and member-index addresses from the directory and verified bodies.
    pub(in crate::v2) fn for_sealing(
        bytes: &'a [u8],
    ) -> Result<(u64, u64, PackUnitLocations), ReadFailure> {
        let (pack, unit_length) = Self::decode(bytes, None, NonZeroU64::MIN)?;
        let count = pack.directory.len() as u64;
        if count == 0 {
            return Err(WireError::new(MalformedReason::OutOfRange, 0).into());
        }
        let length = u64::try_from(unit_length)
            .map_err(|_| WireError::new(MalformedReason::OutOfRange, 0))?;
        let mut units = Vec::new();
        pack.visit_members(
            |recipe, bytes, offset| {
                recipe
                    .visit_entries(bytes, offset, |_, _| Ok(()))
                    .map(|_| ())
            },
            |i, member| {
                if let Member::Unit(unit, body) = member {
                    if ValueName::of(body).digest != unit.digest {
                        return Err(ReadFailure::BlobDigest);
                    }
                    push(&mut units, (unit.digest, i as u64))?;
                }
                Ok(())
            },
        )?;
        Ok((count, length, units))
    }

    pub(in crate::v2) fn members(self) -> Result<Vec<Member<'a, Vec<Entry>>>, ReadFailure> {
        self.members_with(RecipeDeclaration::entries)
    }

    pub(in crate::v2) fn members_with<E>(
        self,
        recipe_entries: impl FnMut(RecipeDeclaration<'a>, &'a [u8], usize) -> Result<E, ReadFailure>,
    ) -> Result<Vec<Member<'a, E>>, ReadFailure> {
        let mut members = Vec::new();
        members.try_reserve_exact(self.directory.len())?;
        self.visit_members(recipe_entries, |_, member| {
            members.push(member);
            Ok(())
        })?;
        Ok(members)
    }

    fn visit_members<E>(
        self,
        mut recipe_entries: impl FnMut(RecipeDeclaration<'a>, &'a [u8], usize) -> Result<E, ReadFailure>,
        mut visit: impl FnMut(usize, Member<'a, E>) -> Result<(), ReadFailure>,
    ) -> Result<(), ReadFailure> {
        let mut bodies = self.bodies;
        let mut offset = self.body_offset;
        for (i, entry) in self.directory.into_iter().enumerate() {
            let length = usize::try_from(entry.length).expect("the total length fits this payload");
            let (bytes, rest) = bodies.split_at(length);
            let member = match entry.declaration {
                Declaration::Unit(unit) => {
                    if matches!(unit.kind, UnitKind::Chunk) && length == 0 {
                        return Err(WireError::new(
                            MalformedReason::OutOfRange,
                            entry.length_offset,
                        )
                        .into());
                    }
                    Member::Unit(unit, bytes)
                }
                Declaration::Recipe(recipe) => {
                    Member::Recipe(recipe, recipe_entries(recipe, bytes, offset)?)
                }
            };
            visit(i, member)?;
            bodies = rest;
            offset += length;
        }
        Ok(())
    }
}

pub(in crate::v2) fn read_external(
    mut content: Fields<'_>,
    registry: NonZeroU64,
) -> Result<(ValueName, Option<&str>), ReadFailure> {
    content.record(3)?;
    content.record(2)?;
    content_enum(&mut content, BLAKE3_256, registry)?;
    let digest = *content.fixed_bytes()?;
    let length = content.uint()?;
    let media_type = media_type(&mut content, registry)?;
    Ok((ValueName { digest, length }, media_type))
}

fn copy_unit<'a>(bytes: &[u8]) -> Result<Cow<'a, [u8]>, ReadFailure> {
    let mut output = Vec::new();
    output.try_reserve_exact(bytes.len())?;
    output.extend_from_slice(bytes);
    Ok(Cow::Owned(output))
}

fn copy_text<'a>(text: &str) -> Result<Cow<'a, str>, ReadFailure> {
    let mut output = String::new();
    output.try_reserve_exact(text.len())?;
    output.push_str(text);
    Ok(Cow::Owned(output))
}
