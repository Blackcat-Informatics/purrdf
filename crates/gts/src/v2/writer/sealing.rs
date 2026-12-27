// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Segment writer for mixed public history and explicitly selected sealed records.

use super::{Buffer, SegmentWriteError, SegmentWriter};
use crate::v2::{
    ContentError, FrameType, RdfFold,
    fields::Fields,
    rows::RowHeader,
    sealing::{InnerFrame, RecipientPublicKey, SealAddress, SealError, SegmentKey, WrapError},
};
use crate::{FastMap, cose::SigningKeyRef};
use purrdf_lex::cbor::head;
use std::{
    collections::TryReserveError,
    io::{self, Write},
};

/// An encoded P4 pack whose directory, body extents, recipes and unit digests have been checked.
pub struct PrivatePack<'a> {
    payload: &'a [u8],
    count: u64,
    unit_bytes: u64,
    units: Vec<([u8; 32], u64)>,
}
purrdf_hash::debug_non_exhaustive!(PrivatePack<'_> {});

impl<'a> PrivatePack<'a> {
    /// Validate the deterministic pack payload and derive its inner content and index entries.
    /// # Errors
    /// Returns a pack grammar error, unit digest mismatch or allocation refusal.
    pub fn from_payload(payload: &'a [u8]) -> Result<Self, crate::v2::ReadFailure> {
        let (count, unit_bytes, units) = crate::v2::read::blob::Pack::for_sealing(payload)?;
        Ok(Self {
            payload,
            count,
            unit_bytes,
            units,
        })
    }
}

/// A wrap recipient with fresh caller-generated randomness for this one use.
pub struct WrapRecipient<'a> {
    /// Validated recipient key.
    pub public: &'a RecipientPublicKey,
    /// A fresh uniform 64-byte randomizer for this encapsulation.
    pub randomness: &'a [u8; 64],
}

/// Key custody and audience parameters of one segment key entry.
#[derive(Clone, Copy)]
pub struct Audience<'a> {
    /// Key identifier chosen independently of the encryption key.
    pub id: [u8; 32],
    /// Unique separation for this file under this key.
    pub context: &'a [u8],
    /// Caller-held segment key.
    pub key: &'a SegmentKey,
    /// Recipients for this segment. Direct provisioning uses an empty slice.
    pub recipients: &'a [WrapRecipient<'a>],
}

/// Sealed writer preparation or publication failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum SealedWriteError {
    /// P8 key context is too long, or the key is undeclared or repeated.
    Key,
    /// The same recipient was requested twice.
    DuplicateRecipient,
    /// The frame or appended batch would break the mandatory sealed pack member-index layout.
    PackLayout,
    /// A raw dictionary would bypass the typed RDF writer's segment-wide term allocation.
    RawTerms,
    /// Encapsulation failed.
    Wrap(WrapError),
    /// Plaintext or usage admission failed.
    Seal(SealError),
    /// A raw row record is inconsistent with its decoded payload.
    Content(ContentError),
    /// Header or buffer failure.
    Io(io::Error),
    /// Storage refusal.
    Allocation(TryReserveError),
    /// An ordinary GTS frame write failed.
    Segment(SegmentWriteError),
    /// The content record or payload holds an item at depth 1025.
    Nesting,
}
thin_rust_error::variant_from!(SealedWriteError { Wrap(WrapError), Seal(SealError), Content(ContentError), Io(io::Error), Allocation(TryReserveError), Segment(SegmentWriteError) });

impl std::fmt::Display for SealedWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Key => f.write_str(
                "undeclared or repeated segment key identifier, or context longer than 64 bytes",
            ),
            Self::DuplicateRecipient => f.write_str("duplicate audience recipient"),
            Self::PackLayout => {
                f.write_str("supply packs of a single member-index run in one private pack batch")
            }
            Self::RawTerms => f.write_str("write private term definitions through add_private_rdf"),
            Self::Wrap(cause) => cause.fmt(f),
            Self::Seal(cause) => cause.fmt(f),
            Self::Content(cause) => cause.fmt(f),
            Self::Io(cause) => cause.fmt(f),
            Self::Allocation(cause) => cause.fmt(f),
            Self::Segment(cause) => cause.fmt(f),
            Self::Nesting => f.write_str("a sealed frame holds an item deeper than 1024 levels"),
        }
    }
}
impl std::error::Error for SealedWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Wrap(cause) => Some(cause),
            Self::Seal(cause) => Some(cause),
            Self::Content(cause) => Some(cause),
            Self::Io(cause) => Some(cause),
            Self::Allocation(cause) => Some(cause),
            Self::Segment(cause) => Some(cause),
            Self::Key
            | Self::DuplicateRecipient
            | Self::PackLayout
            | Self::RawTerms
            | Self::Nesting => None,
        }
    }
}
impl thin_rust_error::StructuredError for SealedWriteError {
    thin_rust_error::error_visit! {
        Key => "gts-v2-author-key" {},
        DuplicateRecipient => "gts-v2-author-duplicate-recipient" {},
        PackLayout => "gts-v2-author-pack-layout" {},
        RawTerms => "gts-v2-author-raw-terms" {},
        Nesting => "gts-v2-author-nesting" {},
        Wrap(cause) => "gts-v2-author-wrap" { "cause" => Cause(cause) },
        Seal(cause) => "gts-v2-author-seal" { "cause" => Cause(cause) },
        Content(cause) => "gts-v2-author-content" { "cause" => Cause(cause) },
        Io(cause) => "gts-v2-author-encoding" { "cause" => Cause(cause) },
        Allocation(cause) => "gts-v2-author-allocation" { "cause" => Cause(cause) },
        Segment(cause) => "gts-v2-author-segment" { "cause" => Cause(cause) },
    }
}

struct Entry<'a> {
    context: &'a [u8],
    key: &'a SegmentKey,
    declaration: Declaration,
    last_member_index: Option<(u64, usize)>,
}

enum Declaration {
    Pending { payload: Buffer, recipients: u64 },
    Emitted(u64),
}

/// Writer of a registry 3 segment, sharing the P1 frame, P5 prefix and P6 signing engine.
pub struct RecipientWriter<'keys, W> {
    writer: SegmentWriter<W>,
    keys: FastMap<[u8; 32], Entry<'keys>>,
    next: u64,
}
impl<'keys, W: Write> RecipientWriter<'keys, W> {
    /// Write the minimal registry 3 header.
    /// # Errors
    /// Returns the sink's header failure.
    pub fn new(sink: W) -> Result<Self, io::Error> {
        Ok(Self {
            writer: SegmentWriter::new(sink)?,
            keys: FastMap::default(),
            next: 0,
        })
    }
    /// Register caller-authorized recipients for a key. Its table entry is emitted on first use.
    /// # Errors
    /// Refuses a repeated key or recipient, invalid context, storage or encryption failure.
    pub fn add_audience(&mut self, audience: Audience<'keys>) -> Result<(), SealedWriteError> {
        if audience.context.len() > 64 || self.keys.contains_key(&audience.id) {
            return Err(SealedWriteError::Key);
        }
        let mut recipients = Vec::new();
        recipients.try_reserve_exact(audience.recipients.len())?;
        for r in audience.recipients {
            recipients.push((r.public.identifier(), r));
        }
        recipients.sort_unstable_by_key(|r| r.0);
        if recipients.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(SealedWriteError::DuplicateRecipient);
        }
        // Each suite 1 recipient is [1, recipient ID, key ID, encapsulation, wrapped key].
        const ROW_BYTES: usize = 2
            + 2 * (head::head_len(32) + 32)
            + head::head_len(1120)
            + 1120
            + head::head_len(48)
            + 48;
        let count = recipients.len() as u64;
        let mut payload = Buffer::default();
        let context = audience.context;
        let prefix_len = 4
            + head::head_len(32)
            + 32
            + head::head_len(context.len() as u64)
            + context.len()
            + head::head_len(count);
        payload.0.try_reserve_exact(
            recipients
                .len()
                .saturating_mul(ROW_BYTES)
                .saturating_add(prefix_len),
        )?;
        payload.write_all(&[0x82, 0x81, 0x83])?;
        head::write_bytes(&mut payload, &audience.id)?;
        payload.write_all(&[1])?;
        head::write_bytes(&mut payload, context)?;
        head::write_head(&mut payload, head::ARRAY, count)?;
        for (id, recipient) in recipients {
            let wrapped = recipient.public.wrap(
                &self.writer.opener,
                &audience.id,
                audience.key,
                recipient.randomness,
            )?;
            payload.write_all(&[0x85, 1])?;
            for part in [
                &id[..],
                &audience.id[..],
                &wrapped.encapsulation[..],
                &wrapped.wrapped[..],
            ] {
                head::write_bytes(&mut payload, part)?;
            }
        }
        let entry = Entry {
            context,
            key: audience.key,
            last_member_index: None,
            declaration: Declaration::Pending {
                payload,
                recipients: count,
            },
        };
        self.keys.try_reserve(1)?;
        self.keys.insert(audience.id, entry);
        Ok(())
    }
    /// Append public RDF through the normal term and row writer.
    /// # Errors
    /// Propagates a refusal of the RDF or an output failure.
    pub fn add_public_rdf(&mut self, fold: &RdfFold) -> Result<(), SegmentWriteError> {
        self.writer.add_rdf(fold)
    }
    /// Append private RDF under one audience. The dictionary and row coordinates
    /// include earlier public and opened private records of the same segment.
    /// Each emitted frame takes a reservation from the caller's global key counter.
    /// # Errors
    /// Returns RDF, key, reservation or sink failures.
    pub fn add_private_rdf(
        &mut self,
        id: &[u8; 32],
        fold: &RdfFold,
        mut reserve: impl FnMut() -> io::Result<u64>,
    ) -> Result<(), SealedWriteError> {
        use super::rdf::RdfFrameSink;
        if !self.keys.contains_key(id) {
            return Err(SealedWriteError::Key);
        }
        PrivateRdf {
            writer: self,
            id,
            reserve: &mut reserve,
        }
        .emit_rdf(fold)
    }
    /// Append a P5 commit with the caller's P6 signers.
    /// # Errors
    /// Propagates preparation and sink failures.
    pub fn add_signed_commit(
        &mut self,
        signers: &[SigningKeyRef<'_>],
    ) -> Result<[u8; 32], SegmentWriteError> {
        self.add_signed_commit_with_mode(signers, super::CompositeSigning::KeyRandomness)
    }

    /// Sign with the supplied ML-DSA mode. The caller can supply a fresh
    /// randomizer per signature or explicitly request deterministic signing.
    ///
    /// # Errors
    /// Propagates the same preparation and output failures as [`Self::add_signed_commit`],
    /// including failure of the supplied randomizer.
    pub fn add_signed_commit_with_mode<'a>(
        &mut self,
        signers: &[SigningKeyRef<'_>],
        mode: impl Into<super::CompositeSigning<'a>>,
    ) -> Result<[u8; 32], SegmentWriteError> {
        self.writer.add_signed_commit_with_mode(signers, mode)
    }
    /// Recover the underlying sink.
    #[must_use]
    pub fn into_inner(self) -> W {
        self.writer.into_inner()
    }
    /// Seal one non-pack record, emitting a new key entry immediately before its first seal.
    /// Write dictionary definitions with [`Self::add_private_rdf`] so subsequent
    /// public and private rows share the verified term coordinates.
    /// Use [`Self::add_private_packs`] for pack members and their required indexes.
    /// Before returning the use number, the callback durably spends that use across all
    /// aliases, holders and writer restarts for the same secret key. A failed output write
    /// consumes a reserved use. Distinct files under the same key require distinct contexts.
    /// # Errors
    /// Propagates preparation refusals before emission and poisons a torn writer.
    pub fn add_sealed(
        &mut self,
        id: &[u8; 32],
        inner: InnerFrame<'_>,
        reserve: impl FnOnce() -> io::Result<u64>,
    ) -> Result<[u8; 32], SealedWriteError> {
        if matches!(
            inner.kind,
            crate::v2::sealing::InnerKind::Pack | crate::v2::sealing::InnerKind::Members
        ) {
            return Err(SealedWriteError::PackLayout);
        }
        if inner.kind == crate::v2::sealing::InnerKind::Terms {
            return Err(SealedWriteError::RawTerms);
        }
        // P1 section 6.3a: the authenticated inner record is a root, so its
        // content stands one level below it and the decoded payload is a root
        // of its own. No writer encodes an item at depth 1025 of either.
        if !inner.within_nesting() {
            return Err(SealedWriteError::Nesting);
        }
        if let Some(kind) = inner.kind.frame()
            && let Some(header) = RowHeader::read_verified(
                kind,
                Fields::new(inner.content),
                crate::v2::snapshot::transport::REGISTRY,
            )
        {
            header?.decode(inner.payload)?;
        }
        self.seal_record(id, inner, reserve)
    }

    /// Seal an entire immutable carrier as a single blob with no public
    /// binding or media hint. Include its protected member index. Use
    /// a fresh audience with a unique context and durably reserve each
    /// seal across holders as for [`Self::add_private_packs`].
    ///
    /// # Errors
    /// Return an encoding, size, reservation, encryption or write failure.
    /// Discard the output after an interrupted batch.
    pub fn add_private_blob(
        &mut self,
        id: &[u8; 32],
        bytes: &[u8],
        reserve: impl FnMut() -> io::Result<u64>,
    ) -> Result<(), SealedWriteError> {
        let mut units = Vec::new();
        units.try_reserve_exact(1)?;
        let (digest, payload) = super::packs::private_blob(bytes)?;
        let payload = crate::v2::read::Plaintext(payload.0);
        units.push((digest, 0));
        let pack = PrivatePack {
            payload: payload.as_slice(),
            count: 1,
            unit_bytes: bytes.len() as u64,
            units,
        };
        self.add_private_packs(id, &[pack], reserve)
    }

    /// Seal a batch of validated P4 packs under one key, adding each mandatory member index.
    /// Supply the longest runs permitted by P8 in one call. A later batch under the same key
    /// can start only when its first pack would exceed the preceding run's member limit.
    /// Each pack and each index spends one durable key use through `reserve`.
    /// # Errors
    /// Refuses a run that would extend an already published index, an unavailable key use,
    /// or a storage failure. A partially published batch prevents further appends.
    pub fn add_private_packs(
        &mut self,
        id: &[u8; 32],
        packs: &[PrivatePack<'_>],
        mut reserve: impl FnMut() -> io::Result<u64>,
    ) -> Result<(), SealedWriteError> {
        self.writer.append_head()?;
        let entry = self.keys.get(id).ok_or(SealedWriteError::Key)?;
        let Some(first) = packs.first() else {
            return Ok(());
        };
        let previous = entry.last_member_index;
        if previous.is_some_and(|(_, n)| fits_member_run(n, first.units.len())) {
            return Err(SealedWriteError::PackLayout);
        }
        self.check_member_index_sizes(
            packs,
            previous.map_or(0, |p| p.0),
            matches!(&entry.declaration, Declaration::Pending { .. }),
        )?;
        let head = self.writer.head;
        let result = self.seal_pack_runs(id, packs, previous.map_or(0, |p| p.0), &mut reserve);
        if result.is_err() && self.writer.head != head {
            self.writer.head = None;
        }
        result
    }

    fn check_member_index_sizes(
        &self,
        mut packs: &[PrivatePack<'_>],
        mut previous: u64,
        fresh: bool,
    ) -> Result<(), SealedWriteError> {
        let mut ordinal = self
            .writer
            .range
            .count()
            .get()
            .checked_sub(1)
            .and_then(|n| n.checked_add(u64::from(fresh)))
            .ok_or(SegmentWriteError::RangeFull(crate::v2::RangeFull))?;
        while let Some((first, tail)) = packs.split_first() {
            let mut count = first.units.len();
            let mut end = 1;
            for next in tail {
                if !fits_member_run(count, next.units.len()) {
                    break;
                }
                count += next.units.len();
                end += 1;
            }
            let location_count = packs[..end]
                .iter()
                .try_fold(0usize, |total, pack| total.checked_add(pack.units.len()))
                .ok_or(SealError::Length)?;
            let run_length = u64::try_from(end)
                .map_err(|_| SegmentWriteError::RangeFull(crate::v2::RangeFull))?;
            let next_ordinal = ordinal
                .checked_add(run_length)
                .ok_or(SegmentWriteError::RangeFull(crate::v2::RangeFull))?;
            let locations = packs[..end].iter().enumerate().flat_map(|(offset, pack)| {
                let ordinal = ordinal + offset as u64;
                pack.units.iter().map(move |&(_, member)| (ordinal, member))
            });
            let payload_length = member_index_payload_length(location_count, locations)?;
            ordinal = next_ordinal;
            let content_length = 1usize
                .checked_add(head::head_len(previous))
                .and_then(|n| n.checked_add(head::head_len(count as u64)))
                .ok_or(SealError::Length)?;
            InnerFrame::check_size(content_length, payload_length)?;
            previous = ordinal;
            ordinal = ordinal
                .checked_add(1)
                .ok_or(SegmentWriteError::RangeFull(crate::v2::RangeFull))?;
            packs = &packs[end..];
        }
        Ok(())
    }

    fn seal_pack_runs(
        &mut self,
        id: &[u8; 32],
        mut packs: &[PrivatePack<'_>],
        mut previous: u64,
        reserve: &mut impl FnMut() -> io::Result<u64>,
    ) -> Result<(), SealedWriteError> {
        use crate::v2::sealing::InnerKind;
        let mut locations = Vec::new();
        while let Some((first, tail)) = packs.split_first() {
            let mut count = first.units.len();
            let mut end = 1;
            for next in tail {
                if !fits_member_run(count, next.units.len()) {
                    break;
                }
                count += next.units.len();
                end += 1;
            }
            locations.try_reserve_exact(count)?;
            let fresh = self
                .keys
                .get(id)
                .is_some_and(|entry| matches!(&entry.declaration, Declaration::Pending { .. }));
            let first_ordinal = self
                .writer
                .range
                .count()
                .get()
                .checked_sub(1)
                .and_then(|n| n.checked_add(u64::from(fresh)))
                .ok_or(SegmentWriteError::RangeFull(crate::v2::RangeFull))?;
            for (offset, pack) in packs[..end].iter().enumerate() {
                let ordinal = first_ordinal
                    .checked_add(offset as u64)
                    .ok_or(SegmentWriteError::RangeFull(crate::v2::RangeFull))?;
                locations.extend(pack.units.iter().map(|&(digest, i)| (digest, ordinal, i)));
            }
            locations.sort_unstable();
            let mut table = Buffer::default();
            crate::v2::index::write_member_table(&mut table, locations.iter())?;
            let mut content = Buffer::default();
            content.write_all(&[0x82])?;
            head::write_head(&mut content, head::UNSIGNED, previous)?;
            head::write_head(&mut content, head::UNSIGNED, count as u64)?;
            for pack in &packs[..end] {
                let mut content = Buffer::default();
                content.write_all(&[0x82])?;
                head::write_head(&mut content, head::UNSIGNED, pack.count)?;
                head::write_head(&mut content, head::UNSIGNED, pack.unit_bytes)?;
                self.seal_record(
                    id,
                    InnerFrame {
                        kind: InnerKind::Pack,
                        content: &content.0,
                        payload: pack.payload,
                    },
                    &mut *reserve,
                )?;
            }
            self.seal_record(
                id,
                InnerFrame {
                    kind: InnerKind::Members,
                    content: &content.0,
                    payload: &table.0,
                },
                &mut *reserve,
            )?;
            previous = self.writer.range.count().get() - 2;
            self.keys
                .get_mut(id)
                .ok_or(SealedWriteError::Key)?
                .last_member_index = Some((previous, count));
            locations.clear();
            packs = &packs[end..];
        }
        Ok(())
    }

    fn seal_record(
        &mut self,
        id: &[u8; 32],
        inner: InnerFrame<'_>,
        reserve: impl FnOnce() -> io::Result<u64>,
    ) -> Result<[u8; 32], SealedWriteError> {
        self.seal_record_by(id, inner, reserve, SegmentKey::seal_frame)
    }

    /// Writes one sealed frame whose inner record `seal` encrypts.
    fn seal_record_by<R, S>(
        &mut self,
        id: &[u8; 32],
        inner: InnerFrame<'_>,
        reserve: R,
        seal: S,
    ) -> Result<[u8; 32], SealedWriteError>
    where
        R: FnOnce() -> io::Result<u64>,
        S: FnOnce(
            &SegmentKey,
            SealAddress<'_>,
            InnerFrame<'_>,
            R,
        ) -> Result<crate::v2::sealing::SealedPayload, SealError>,
    {
        self.writer.append_head()?;
        let entry = self.keys.get_mut(id).ok_or(SealedWriteError::Key)?;
        let (index, fresh) = match entry.declaration {
            Declaration::Pending { .. } => (self.next, true),
            Declaration::Emitted(index) => (index, false),
        };
        let count = self.writer.range.count().get();
        if fresh && count >= u64::MAX - 1 {
            return Err(SegmentWriteError::RangeFull(crate::v2::RangeFull).into());
        }
        let ordinal = count - 1 + u64::from(fresh);
        let sealed = seal(
            entry.key,
            SealAddress {
                opener: &self.writer.opener,
                key_id: id,
                context: entry.context,
                index,
                ordinal,
            },
            inner,
            reserve,
        )?;
        if let Declaration::Pending {
            payload,
            recipients,
        } = &entry.declaration
        {
            self.writer.append(FrameType::Keys, &payload.0, |w| {
                w.write_all(&[0x82, 1])?;
                head::write_head(w, head::UNSIGNED, *recipients)
            })?;
            entry.declaration = Declaration::Emitted(index);
            self.next += 1;
        }
        Ok(self
            .writer
            .append(FrameType::Sealed, &sealed.ciphertext, |w| {
                w.write_all(&[0x83])?;
                head::write_head(w, head::UNSIGNED, index)?;
                head::write_head(w, head::UNSIGNED, ordinal)?;
                head::write_bytes(w, &sealed.synthetic)
            })?)
    }
}

fn fits_member_run(previous: usize, next: usize) -> bool {
    previous.saturating_add(next) <= crate::v2::sealing::MEMBERS_PER_RUN
}

fn member_index_payload_length(
    count: usize,
    locations: impl Iterator<Item = (u64, u64)>,
) -> Result<usize, SealError> {
    let count = u64::try_from(count).map_err(|_| SealError::Length)?;
    let mut length = head::head_len(count);
    for (ordinal, member) in locations {
        length = length
            .checked_add(35)
            .and_then(|n| n.checked_add(head::head_len(ordinal)))
            .and_then(|n| n.checked_add(head::head_len(member)))
            .ok_or(SealError::Length)?;
    }
    Ok(length)
}

purrdf_hash::debug_non_exhaustive!(WrapRecipient<'_> {});
purrdf_hash::debug_non_exhaustive!(Audience<'_> {});
impl<W> std::fmt::Debug for RecipientWriter<'_, W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecipientWriter").finish_non_exhaustive()
    }
}

struct PrivateRdf<'write, 'keys, W> {
    writer: &'write mut RecipientWriter<'keys, W>,
    id: &'write [u8; 32],
    reserve: &'write mut dyn FnMut() -> io::Result<u64>,
}
impl<W: Write> super::rdf::RdfFrameSink for PrivateRdf<'_, '_, W> {
    type Sink = W;
    type Error = SealedWriteError;
    fn segment(&mut self) -> &mut SegmentWriter<W> {
        &mut self.writer.writer
    }
    fn emit(
        &mut self,
        kind: FrameType,
        payload: &[u8],
        content: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    ) -> Result<(), Self::Error> {
        use crate::v2::sealing::InnerKind;
        let kind = match kind {
            FrameType::Terms => InnerKind::Terms,
            FrameType::Quads => InnerKind::Quads,
            FrameType::Annotations => InnerKind::Annotations,
            FrameType::ReifierBindings => InnerKind::ReifierBindings,
            FrameType::EmptyGraphs => InnerKind::EmptyGraphs,
            _ => return Err(io::Error::other("the RDF encoder emitted a non-RDF frame").into()),
        };
        let mut encoded = Buffer::default();
        content(&mut encoded)?;
        self.writer.seal_record(
            self.id,
            InnerFrame {
                kind,
                content: &encoded.0,
                payload,
            },
            &mut self.reserve,
        )?;
        Ok(())
    }
}

#[cfg(test)]
/// The content record and decoded payload of the one frame of a vector.
fn record(file: &[u8]) -> (Vec<u8>, Vec<u8>) {
    use crate::v2::{FrameField, Item};
    let start = Item::first(file).unwrap().unwrap().bytes().len();
    let frame = Item::first(&file[start..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let mut payload = frame.field(FrameField::Payload);
    (
        frame.field(FrameField::Content).to_vec(),
        head::read_bytes(&mut payload).unwrap().to_vec(),
    )
}

#[cfg(test)]
mod frozen;

#[cfg(test)]
mod nesting;

#[cfg(test)]
mod partial_runs;

#[cfg(test)]
mod tests {
    use super::*;

    /// Opening private RDF leaves public metadata claims scoped to clear sources.
    #[test]
    fn authorized_sealing_keys_preserve_public_query_eligibility() {
        use crate::v2::forward::{Event, Stream};
        use crate::v2::sealing::{SealingInputs, SegmentInput};
        use crate::v2::{
            BindingSourceProbe, BindingSourceRead, CompositeSigning, Line, Membership,
            MembershipFilter, PostingGroup, ReadCapacity, ReadGraph, ReadLimits, SegmentSummary,
            SignatureInputs, SourceDecision, SourceIndex, SourceIndexFamily, StringIndex,
            SummaryClaim, SummaryLaw, Term, TermKey, UnitFilter, blob_declaration_key,
            read_with_inputs,
        };

        let public_iri = "urn:example:public";
        let private_iri = "urn:example:private";
        let mut public = RdfFold::default();
        let term = public.intern_term(Term::Iri(public_iri.into())).unwrap();
        public.add_line(Line::Quad([term; 3], None)).unwrap();
        let mut private = RdfFold::default();
        let graph = private.intern_term(Term::Iri(private_iri.into())).unwrap();
        private.add_line(Line::EmptyGraph(graph)).unwrap();

        let id = [0x31; 32];
        let key_bytes = [0x5a; 32];
        let key = SegmentKey::from_bytes(key_bytes);
        let mut writer = RecipientWriter::new(Vec::new()).unwrap();
        writer.add_public_rdf(&public).unwrap();
        let clear = b"clear unit for the public query";
        let blob = writer.writer.add_blob(clear, None).unwrap();
        writer
            .add_audience(Audience {
                id,
                key: &key,
                recipients: &[],
                context: b"public-query-evidence",
            })
            .unwrap();
        let mut reserve = 0..;
        writer
            .add_private_rdf(&id, &private, || Ok(reserve.next().unwrap()))
            .unwrap();

        let mut filter = MembershipFilter::new(64, 1, [0; 8]).unwrap();
        filter.insert(&TermKey::Iri(public_iri).digest());
        let summary_id = writer
            .writer
            .add_summary(&SegmentSummary {
                first_frame: 1,
                frame_count: 1,
                value_range: None,
                membership: Some(Membership {
                    law: SummaryLaw::Candidate,
                    filter,
                }),
            })
            .unwrap();
        writer
            .writer
            .add_source_index(&SourceIndex {
                family: SourceIndexFamily::Binding,
                law: SummaryLaw::Candidate,
                first_frame: 2,
                frame_count: 1,
                groups: vec![PostingGroup {
                    key: blob_declaration_key(&blob).to_vec(),
                    position: 2,
                    ordinals: vec![0],
                }],
            })
            .unwrap();
        writer
            .writer
            .add_string_index(&StringIndex {
                target_position: 2,
                member: None,
                target_name: blob,
                target_length: clear.len() as u64,
                law: SummaryLaw::Candidate,
                filter: UnitFilter::for_unit(clear, 0).unwrap(),
            })
            .unwrap();
        writer
            .add_signed_commit_with_mode(&[], CompositeSigning::Deterministic)
            .unwrap();
        let bytes = writer.into_inner();
        let held = SealingInputs::new(
            &[SegmentInput {
                id,
                key: &key_bytes,
            }],
            &[],
        )
        .unwrap();
        let signatures = SignatureInputs::default();
        let limits = ReadLimits::default();
        let audience = b"public";
        for (sealing, private_visible) in [(None, false), (Some(&held), true)] {
            let ReadGraph::Second(graph) =
                read_with_inputs(&bytes, limits, &signatures, sealing).unwrap()
            else {
                panic!("a generation two file");
            };
            assert_eq!(
                graph.rdf.lines().any(|line| {
                    matches!(line, Line::EmptyGraph(term)
                        if matches!(graph.rdf.term(term), Some(Term::Iri(iri)) if iri == private_iri))
                }),
                private_visible
            );
            let [summary] = graph.summaries() else {
                panic!("one clear summary");
            };
            assert_eq!(summary.identifier(), Some(summary_id));
            assert_eq!(summary.membership_claim(), Some(SummaryClaim::Unverified));

            let sources =
                BindingSourceRead::read(&bytes, limits, &signatures, sealing, audience).unwrap();
            let index = sources.indexes(audience).next().unwrap();
            let plan = sources
                .select(
                    index,
                    audience,
                    BindingSourceProbe::Declaration(&blob),
                    u64::MAX,
                    1,
                )
                .unwrap();
            assert_eq!(plan.decision, SourceDecision::Scan);

            let mut stream =
                Stream::with_inputs(ReadCapacity::default(), SignatureInputs::default(), sealing);
            let mut claims = Vec::new();
            stream
                .feed(&bytes, |event| {
                    if let Event::Fold(frame) = event
                        && let Some(claim) =
                            frame.findings.summary_claims[1].or(frame.findings.index_claim)
                    {
                        claims.push((frame.frame_type, claim));
                    }
                })
                .unwrap();
            assert_eq!(
                claims,
                [
                    (Some(FrameType::Summary as u64), SummaryClaim::Unverified),
                    (
                        Some(FrameType::SourceIndex as u64),
                        SummaryClaim::Unverified
                    ),
                    (Some(FrameType::StringIndex as u64), SummaryClaim::Verified),
                ]
            );
        }
    }

    /// Opening valid sealed records grants no authority to a clear closing index.
    #[test]
    fn opening_keys_do_not_authorize_clear_closing_indexes() {
        use crate::v2::forward::{
            ArrivalStatus, Event, FrameFold, FrameFoldChange, OpaqueReason, PointChange,
            ResultCursor, SealNotice, Stream,
        };
        use crate::v2::sealing::{SealingInputs, SegmentInput};
        use crate::v2::{
            Line, MalformedReason, ReadCapacity, ReadFailure, ReadGraph, ReadLimits,
            SignatureInputs, Term, Visibility, read_with_inputs,
        };
        use purrdf_lex::cbor::{Limits, decode};

        let key_id = [0x36; 32];
        let key_bytes = [0x4b; 32];
        let key = SegmentKey::from_bytes(key_bytes);
        let inputs = |key| SealingInputs::new(&[SegmentInput { id: key_id, key }], &[]).unwrap();
        let held = inputs(&key_bytes);
        let denied = inputs(&[0x4c; 32]);
        let private_iri = "https://example.org/private";
        let mut private = RdfFold::default();
        let graph = private.intern_term(Term::Iri(private_iri.into())).unwrap();
        private.add_line(Line::EmptyGraph(graph)).unwrap();
        let malformed = FrameFold::Opaque(OpaqueReason::Malformed);
        let reason = MalformedReason::ForbiddenCombination;
        let mut next_use = 0;
        for structural in [false, true] {
            for index_first in [false, true] {
                let mut writer = RecipientWriter {
                    writer: SegmentWriter::open(Vec::new(), None, Some(Box::default()), None, None)
                        .unwrap(),
                    keys: FastMap::default(),
                    next: 0,
                };
                writer.writer.index.as_mut().unwrap().structural = structural;
                let context = [u8::from(structural), u8::from(index_first)];
                writer
                    .add_audience(Audience {
                        id: key_id,
                        key: &key,
                        recipients: &[],
                        context: &context,
                    })
                    .unwrap();
                if index_first {
                    writer.writer.append_index([0; 3], None).unwrap();
                }
                writer
                    .add_private_rdf(&key_id, &private, || {
                        let current = next_use;
                        next_use += 1;
                        Ok(current)
                    })
                    .unwrap();
                if !index_first {
                    writer.writer.append_index([0; 3], None).unwrap();
                }
                let bytes = writer.into_inner();
                for (sealing, opens) in [(Some(&denied), false), (Some(&held), true)] {
                    let signatures = SignatureInputs::default();
                    let ReadGraph::Second(graph) =
                        read_with_inputs(&bytes, ReadLimits::default(), &signatures, sealing)
                            .unwrap()
                    else {
                        panic!("generation two");
                    };
                    assert_eq!(
                        matches!(graph.visibility, Visibility::Complete { .. }),
                        opens
                    );
                    let mut lines = graph.rdf.lines();
                    if opens {
                        let Some(Line::EmptyGraph(name)) = lines.next() else {
                            panic!("the held key opens the private graph");
                        };
                        assert!(
                            matches!(graph.rdf.term(name), Some(Term::Iri(iri)) if iri == private_iri)
                        );
                    }
                    assert_eq!(lines.next(), None);
                    let mut indexes = graph.frame_wire.iter().filter(|frame| frame.closing_index);
                    let index = indexes.next().unwrap();
                    assert!(indexes.next().is_none());
                    let kind = if structural {
                        FrameType::StructuralIndex
                    } else {
                        FrameType::Index
                    };
                    assert_eq!(index.frame_type, Some(kind as u64));
                    let keys = graph
                        .frame_wire
                        .iter()
                        .find(|frame| frame.frame_type == Some(FrameType::Keys as u64))
                        .unwrap();
                    assert_eq!(index.position < keys.position, index_first);
                    assert_eq!(index.fold, malformed);
                    assert!(graph.index_checks.is_empty());
                    let forbidden: Vec<_> = graph
                        .frame_failures
                        .iter()
                        .filter(|finding| {
                            matches!(finding.failure, ReadFailure::Wire(error) if error.reason == reason)
                        })
                        .map(|finding| finding.offset)
                        .collect();
                    assert_eq!(forbidden, [index.offset]);

                    let mut stream =
                        Stream::with_inputs(ReadCapacity::default(), signatures, sealing);
                    let position = index.position as u64;
                    let mut arrivals = Vec::new();
                    let mut index_record = None;
                    let mut layout = Vec::new();
                    for chunk in bytes.chunks(1) {
                        stream
                            .feed(chunk, |event| match event {
                                Event::IndexClaim(arrival, claim, _) => {
                                    assert_eq!(arrival.position, position);
                                    assert_eq!(arrival.status, ArrivalStatus::Unverified);
                                    arrivals.push(claim as u8);
                                }
                                Event::Fold(frame) | Event::FoldReplaced(frame)
                                    if frame.position == position =>
                                {
                                    index_record = Some(frame);
                                }
                                Event::Sealing(notice @ SealNotice::ClearIndexLayout { .. }) => {
                                    layout.push(notice);
                                }
                                _ => {}
                            })
                            .unwrap();
                    }
                    let claims: &[u8] = match (index_first, structural) {
                        (false, _) => &[],
                        (true, false) => &[2, 3, 4, 6, 7],
                        (true, true) => &[2, 3, 7],
                    };
                    assert_eq!(arrivals, claims);
                    let settled = stream
                        .result_delta(true, &mut ResultCursor::default(), |change| {
                            if let FrameFoldChange::Set(frame) = change
                                && frame.position == position
                            {
                                index_record = Some(frame.try_clone().unwrap());
                            }
                        })
                        .unwrap();
                    for change in settled.iter() {
                        if let PointChange::Sealing {
                            notice: notice @ SealNotice::ClearIndexLayout { .. },
                            present: true,
                        } = change
                        {
                            layout.push(notice);
                        }
                    }
                    assert!(
                        settled
                            .iter()
                            .any(|point| point == PointChange::Visibility(graph.visibility))
                    );
                    if index_first {
                        assert_eq!(
                            layout,
                            [SealNotice::ClearIndexLayout {
                                segment: 0,
                                canonical_header: None,
                                earlier_indexes: true,
                            }]
                        );
                    } else {
                        assert_eq!(layout, []);
                    }

                    let mut encoded = Vec::new();
                    index_record
                        .unwrap()
                        .write_read_result_with_sealing(None, &[], &layout, &mut encoded)
                        .unwrap();
                    let record = decode(&encoded, Limits::default()).unwrap();
                    let fields = record.as_array().unwrap();
                    assert_eq!(fields[8], decode(&[0x82, 3, 2], Limits::default()).unwrap());
                    let [layout_finding] = fields[10].as_array().unwrap().as_slice() else {
                        panic!("one prohibited-index finding");
                    };
                    let finding = layout_finding.as_array().unwrap();
                    assert_eq!(finding[0], decode(&[7], Limits::default()).unwrap());
                    assert_eq!(
                        finding[1],
                        decode(&[0x82, 2, 10], Limits::default()).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn mandatory_member_index_size_is_refused_without_materializing_its_table() {
        let count = 3_700_000;
        let payload =
            member_index_payload_length(count, std::iter::repeat_n((0, 0), count)).unwrap();
        assert!(matches!(
            InnerFrame::check_size(3, payload),
            Err(SealError::Length)
        ));
    }

    /// How the frame that follows a held, stopping frame heals it.
    #[derive(Clone, Copy)]
    enum Healer {
        Sealed,
        Commit,
    }

    /// Read a registry 4 file that holds a frame whose fold stops content,
    /// healed by the next frame, with every credit: the forward read stops at
    /// the stage the whole read stops at, spends as the whole read does, and
    /// delivers no event of the held frame when it stops. The held frame's
    /// own fold is `stopper`'s. Returns the verdict the forward read gave the
    /// healing frame.
    fn credit_sweep(
        stopper: Option<fn(&mut SegmentWriter<Vec<u8>>)>,
        healer: Healer,
    ) -> Option<crate::v2::forward::FrameFold> {
        use crate::cose::SigningKeyRef;
        use crate::v2::forward::{Event, FrameFold, OpaqueReason, Stream};
        use crate::v2::sealing::{RecipientInput, RecipientSecretKey, SealingInputs, SegmentKey};
        use crate::v2::{
            Audience, CompositeSigning, HeldKey, ReadCapacity, ReadFailure, ReadLimits, ReadWork,
            SignatureInputs, WrapRecipient, read_second_only_with_file_outcome,
        };

        let graph = |iri: &str| {
            use crate::v2::{Line, RdfFold, Term};
            let mut fold = RdfFold::default();
            let id = fold.intern_term(Term::Iri(iri.into())).unwrap();
            fold.add_line(Line::EmptyGraph(id)).unwrap();
            fold
        };
        let seed = [0x53; 32];
        let secret = RecipientSecretKey::from_seed(&seed);
        let randomness = [0x23; 64];
        let recipients = [WrapRecipient {
            public: secret.public_key(),
            randomness: &randomness,
        }];
        let key = SegmentKey::from_bytes([0x5a; 32]);
        let audience = [0x33; 32];
        let signing = crate::cose::composite::SigningKey::from_bytes(&[42; 64]).unwrap();
        let public = signing.verifying_key().to_bytes();
        let key_id = crate::v2::signature::key_identifier(2, &public);
        let sealing = SealingInputs::new(
            &[],
            &[RecipientInput {
                suite: 1,
                id: secret.public_key().identifier(),
                seed: &seed,
            }],
        )
        .unwrap();
        let signatures = || {
            SignatureInputs::new(
                vec![key_id],
                vec![HeldKey {
                    key_id,
                    algorithm: 2,
                    public_key: &public,
                }],
            )
        };
        // Simulate a future opener for the unknown-type reader cases.
        // Bind the deliberately altered input to its own chain.
        let mut writer = RecipientWriter::new(Vec::new()).unwrap();
        let stream = &mut writer.writer;
        stream.sink[3] = 4;
        let header = crate::v2::Item::first(&stream.sink).unwrap().unwrap();
        let opener = crate::v2::Header::decode(header)
            .unwrap()
            .identifier()
            .unwrap();
        stream.head = Some(opener);
        stream.opener = opener;
        stream.range = crate::v2::Range::new(&opener);
        writer
            .add_audience(Audience {
                id: audience,
                context: b"release/1",
                key: &key,
                recipients: &recipients,
            })
            .unwrap();
        let mut uses = 0u64;
        let mut reserve = || {
            uses += 1;
            Ok(uses - 1)
        };
        writer
            .add_private_rdf(&audience, &graph("https://example.org/one"), &mut reserve)
            .unwrap();
        if let Some(stopper) = stopper {
            stopper(&mut writer.writer);
        }
        match healer {
            Healer::Sealed => writer
                .add_private_rdf(&audience, &graph("https://example.org/two"), &mut reserve)
                .unwrap(),
            Healer::Commit => {
                writer
                    .add_signed_commit_with_mode(
                        &[SigningKeyRef::Composite(&signing)],
                        CompositeSigning::Deterministic,
                    )
                    .unwrap();
            }
        }
        let wire = writer.writer.into_inner();

        let forward = |wire: &[u8], credit: u64| {
            let mut stream = Stream::with_work(
                ReadCapacity::default(),
                ReadWork {
                    cryptographic_units: credit,
                    ..ReadWork::default()
                },
                signatures(),
                Some(&sealing),
            );
            let mut positions = Vec::new();
            let mut identifiers = Vec::new();
            let mut folds = Vec::new();
            let fed = stream.feed(wire, |event| match event {
                // Every settled output that names a frame position counts as
                // delivery of that frame, diagnostics included. A provisional
                // frame is not settled output and is not counted.
                Event::Frame { position, .. }
                | Event::Content { position, .. }
                | Event::MalformedContent { position, .. }
                | Event::UnknownContent { position, .. }
                | Event::FormedCapacity { position, .. }
                | Event::Signatures { position, .. }
                | Event::Parity { position, .. } => positions.push(position),
                Event::Identifier(arrival, id) => identifiers.push((arrival.position, id)),
                Event::Fold(fold) => folds.push((fold.position, fold.state)),
                _ => {}
            });
            let stop = fed.err().map(|failure| match failure {
                ReadFailure::Stopped(stop) => stop.stage,
                other => panic!("unexpected failure {other:?}"),
            });
            (stop, positions, identifiers, folds)
        };
        let whole = |wire: &[u8], credit: u64| {
            let mut limits = ReadLimits::default();
            limits.work.cryptographic_units = credit;
            match read_second_only_with_file_outcome(wire, limits, &signatures(), Some(&sealing)) {
                Ok(_) => None,
                Err(error) => match error.failure {
                    ReadFailure::Stopped(stop) => Some(stop.stage),
                    other => panic!("unexpected failure {other:?}"),
                },
            }
        };
        let (_, _, identifiers, folds) = forward(&wire, u64::MAX / 2);
        let stopping = FrameFold::Opaque(OpaqueReason::UnsupportedCritical);
        let (held, id) = if stopper.is_some() {
            identifiers
                .iter()
                .copied()
                .find(|(position, _)| {
                    folds
                        .iter()
                        .any(|(at, state)| at == position && *state == stopping)
                })
                .expect("the frame is opaque for its unsupported enumeration")
        } else {
            // The frame before the healing frame, which is the last.
            identifiers[identifiers.len() - 2]
        };
        let at = wire
            .windows(id.len())
            .position(|window| window == id)
            .expect("the frame stores its identifier");
        let mut healed = wire;
        healed[at] ^= 1;

        let mut stops = 0;
        let mut completes = false;
        for credit in 0..4096u64 {
            let (stop, positions, identifiers, folds) = forward(&healed, credit);
            assert_eq!(stop, whole(&healed, credit), "credit {credit}");
            if stop.is_some() {
                stops += 1;
                assert!(
                    !positions.contains(&held),
                    "credit {credit} delivered the held frame before the stop"
                );
                assert!(
                    !positions.contains(&(held + 1)),
                    "credit {credit} delivered a frame event at the healing position"
                );
                for position in [held, held + 1] {
                    assert!(
                        identifiers.iter().all(|(at, _)| *at != position),
                        "credit {credit} delivered an identifier at {position} before the stop"
                    );
                    assert!(
                        folds.iter().all(|(at, _)| *at != position),
                        "credit {credit} delivered a fold at {position} before the stop"
                    );
                }
            } else {
                completes = true;
            }
        }
        assert!(completes, "a credit below 4096 completes the read");
        assert!(stops > 0, "a short credit stops the read");
        let (_, _, _, folds) = forward(&healed, u64::MAX / 2);
        folds
            .iter()
            .find(|(position, _)| *position == held + 1)
            .map(|(_, state)| *state)
    }

    /// The content of a terms frame whose run names a term kind that only a
    /// newer registry defines.
    fn unknown_term_kind(writer: &mut SegmentWriter<Vec<u8>>) {
        writer
            .append(FrameType::Terms, &[0], |output| {
                head::write_head(output, head::ARRAY, 4)?;
                head::write_head(output, head::UNSIGNED, 1)?;
                head::write_head(output, head::ARRAY, 1)?;
                head::write_head(output, head::ARRAY, 2)?;
                head::write_head(output, head::UNSIGNED, 99)?;
                head::write_head(output, head::UNSIGNED, 1)?;
                head::write_head(output, head::UNSIGNED, 1)?;
                head::write_head(output, head::UNSIGNED, 1)
            })
            .unwrap();
    }

    /// A bindings frame whose one binding names a leaf node kind that only a
    /// newer registry defines, in its payload.
    fn unknown_leaf_kind(writer: &mut SegmentWriter<Vec<u8>>) {
        writer
            .append(
                FrameType::Bindings,
                &[0x81, 0x82, 0x82, 0x18, 0x63],
                |output| {
                    head::write_head(output, head::ARRAY, 1)?;
                    head::write_head(output, head::UNSIGNED, 1)
                },
            )
            .unwrap();
    }

    /// A held terms frame with an unknown enumeration in its content field,
    /// healed by a sealed frame.
    #[test]
    fn a_held_frame_that_stops_content_is_debited_as_the_whole_read_debits_it() {
        credit_sweep(Some(unknown_term_kind), Healer::Sealed);
    }

    /// A held bindings frame with an unknown enumeration in its payload,
    /// healed by a sealed frame: the sealed frame is not opened.
    #[test]
    fn a_held_frame_that_stops_content_in_its_payload_is_debited_as_the_whole_read_debits_it() {
        credit_sweep(Some(unknown_leaf_kind), Healer::Sealed);
    }

    /// A held bindings frame that stops content, healed by a signed commit
    /// that was decided before the stop: the commit takes the stopped verdict.
    #[test]
    fn a_commit_decided_before_the_stop_of_its_held_frame_takes_the_stopped_verdict() {
        use crate::v2::forward::{FrameFold, OpaqueReason};

        assert_eq!(
            credit_sweep(Some(unknown_leaf_kind), Healer::Commit),
            Some(FrameFold::Opaque(OpaqueReason::Stopped))
        );
    }

    /// A held sealed frame that does not stop content, healed by a sealed
    /// frame in a registry whose folds can stop content: no event of the held
    /// frame precedes the debits of the healing frame.
    #[test]
    fn a_held_frame_that_leaves_content_running_is_debited_before_its_healer_in_a_newer_registry() {
        credit_sweep(None, Healer::Sealed);
    }
}
