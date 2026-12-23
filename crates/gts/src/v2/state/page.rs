// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 §9.1 selective access under a single independently trusted decision.
//! Neither a commit nor a file-supplied decision establishes authority.

use super::{
    Access, Bank, Digest, EpochKey, Error, Geometry, Head, Meter, Recovery, Release, Resource,
    Revision, SelectedPage,
    decision::Decision,
    directory::Interval,
    protection::Plain,
    slot::{Address, Slot},
    storage::read_failure,
};
use crate::v2::{FrameType, snapshot::transport::HEADER};
use purrdf_lex::cbor::head;
use purrdf_model::layout::{Span, Value};
use std::io;

/// A trusted result of full recovery or an authorized attestation of one.
/// Require independent provenance for this entire tuple.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecisionPin {
    /// Complete decision identity.
    pub head: Head,
    /// Location checked against the pinned frame identifier.
    pub bank: Bank,
}

/// One locked or immutable storage representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangePin {
    /// Stable identity of the storage object.
    pub identity: Digest,
    /// Exact byte count.
    pub length: u64,
    /// Strong validator covering every byte, including inactive slots.
    pub validator: Digest,
}

/// Request for one authorized view of a particular file.
#[derive(Clone, Copy, Debug)]
pub struct PageGrant {
    /// Independently trusted selection.
    pub decision: DecisionPin,
    /// Snapshot pinned before the operation.
    pub file: RangePin,
    /// Authorized recipient of the requested value.
    pub audience: Digest,
}

/// Scope of an individual disclosure. A field never authorizes a page.
#[derive(Clone, Copy, Debug)]
pub enum Disclosure {
    /// Read the complete logical page at this coordinate.
    Page(usize),
    /// Read only the value and presence bit of the named element.
    Field(Access),
    /// Disclose the directory chunks and neighbouring identifiers in the proof.
    Proof(usize),
}

/// A range adapter holding a shared lock or an immutable snapshot. Keep
/// proof material and all undisclosed bytes within the verification boundary.
pub trait RangeSource {
    /// Require a trusted decision, an independent binding of the admitted
    /// release prefix to this representation, and authority for the audience,
    /// operation and intermediate proof material. Recheck the validator.
    ///
    /// # Errors
    /// Return [`Error::Untrusted`] without a trusted full recovery or attestation,
    /// [`Error::Denied`] without permission and [`Error::ChangedRepresentation`]
    /// on loss of continuity.
    fn authorize(&self, grant: &PageGrant, disclosure: Disclosure) -> Result<(), Error>;

    /// Read the exact extent on the pinned representation and report the
    /// observed identity, length and strong validator for that same response.
    /// Enforce the validator on the request as well as on its response.
    ///
    /// # Errors
    /// Report missing extents as unexpected EOF or not found. Preserve
    /// other fetch failures as their original I/O errors.
    fn read(&mut self, expected: RangePin, at: u64, output: &mut [u8]) -> io::Result<RangePin>;
}

/// How to establish inclusion. Never switch methods on a failed check.
#[derive(Clone, Copy)]
pub enum Membership<'a> {
    /// Read the selected identifier at each computed physical position.
    Directory,
    /// Check exactly this P12 proof, including its embedded coordinate.
    Compact(&'a [u8]),
}
purrdf_hash::debug_non_exhaustive!(Membership<'_> {});

/// A single typed element and the evidence for its required pages.
#[derive(Clone, Copy, Debug)]
pub struct FieldRequest<'a> {
    /// Identifier in the admitted schema.
    pub field: u64,
    /// Element within the field.
    pub index: u64,
    /// Membership method for the page containing the value.
    pub value: Membership<'a>,
    /// Supply exactly when a different page holds the presence bit.
    pub presence: Option<Membership<'a>>,
}

pub(super) struct ResolvedField<'a> {
    pub(super) access: Access,
    value: Membership<'a>,
    presence: Option<Membership<'a>>,
}

impl<'a> FieldRequest<'a> {
    pub(super) fn resolve(
        self,
        release: &Release<'_>,
        meter: &mut Meter,
    ) -> Result<ResolvedField<'a>, Error> {
        meter.debit(Resource::Fields, 1)?;
        Ok(ResolvedField {
            access: release.fields.access(self.field, self.index)?,
            value: self.value,
            presence: self.presence,
        })
    }
}

/// Directory chunks and sibling values for one authorized coordinate.
/// Keep this record within the authorized audience.
pub struct PageProof(Plain);
purrdf_hash::debug_non_exhaustive!(PageProof {});

impl PageProof {
    /// The encoded P12 record, including the adjacent directory bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.0.0
    }
}

/// A verified logical page. This proves membership only. No result about
/// another page, the whole image, durability or currency follows.
pub struct Page {
    /// Pinned decision frame identifier.
    pub decision: Digest,
    /// Requested logical coordinate.
    pub coordinate: usize,
    /// Exact selected bank, page generation and frame identifier.
    pub selected: SelectedPage,
    body: Plain,
}
purrdf_hash::debug_non_exhaustive!(Page {});

impl Page {
    /// Logical bytes without the generation prefix.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.body.0[8..]
    }
}

impl Recovery {
    /// The local selection. Establish its trust basis independently before
    /// granting access. No lock, storage validator or authority is retained.
    #[must_use]
    pub const fn decision_pin(&self) -> DecisionPin {
        DecisionPin {
            head: self.head,
            bank: self.decision.bank,
        }
    }

    /// Produce a compact proof from an already verified directory. Require
    /// the grant to cover selection bits, adjacent identifiers, equality
    /// information and the exact audience for this decision.
    ///
    /// # Errors
    /// Refuse whole-bank slots, a foreign decision, an invalid coordinate,
    /// lost authority, exhausted limits or a directory mismatch.
    pub fn prove_page(
        &self,
        grant: &PageGrant,
        coordinate: usize,
        source: &dyn RangeSource,
        meter: &mut Meter,
    ) -> Result<PageProof, Error> {
        if self.revision != Revision::Selected {
            return Err(Error::Unsupported);
        }
        if grant.decision != self.decision_pin() {
            return Err(Error::Mismatch);
        }
        let plan = Interval::new(self.pages.len(), coordinate)?;
        let scope = Disclosure::Proof(coordinate);
        source.authorize(grant, scope)?;
        let directory = self.directory_bytes(meter)?;
        let bytes = plan.encode(&directory.0, &self.decision.directory, meter)?;
        source.authorize(grant, scope)?;
        Ok(PageProof(bytes))
    }

    pub(super) fn directory_bytes(&self, meter: &mut Meter) -> Result<Plain, Error> {
        let selection = &self.decision.selection.0;
        let length = selection.len() + self.pages.len() * 32;
        meter.debit(Resource::Work, length as u64)?;
        let mut directory = Plain(Vec::new());
        directory.0.try_reserve_exact(length)?;
        directory.0.extend_from_slice(selection);
        for page in &self.pages {
            directory.0.extend_from_slice(&page.identifier);
        }
        Ok(directory)
    }
}

// Each bank has identical physical widths. Measure the prescribed content
// with the writer. The two integrity byte strings each occupy 34 bytes.
struct BankLayout {
    starts: Vec<u64>,
    stride: u64,
}

impl BankLayout {
    fn new(prefix: u64, geometry: &Geometry<'_>, meter: &mut Meter) -> Result<Self, Error> {
        let count = geometry.pages.len() + 1;
        meter.debit(Resource::Work, count as u64)?;
        let mut starts = Vec::new();
        starts.try_reserve_exact(count + 1)?;
        let first = prefix
            .checked_add(HEADER.len() as u64)
            .ok_or(Error::Overflow)?;
        let mut pos = first;
        let mut content = [0; 128];
        for coordinate in 0..count {
            starts.push(pos);
            let address = Address::new(geometry, Bank::Zero, coordinate)?;
            let mut cursor = io::Cursor::new(content.as_mut_slice());
            address.content(geometry, &mut cursor)?;
            // Array, kind, type, two flags, content, decoded length, digest,
            // plain storage, payload, identifier and empty signatures.
            let size = 2
                + head::head_len(FrameType::StatePage as u64)
                + 2
                + cursor.position() as usize
                + 2 * head::head_len(address.length as u64)
                + 34
                + 2
                + address.length
                + 34
                + 1;
            pos = pos.checked_add(size as u64).ok_or(Error::Overflow)?;
        }
        starts.push(pos);
        Ok(Self {
            starts,
            stride: pos - first,
        })
    }

    fn extent(&self, bank: Bank, coordinate: usize) -> Result<(u64, usize), Error> {
        let range = self
            .starts
            .get(coordinate..)
            .and_then(<[u64]>::first_chunk::<2>)
            .ok_or(Error::Invalid)?;
        let start = range[0]
            .checked_add(self.stride * bank as u64)
            .ok_or(Error::Overflow)?;
        Ok((
            start,
            usize::try_from(range[1] - range[0]).map_err(|_| Error::Overflow)?,
        ))
    }
}

struct Fetch<'a> {
    source: &'a mut dyn RangeSource,
    grant: &'a PageGrant,
    scope: Disclosure,
    meter: &'a mut Meter,
}

impl Fetch<'_> {
    fn check(&self) -> Result<(), Error> {
        self.source.authorize(self.grant, self.scope)
    }

    fn bytes(&mut self, at: u64, length: usize) -> Result<Plain, Error> {
        let file = self.grant.file;
        self.check()?;
        if at
            .checked_add(length as u64)
            .is_none_or(|end| end > file.length)
        {
            return Err(Error::Incomplete);
        }
        self.meter.debit(Resource::Input, length as u64)?;
        self.meter.debit(Resource::Work, length as u64)?;
        let mut data = Plain(Vec::new());
        data.0.try_reserve_exact(length)?;
        data.0.resize(length, 0);
        if self
            .source
            .read(file, at, &mut data.0)
            .map_err(read_failure)?
            != file
        {
            return Err(Error::ChangedRepresentation);
        }
        Ok(data)
    }
}

struct Lookup<'a> {
    geometry: Geometry<'a>,
    opener: Digest,
    layout: BankLayout,
    decision: Decision,
    directory: Option<Plain>,
}

impl<'a> Lookup<'a> {
    fn start(
        release: &'a Release<'_>,
        fetch: &mut Fetch<'_>,
        key: &mut Option<&mut EpochKey<'_>>,
    ) -> Result<Self, Error> {
        fetch.check()?;
        let pin = fetch.grant.decision;
        let head = pin.head;
        fetch.grant.check_release(release)?;
        let geometry = release.geometry(Revision::Selected);
        let prefix = release.prefix.len() as u64;
        if fetch.bytes(prefix, HEADER.len())?.0 != HEADER {
            return Err(Error::Invalid);
        }
        fetch.meter.hash(HEADER.len() as u64)?;
        let opener = crate::v2::snapshot::opener();
        let count = geometry.pages.len();
        let layout = BankLayout::new(prefix, &geometry, fetch.meter)?;
        let (data, slot) = Self::frame(fetch, &geometry, &layout, pin.bank, count)?;
        let parts = slot
            .verify(&data.0, &opener, fetch.meter)?
            .ok_or(Error::Invalid)?;
        if parts.identifier != head.identifier {
            return Err(Error::Invalid);
        }
        match (geometry.key, key.as_ref()) {
            (Some(name), Some(epoch)) => epoch.check(name)?,
            (Some(_), None) => return Err(Error::Opaque),
            (None, Some(_)) => return Err(Error::Mismatch),
            (None, None) => {}
        }
        let logical = Decision::length(Revision::Selected, count);
        let (id, plain) = slot
            .open_verified(&data.0, &opener, key, logical, &parts, fetch.meter)?
            .ok_or(Error::Invalid)?;
        let decision = Decision::decode(pin.bank, id, &plain.0, &geometry)?;
        if decision.generation != head.generation
            || decision.request != head.request
            || decision.image != head.image
            || release
                .manifest(head.generation, head.image, fetch.meter)?
                .1
                != head.manifest
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            geometry,
            opener,
            layout,
            decision,
            directory: None,
        })
    }

    fn frame(
        fetch: &mut Fetch<'_>,
        geometry: &Geometry<'_>,
        layout: &BankLayout,
        bank: Bank,
        coordinate: usize,
    ) -> Result<(Plain, Slot), Error> {
        fetch.meter.debit(Resource::Pages, 1)?;
        let (at, len) = layout.extent(bank, coordinate)?;
        let data = fetch.bytes(at, len)?;
        let slot = Slot::parse(
            &data.0,
            0,
            geometry,
            Address::new(geometry, bank, coordinate)?,
        )
        .map_err(|error| match error {
            // The entire fixed extent arrived. A frame needing another
            // byte contradicts the admitted geometry.
            Error::Incomplete => Error::Invalid,
            other => other,
        })?;
        if slot.end != len {
            return Err(Error::Invalid);
        }
        Ok((data, slot))
    }

    fn identifiers(
        &mut self,
        fetch: &mut Fetch<'_>,
        coordinate: usize,
        id: &Digest,
    ) -> Result<(), Error> {
        let selection = &self.decision.selection.0;
        let start = selection.len() + coordinate * 32;
        if let Some(directory) = &self.directory {
            if directory.0.get(start..start + 32) != Some(id.as_slice()) {
                return Err(Error::Invalid);
            }
            return Ok(());
        }
        let count = self.geometry.pages.len();
        let len = selection.len() + 32 * count;
        fetch.meter.debit(Resource::Work, len as u64)?;
        let mut directory = Plain(Vec::new());
        directory.0.try_reserve_exact(len)?;
        directory.0.extend_from_slice(selection);
        for i in 0..count {
            if i == coordinate {
                directory.0.extend_from_slice(id);
                continue;
            }
            let (at, length) = self.layout.extent(self.decision.selected(i)?, i)?;
            // Only the identifier bytes are read. One empty signature array
            // follows them at the end of the fixed state frame.
            let offset = at.checked_add(length as u64 - 33).ok_or(Error::Overflow)?;
            directory.0.extend_from_slice(&fetch.bytes(offset, 32)?.0);
        }
        if fetch.meter.unit(&directory.0)? != self.decision.directory {
            return Err(Error::Invalid);
        }
        self.directory = Some(directory);
        Ok(())
    }

    fn page(
        &mut self,
        fetch: &mut Fetch<'_>,
        coordinate: usize,
        method: Membership<'_>,
        key: &mut Option<&mut EpochKey<'_>>,
    ) -> Result<Page, Error> {
        let bank = self.decision.selected(coordinate)?;
        let (data, slot) = Self::frame(fetch, &self.geometry, &self.layout, bank, coordinate)?;
        let parts = slot
            .verify(&data.0, &self.opener, fetch.meter)?
            .ok_or(Error::Invalid)?;
        match method {
            Membership::Directory => self.identifiers(fetch, coordinate, &parts.identifier)?,
            Membership::Compact(proof) => Interval::new(self.geometry.pages.len(), coordinate)?
                .verify(
                    proof,
                    &self.decision.selection.0,
                    &parts.identifier,
                    &self.decision.directory,
                    fetch.meter,
                )?,
        }
        let length = self.geometry.pages[coordinate] as usize + 8;
        let (identifier, body) = slot
            .open_verified(&data.0, &self.opener, key, length, &parts, fetch.meter)?
            .ok_or(Error::Invalid)?;
        let generation = u64::from_le_bytes(*body.0.first_chunk().ok_or(Error::Invalid)?);
        self.decision.page_generation(generation)?;
        fetch.check()?;
        Ok(Page {
            decision: self.decision.identifier,
            coordinate,
            selected: SelectedPage {
                bank,
                generation,
                identifier,
            },
            body,
        })
    }
}

// A compiled field element and each of its presence bits fit their own
// page. Never fetch a second value page or expose padding from the first.
struct Location {
    coordinate: usize,
    bytes: std::ops::Range<usize>,
}

impl Location {
    fn find(span: Span, pages: &[u32], meter: &mut Meter) -> Result<Self, Error> {
        let bytes = span.byte_range();
        let mut start = 0;
        for (coordinate, size) in pages.iter().enumerate() {
            meter.debit(Resource::Work, 1)?;
            let end = start + u64::from(*size);
            if bytes.start < end {
                if bytes.end > end {
                    return Err(Error::Invalid);
                }
                let at = usize::try_from(bytes.start - start).map_err(|_| Error::Overflow)?;
                let limit = usize::try_from(bytes.end - start).map_err(|_| Error::Overflow)?;
                return Ok(Self {
                    coordinate,
                    bytes: at..limit,
                });
            }
            start = end;
        }
        Err(Error::Invalid)
    }
}

impl PageGrant {
    /// Produce a compact proof by recovering an independently authorized
    /// snapshot. The source must grant full recovery within the host and
    /// disclosure of the directory evidence to the audience. Use the P4
    /// digest of the entire representation as the strong validator.
    ///
    /// # Errors
    /// Refuse an invalid coordinate, missing authority, a changed snapshot,
    /// insufficient resources, a failed recovery or a different selection.
    pub fn prove_page(
        &self,
        release: &Release<'_>,
        source: &mut dyn RangeSource,
        coordinate: usize,
        key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<PageProof, Error> {
        Interval::new(release.definition.pages.len(), coordinate)?;
        let mut fetch = Fetch {
            source,
            grant: self,
            scope: Disclosure::Proof(coordinate),
            meter,
        };
        fetch.check()?;
        self.check_release(release)?;
        if self.file.length > release.maximum {
            return Err(Error::Mismatch);
        }
        let length = usize::try_from(self.file.length).map_err(|_| Error::Overflow)?;
        fetch.meter.debit(Resource::Recovery, self.file.length)?;
        let snapshot = fetch.bytes(0, length)?;
        if fetch.meter.unit(&snapshot.0)? != self.file.validator {
            return Err(Error::ChangedRepresentation);
        }
        fetch.check()?;
        let recovered = release.read_accessed(&snapshot.0, key, false, fetch.meter)?;
        recovered.prove_page(self, coordinate, fetch.source, fetch.meter)
    }

    pub(super) fn check_release(&self, release: &Release<'_>) -> Result<(), Error> {
        let head = self.decision.head;
        if head.release != release.admission.release
            || head.definition != release.admission.definition
            || head.instance != release.definition.instance
            || head.epoch != release.definition.epoch
        {
            return Err(Error::Mismatch);
        }
        Ok(())
    }

    /// Verify one selected page on the authorized representation. No
    /// other data payload is read. Validate the decision independently
    /// before trusting its identity or disclosing proof material.
    ///
    /// # Errors
    /// Refuse an untrusted or denied read, a missing key, exhausted
    /// capacity, invalid proof, missing extent, fetch failure or change
    /// of representation without releasing the logical page.
    pub fn read_page(
        &self,
        release: &Release<'_>,
        source: &mut dyn RangeSource,
        coordinate: usize,
        method: Membership<'_>,
        mut key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Page, Error> {
        if coordinate >= release.definition.pages.len() {
            return Err(Error::Invalid);
        }
        let mut fetch = Fetch {
            source,
            grant: self,
            scope: Disclosure::Page(coordinate),
            meter,
        };
        let mut lookup = Lookup::start(release, &mut fetch, &mut key)?;
        lookup.page(&mut fetch, coordinate, method, &mut key)
    }

    /// Read one authorized field. Supply a proof method for the value and
    /// for the presence byte if it lies on another page. The callback gets
    /// only the admitted value. Keep any retained value within the audience.
    ///
    /// # Errors
    /// In addition to [`Self::read_page`] failures, reject an unknown
    /// element, invalid field value, absent asset or missing presence bit.
    pub fn read_field<T>(
        &self,
        release: &Release<'_>,
        source: &mut dyn RangeSource,
        request: FieldRequest<'_>,
        key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
        consume: impl FnOnce(Option<Value<'_>>) -> T,
    ) -> Result<T, Error> {
        let field = request.resolve(release, meter)?;
        self.read_resolved(release, source, &field, key, meter, consume)
    }

    pub(super) fn read_resolved<T>(
        &self,
        release: &Release<'_>,
        source: &mut dyn RangeSource,
        request: &ResolvedField<'_>,
        mut key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
        consume: impl FnOnce(Option<Value<'_>>) -> T,
    ) -> Result<T, Error> {
        let access = request.access;
        let mut fetch = Fetch {
            source,
            grant: self,
            scope: Disclosure::Field(access),
            meter,
        };
        let mut lookup = Lookup::start(release, &mut fetch, &mut key)?;
        let position = Location::find(access.value, lookup.geometry.pages, fetch.meter)?;
        let page = lookup.page(&mut fetch, position.coordinate, request.value, &mut key)?;
        let presence = if let Some(span) = access.presence {
            let flag = Location::find(span, lookup.geometry.pages, fetch.meter)?;
            let extra;
            let bytes = if flag.coordinate == position.coordinate {
                if request.presence.is_some() {
                    return Err(Error::Invalid);
                }
                page.bytes()
            } else {
                extra = lookup.page(
                    &mut fetch,
                    flag.coordinate,
                    request.presence.ok_or(Error::Incomplete)?,
                    &mut key,
                )?;
                extra.bytes()
            };
            Some(*bytes.get(flag.bytes.start).ok_or(Error::Invalid)?)
        } else {
            if request.presence.is_some() {
                return Err(Error::Invalid);
            }
            None
        };
        let bytes = page.bytes().get(position.bytes).ok_or(Error::Invalid)?;
        let value =
            release
                .fields
                .read_parts(access, bytes, presence, &release.assets, fetch.meter)?;
        fetch.check()?;
        Ok(consume(value))
    }
}
