// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::transport::SnapshotRangeInput;
use super::transport::{HEADER, REGISTRY, checked_native, exact_frame};
use super::{
    ProjectionVariant, SnapshotBlock, SnapshotError, SnapshotLocation, SnapshotReader, SnapshotRole,
};
use crate::v2::fields::{Fields, OptionShape};
use crate::v2::{FrameField, Item, LinkState, PayloadBudget, PayloadCapacity, PayloadState, Range};

pub(super) const PAGE: u64 = 4096;
pub(super) const CLOSE: u64 = 418;
pub(super) const LOCATOR: [u8; 3] = [0x82, 6, 0x1b];
pub(super) const MARK: u64 = 11;
pub(in crate::v2) const LOCATOR_POSITION: usize = 3;
pub(super) const FANOUT: usize = 16;
pub(super) const MAX_LEVEL: u64 = 64;

pub(in crate::v2) fn opener() -> [u8; 32] {
    purrdf_hash::blake3::derive_key(crate::v2::header::HEADER_CONTEXT, &HEADER)
}

/// Choice of physical reads for the bounded publication suffix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootstrapRead {
    /// Read the locator and then exactly the announced segment.
    Exact,
    /// Prefer one bounded suffix request when the byte limits admit it.
    Prefetch,
}

/// A scoped candidate located by the publisher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotBinding {
    /// Earlier P3 state name.
    pub state: [u8; 32],
    /// Selected projection variant.
    pub variant: ProjectionVariant,
    /// Authenticated layout manifest.
    pub manifest: SnapshotLocation,
    /// Optional authority record independently verified by its consumer.
    pub authority: Option<SnapshotLocation>,
}

fn option<T>(
    f: &mut Fields<'_>,
    parse: impl FnOnce(&mut Fields<'_>) -> Result<T, SnapshotError>,
) -> Result<Option<T>, SnapshotError> {
    match f.option_shape()? {
        OptionShape::Absent => Ok(None),
        OptionShape::Present => parse(f).map(Some),
        OptionShape::Unknown { .. } => Err(SnapshotError::Structure),
    }
}

impl SnapshotBinding {
    fn parse(f: &mut Fields<'_>, parent: u64) -> Result<Self, SnapshotError> {
        f.record(4)?;
        let state = *f.fixed_bytes()?;
        let variant = ProjectionVariant::from_code(f.uint()?).ok_or(SnapshotError::Structure)?;
        let manifest = SnapshotLocation::parse(f, parent)?;
        if manifest.decoded > PAGE {
            return Err(SnapshotError::Structure);
        }
        let authority = option(f, |f| SnapshotLocation::parse(f, parent))?;
        Ok(Self {
            state,
            variant,
            manifest,
            authority,
        })
    }
}

/// Select a state occurrence, projected dataset or physical layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotSelector {
    /// Select an exact P3 state name.
    State(ProjectionVariant, [u8; 32]),
    /// Select a projected dataset digest.
    Dataset(ProjectionVariant, [u8; 32]),
    /// Select a native layout manifest digest.
    Manifest(ProjectionVariant, [u8; 32]),
}
impl SnapshotSelector {
    pub(super) fn key(self) -> [u8; 34] {
        let (kind, variant, name) = match self {
            Self::State(v, n) => (1, v, n),
            Self::Dataset(v, n) => (2, v, n),
            Self::Manifest(v, n) => (3, v, n),
        };
        let mut key = [0; 34];
        key[0] = kind;
        key[1] = variant.code();
        key[2..].copy_from_slice(&name);
        key
    }
}

/// The checked publication inventory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotCatalog {
    publication: [u8; 32],
    default: Option<SnapshotBinding>,
    directory: SnapshotLocation,
}

impl SnapshotCatalog {
    /// P5 commit of the publication segment.
    #[must_use]
    pub const fn publication(&self) -> [u8; 32] {
        self.publication
    }

    /// Direct default binding when the inventory is nonempty.
    #[must_use]
    pub const fn default_binding(&self) -> Option<SnapshotBinding> {
        self.default
    }

    /// Root of the immutable selector directory.
    #[must_use]
    pub const fn directory(&self) -> SnapshotLocation {
        self.directory
    }
}

/// Selected candidate and verified layout manifest.
#[derive(Debug)]
pub struct SnapshotSelection {
    extent: u64,
    publication: [u8; 32],
    revision: u64,
    binding: SnapshotBinding,
    dataset: [u8; 32],
    counts: [u64; 3],
    manifest: SnapshotBlock,
    roots: core::ops::Range<usize>,
    descriptor_catalog: Option<(u64, SnapshotLocation)>,
}

impl SnapshotSelection {
    /// Verified representation extent supplied when its range reader opened.
    #[must_use]
    pub const fn extent(&self) -> u64 {
        self.extent
    }

    /// The publication commit verified before selecting this candidate.
    #[must_use]
    pub const fn publication(&self) -> [u8; 32] {
        self.publication
    }

    /// Native manifest revision recorded in the authenticated block.
    #[must_use]
    pub const fn layout_revision(&self) -> u64 {
        self.revision
    }

    /// Public binding obtained from the checked catalog.
    #[must_use]
    pub const fn binding(&self) -> SnapshotBinding {
        self.binding
    }

    /// P3 digest from the verified native manifest.
    #[must_use]
    pub const fn dataset(&self) -> [u8; 32] {
        self.dataset
    }

    /// Term, quad and named-graph counts, in order.
    #[must_use]
    pub const fn counts(&self) -> [u64; 3] {
        self.counts
    }

    /// Required-class mask claimed by the manifest and the location of its descriptor catalog.
    /// Certifying the mask or using descriptor services requires separate evidence.
    #[must_use]
    pub const fn descriptor_catalog(&self) -> Option<(u64, SnapshotLocation)> {
        self.descriptor_catalog
    }

    pub(super) fn root_fields(&self) -> Fields<'_> {
        Fields::at(&self.manifest.body()[self.roots.clone()], self.roots.start)
    }

    /// Manifest verified under the selected binding's digest.
    #[must_use]
    pub const fn manifest(&self) -> &SnapshotBlock {
        &self.manifest
    }
}

fn check_family_roots(f: &mut Fields<'_>, parent: u64, private: bool) -> Result<(), SnapshotError> {
    let mut prev = None;
    for _ in 0..f.array()? {
        f.record(2)?;
        let family = f.uint()?;
        if prev.is_some_and(|v| v >= family) {
            return Err(SnapshotError::Structure);
        }
        prev = Some(family);
        if f.remaining().first() == Some(&0x82) {
            f.record(2)?;
            if f.uint()? != 3 {
                return Err(SnapshotError::Structure);
            }
            for _ in 0..f.array()? {
                f.closed_value()?;
            }
        } else if private && f.remaining().first() == Some(&0x86) {
            return Err(SnapshotError::UnsupportedPrivateLayout);
        } else {
            SnapshotLocation::parse(f, parent)?;
        }
    }
    Ok(())
}

fn parse_root(
    origin: u64,
    body: &[u8],
) -> Result<(Option<SnapshotBinding>, SnapshotLocation), SnapshotError> {
    let mut f = Fields::new(body);
    f.record(3)?;
    if f.uint()? != 1 {
        return Err(SnapshotError::Structure);
    }
    let default = option(&mut f, |f| SnapshotBinding::parse(f, origin))?;
    let directory = parse_page_location(&mut f, origin)?;
    f.finish()?;
    Ok((default, directory))
}

pub(super) fn parse_page_location(
    f: &mut Fields<'_>,
    parent: u64,
) -> Result<SnapshotLocation, SnapshotError> {
    let page = SnapshotLocation::parse(f, parent)?;
    check_page_size(page.encoded, page.decoded)?;
    Ok(page)
}

pub(super) fn check_page_size(encoded: u64, decoded: u64) -> Result<(), SnapshotError> {
    if encoded > PAGE || decoded > PAGE {
        return Err(SnapshotError::Structure);
    }
    Ok(())
}

pub(super) fn manifest_form(revision: u64, width: u64) -> Result<bool, SnapshotError> {
    let sharded = match revision {
        1 => false,
        2 => true,
        _ => return Err(SnapshotError::UnsupportedLayout(revision)),
    };
    match width {
        7 | 8 => Ok(sharded),
        _ => Err(SnapshotError::Structure),
    }
}

/// Publication evidence acquired from successive top-level items. A later item in
/// the same segment invalidates the claim that the locator closed that segment.
#[derive(Debug, Clone, Copy, Default)]
pub(in crate::v2) enum ObservedClose {
    #[default]
    Other,
    Root {
        start: u64,
        contents: Option<(Option<SnapshotBinding>, SnapshotLocation)>,
    },
    Committed {
        start: u64,
        catalog: Option<SnapshotCatalog>,
    },
    Published {
        end: u64,
        catalog: SnapshotCatalog,
    },
}

pub(in crate::v2) enum PublicationPayload<'a> {
    Verified(&'a [u8], [u8; 32]),
    Unchecked,
    Invalid,
}

/// Distinguish a capacity refusal from observed damage before checking the locator.
pub(in crate::v2) fn linked_payload(
    link: crate::v2::LinkCheck,
    decoded: Option<&[u8]>,
    unchecked: bool,
    stored: Option<crate::v2::StoredState>,
    malformed: Option<crate::v2::WireError>,
) -> PublicationPayload<'_> {
    if malformed.is_some()
        || link.state != LinkState::Linked
        || stored == Some(crate::v2::StoredState::Mismatch)
    {
        return PublicationPayload::Invalid;
    }
    match (decoded, link.effective_identifier) {
        (Some(bytes), Some(id)) => PublicationPayload::Verified(bytes, id),
        (None, Some(_)) if unchecked => PublicationPayload::Unchecked,
        _ => PublicationPayload::Invalid,
    }
}

impl ObservedClose {
    pub(in crate::v2) fn frame(
        &mut self,
        offset: u64,
        position: u64,
        opener_id: &[u8; 32],
        frame: &crate::v2::FrameEnvelope<'_>,
        payload: PublicationPayload<'_>,
        commit: Option<bool>,
    ) {
        if position > 2 && matches!(self, Self::Other) {
            return;
        }
        let old = core::mem::take(self);
        if matches!(payload, PublicationPayload::Invalid)
            || frame.field(FrameField::Storage) != [0x81, 1]
            // P6 has already checked the original signature list. Only [] is one byte.
            || frame.field_length(FrameField::Signatures) != 1
        {
            return;
        }
        if position == 1
            && frame.field(FrameField::FrameType) == [super::transport::TYPE]
            && opener_id == &opener()
            && let Some(start) = offset.checked_sub(HEADER.len() as u64)
        {
            let contents = if let PublicationPayload::Verified(bytes, _) = payload {
                let Some(parsed) = bytes
                    .strip_prefix(&[0x82, 1])
                    .and_then(|body| parse_root(offset, body).ok())
                else {
                    return;
                };
                Some(parsed)
            } else {
                None
            };
            *self = Self::Root { start, contents };
        } else if position == 2
            && frame.field(FrameField::FrameType) == [crate::v2::FrameType::Commit as u8]
            && let Self::Root { start, contents } = old
        {
            let catalog = match (payload, commit) {
                (PublicationPayload::Verified(_, publication), Some(true)) => {
                    contents.map(|(default, directory)| SnapshotCatalog {
                        publication,
                        default,
                        directory,
                    })
                }
                (PublicationPayload::Unchecked, None | Some(true)) => None,
                _ => return,
            };
            *self = Self::Committed { start, catalog };
        }
    }

    pub(in crate::v2) fn locate(
        &mut self,
        marker: u64,
        position: u64,
        back: u64,
    ) -> Result<Option<SnapshotCatalog>, crate::v2::IndexStorageProblem> {
        let mismatch = crate::v2::IndexStorageProblem::ClaimMismatch;
        let Self::Committed { start, catalog } = core::mem::take(self) else {
            return Err(mismatch);
        };
        if position != LOCATOR_POSITION as u64
            || back == 0
            || back > CLOSE
            || marker.checked_sub(back) != Some(start)
        {
            return Err(mismatch);
        }
        if let Some(catalog) = catalog {
            *self = Self::Published {
                end: marker.checked_add(MARK).ok_or(mismatch)?,
                catalog,
            };
        }
        Ok(catalog)
    }

    pub(in crate::v2) const fn publication(self) -> Option<(u64, SnapshotCatalog)> {
        match self {
            Self::Published { end, catalog } => Some((end, catalog)),
            _ => None,
        }
    }
}

fn distance(bytes: &[u8], marker: u64) -> Result<u64, SnapshotError> {
    let tail = bytes
        .strip_prefix(&LOCATOR)
        .ok_or(SnapshotError::NotPublished)?;
    let length = u64::from_be_bytes(tail.try_into().map_err(|_| SnapshotError::Extent)?);
    (length > 0 && length <= CLOSE && length <= marker)
        .then_some(length)
        .ok_or(SnapshotError::Extent)
}

impl<R: SnapshotRangeInput> SnapshotReader<R> {
    /// Open the current publication and optionally require the caller's commit.
    ///
    /// # Errors
    /// Returns the first failed admission, transport, shape or identity check.
    pub fn open(
        &mut self,
        method: BootstrapRead,
        pin: Option<[u8; 32]>,
    ) -> Result<SnapshotCatalog, SnapshotError> {
        let marker = self
            .size
            .checked_sub(MARK)
            .ok_or(SnapshotError::NotPublished)?;
        let window = self.size.min(CLOSE + MARK);
        let suffix = if method == BootstrapRead::Prefetch
            && window > MARK
            && window <= self.limits.range_output
        {
            // The logical suffix can intersect several smaller P4 units. The
            // backing input admits each physical read and keeps attempted work charged.
            match self.fetch(self.size - window, window) {
                Err(SnapshotError::Capacity) => self.fetch(marker, MARK),
                result => result,
            }
        } else {
            self.fetch(marker, MARK)
        }?;
        let split = suffix.len() - MARK as usize;
        let (data, locator) = suffix.split_at(split);
        let back = distance(locator, marker)?;
        let start = marker - back;
        if data.is_empty() {
            let close = self.fetch(start, back)?;
            self.check_segment(start, &close, locator, pin)
        } else {
            self.check_segment(start, &data[split - back as usize..], locator, pin)
        }
    }

    /// Verify a close observed by a forward reader at known item boundaries.
    ///
    /// # Errors
    /// Rejects malformed or misplaced closes, capacity refusals and a mismatched pin.
    pub fn check_segment(
        &mut self,
        start: u64,
        bytes: &[u8],
        locator: &[u8],
        pin: Option<[u8; 32]>,
    ) -> Result<SnapshotCatalog, SnapshotError> {
        let marker = start
            .checked_add(bytes.len() as u64)
            .ok_or(SnapshotError::Extent)?;
        if marker.checked_add(MARK).is_none_or(|end| end > self.size)
            || distance(locator, marker)? != bytes.len() as u64
        {
            return Err(SnapshotError::Extent);
        }
        let frames = bytes
            .strip_prefix(&HEADER)
            .ok_or(SnapshotError::Structure)?;
        let item = Item::first(frames)?.ok_or(SnapshotError::Structure)?;
        let (root_bytes, commit_bytes) = frames.split_at(item.bytes().len());
        if root_bytes.len().max(commit_bytes.len()) as u64 > self.limits.per_encoded_frame {
            return Err(SnapshotError::Capacity);
        }
        let root = item.frame()?.ok_or(SnapshotError::Structure)?;
        if root.field(FrameField::Storage) != [0x81, 1]
            || root.field(FrameField::Signatures) != [0x80]
        {
            return Err(SnapshotError::Structure);
        }
        let link = root.check_link(&opener(), None, REGISTRY);
        if link.state != LinkState::Linked {
            return Err(SnapshotError::Identity);
        }
        let root_id = link.computed_identifier.ok_or(SnapshotError::Identity)?;
        let decoded = root.read_field(FrameField::DecodedLength).uint()?;
        if decoded > CLOSE {
            return Err(SnapshotError::Structure);
        }
        self.admit_decode(decoded)?;
        let payload = checked_native(
            &root,
            SnapshotRole::Root,
            item.bytes().len() as u64,
            decoded,
        )?;
        let (default, directory) = parse_root(start + HEADER.len() as u64, &payload[2..])?;
        let publication = check_commit(commit_bytes, &root_id)?;
        if pin.is_some_and(|p| p != publication) {
            return Err(SnapshotError::Identity);
        }
        self.usage.verified_frames += 1;
        Ok(SnapshotCatalog {
            publication,
            default,
            directory,
        })
    }

    /// Validate a selected manifest or establish its absence in this inventory.
    ///
    /// # Errors
    /// Returns the first failed admission, physical, directory or manifest check.
    pub fn select(
        &mut self,
        catalog: &SnapshotCatalog,
        selector: Option<SnapshotSelector>,
    ) -> Result<Option<SnapshotSelection>, SnapshotError> {
        let binding = if let Some(selector) = selector {
            self.lookup(catalog.directory, &selector.key())?
        } else {
            catalog.default
        };
        let Some(binding) = binding else {
            return Ok(None);
        };
        let manifest = self.read_block(binding.manifest, SnapshotRole::Block)?;
        let selected = self.parse_manifest(binding, catalog.publication(), manifest)?;
        if let Some(selector) = selector {
            let candidate = match selector {
                SnapshotSelector::State(..) => {
                    SnapshotSelector::State(binding.variant, binding.state)
                }
                SnapshotSelector::Dataset(..) => {
                    SnapshotSelector::Dataset(binding.variant, selected.dataset)
                }
                SnapshotSelector::Manifest(..) => {
                    SnapshotSelector::Manifest(binding.variant, binding.manifest.digest)
                }
            };
            if candidate != selector {
                return Err(SnapshotError::Selector);
            }
        }
        Ok(Some(selected))
    }

    pub(super) fn parse_manifest(
        &self,
        binding: SnapshotBinding,
        publication: [u8; 32],
        manifest: SnapshotBlock,
    ) -> Result<SnapshotSelection, SnapshotError> {
        let mut f = Fields::new(manifest.body());
        let width = f.array()?;
        if width < 2 || f.uint()? != 0 {
            return Err(SnapshotError::Structure);
        }
        let revision = f.uint()?;
        let sharded = manifest_form(revision, width)?;
        if manifest.is_private() && (width == 8 || sharded) {
            return Err(SnapshotError::UnsupportedPrivateLayout);
        }
        let dataset = *f.fixed_bytes()?;
        let counts = [f.uint()?, f.uint()?, f.uint()?];
        let start = f.offset();
        if sharded {
            super::native::ShardRoots::read(&mut f, binding.manifest.start)?;
        } else {
            check_family_roots(&mut f, binding.manifest.start, manifest.is_private())?;
        }
        let roots = start..f.offset();
        let descriptor_catalog = if width == 8 {
            f.record(2)?;
            Some((
                f.uint()?,
                parse_page_location(&mut f, binding.manifest.start)?,
            ))
        } else {
            None
        };
        f.finish()?;
        Ok(SnapshotSelection {
            extent: self.size,
            publication,
            revision,
            binding,
            dataset,
            counts,
            manifest,
            roots,
            descriptor_catalog,
        })
    }

    fn lookup(
        &mut self,
        mut page: SnapshotLocation,
        key: &[u8; 34],
    ) -> Result<Option<SnapshotBinding>, SnapshotError> {
        let (mut low, mut high, mut expected) = (None, None, None);
        loop {
            let block = self.read_block(page, SnapshotRole::Block)?;
            let mut f = Fields::new(block.body());
            f.record(3)?;
            if f.text()? != "catalog" {
                return Err(SnapshotError::Structure);
            }
            let level = f.uint()?;
            let count = f.array()?;
            if level > MAX_LEVEL
                || count > FANOUT as u64
                || (count == 0 && (expected.is_some() || level != 0))
                || expected.is_some_and(|v| v != level)
            {
                return Err(SnapshotError::Structure);
            }
            let mut previous = None;
            let mut next = None;
            let mut found = None;
            let mut ceiling = high;
            for i in 0..count {
                f.record(2)?;
                let boundary = *f.fixed_bytes::<34>()?;
                if !(1..=3).contains(&boundary[0])
                    || !(1..=2).contains(&boundary[1])
                    || previous.is_some_and(|v| v >= boundary)
                    || high.is_some_and(|v| boundary >= v)
                    || (i == 0 && low.is_some_and(|v| v != boundary))
                {
                    return Err(SnapshotError::Structure);
                }
                previous = Some(boundary);
                if level == 0 {
                    let binding = SnapshotBinding::parse(&mut f, page.start)?;
                    if &boundary == key {
                        found = Some(binding);
                    }
                } else {
                    let child = parse_page_location(&mut f, page.start)?;
                    if &boundary <= key {
                        next = Some((boundary, child));
                    } else if ceiling.is_none_or(|v| boundary < v) {
                        ceiling = Some(boundary);
                    }
                }
            }
            f.finish()?;
            let Some((first, child)) = next else {
                return Ok(found);
            };
            low = Some(first);
            high = ceiling;
            expected = Some(level - 1);
            page = child;
        }
    }
}

pub(super) fn check_commit(bytes: &[u8], root: &[u8; 32]) -> Result<[u8; 32], SnapshotError> {
    let frame = exact_frame(bytes)?;
    if frame.field(FrameField::Storage) != [0x81, 1]
        || frame.field(FrameField::Signatures) != [0x80]
        || frame.field(FrameField::FrameType) != [14]
    {
        return Err(SnapshotError::Structure);
    }
    let mut budget = PayloadBudget::new(PayloadCapacity {
        stored_bytes_per_frame: CLOSE,
        decoded_bytes_per_frame: 0,
        decoded_bytes_per_read: 0,
    });
    let checked = frame.check(root, None, REGISTRY, &mut budget)?;
    if let Some(error) = checked.malformed {
        return Err(error.into());
    }
    let claim = checked.commit_claim.ok_or(SnapshotError::Structure)?;
    let mut range = Range::new(&opener());
    range.append(root).map_err(|_| SnapshotError::Extent)?;
    if checked.link.state != LinkState::Linked
        || !matches!(checked.payload.state, PayloadState::Verified(_))
        || !range.check_commit(claim, checked.link.state).valid
    {
        return Err(SnapshotError::Identity);
    }
    checked
        .link
        .computed_identifier
        .ok_or(SnapshotError::Identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::snapshot::{SnapshotBounds, SnapshotWriter};
    use purrdf_lex::cbor::head;

    #[test]
    fn selector_absence_requires_every_child_address_to_fit_a_page() {
        let bounds = SnapshotBounds {
            blocks: 1,
            requests: 1,
            physical: PAGE,
            per_request: PAGE,
            range_output: PAGE,
            decoded: PAGE,
            per_frame: PAGE,
            per_encoded_frame: PAGE,
        };
        for (encoded, decoded, valid) in [
            (PAGE, PAGE, true),
            (PAGE + 1, PAGE, false),
            (PAGE, PAGE + 1, false),
        ] {
            let mut page = vec![0x83, 0x67];
            page.extend_from_slice(b"catalog");
            page.extend_from_slice(&[1, 0x81, 0x82, 0x58, 34]);
            page.extend_from_slice(&[3, 1]);
            page.extend_from_slice(&[0; 32]);
            let base = 6000;
            let mut writer = SnapshotWriter::new(Vec::new(), base, PAGE).unwrap();
            page.extend_from_slice(&[0x84, 0x58, 32]);
            page.extend_from_slice(&[0; 32]);
            for n in [5000, encoded, decoded] {
                head::push_head(&mut page, head::UNSIGNED, n);
            }
            let root = writer.append_block(&page).unwrap();
            let bytes = writer.into_inner();
            let mut reader =
                SnapshotReader::new(base + bytes.len() as u64, bounds, |at, out: &mut [u8]| {
                    assert_eq!(at, root.start);
                    out.copy_from_slice(&bytes[(root.start - base) as usize..]);
                    Ok(Some(out.len()))
                });
            let result = reader.lookup(
                root,
                &SnapshotSelector::State(ProjectionVariant::Visible, [0; 32]).key(),
            );
            if valid {
                assert_eq!(result.unwrap(), None);
            } else {
                assert!(matches!(result, Err(SnapshotError::Structure)));
            }
            assert_eq!(reader.traffic().requests, 1);
        }
    }
}
