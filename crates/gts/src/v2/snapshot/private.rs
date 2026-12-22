// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 delegated reads of inline recipient snapshots.

use super::authority::Digest;
use super::native::NativeManifest;
use super::statement::Statement;
use super::transport::{HEADER, REGISTRY, exact_frame, payload_role};
use super::{
    AuthorityFrame, DerivationScope, RecipientScope, RecipientVisibility, SelectedSnapshot,
    SnapshotBinding, SnapshotBlock, SnapshotError, SnapshotLocation, SnapshotProjection,
    SnapshotRangeInput, SnapshotReader, SnapshotRole, catalog,
};
use crate::v2::{
    FrameEnvelope, FrameField, FrameType, Header, Item, LinkState, PayloadBudget, PayloadCapacity,
    PayloadState, ReadFailure, ReadWork, SignatureInputs,
    fields::Fields,
    payload::payload_digest,
    read::{Credit, Plaintext},
    sealing::{InnerKind, KeyTable, OpenedInner, OpeningCounts, SealingInputs, TableError},
};

/// One independently authorized recipient derivation under P8 sections 6.9 and 6.10.
///
/// Bind the range service to this immutable representation and supply the actual
/// registry 3 opener from authenticated evidence. The issuer must have a current
/// derivation grant for this exact projection, audience and family set.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RecipientGrant<'a> {
    /// Authorized principal, selection and source access.
    pub scope: RecipientScope<'a>,
    /// Opaque nonempty transport pin within the caller's size limit.
    pub representation: &'a [u8],
    /// Authenticated publication segment header.
    pub header: Header<'a>,
    /// Publication key access generation.
    pub key_generation: u64,
    /// Trusted P6 identifier for the delegated assertion.
    pub issuer: Digest,
    /// Complete layout revision one family set in increasing order.
    pub families: &'a [u8],
    /// Expected projected quad count.
    pub quad_count: u64,
    /// Expected P10 projected dataset digest.
    pub dataset: Digest,
}
purrdf_hash::debug_non_exhaustive!(RecipientGrant<'_> {});

#[derive(Clone, Copy, PartialEq, Eq)]
struct Address {
    location: SnapshotLocation,
    ordinal: u64,
    predecessor: Digest,
}

impl Address {
    fn parse(f: &mut Fields<'_>, parent: Option<Self>) -> Result<Self, SnapshotError> {
        f.record(6)?;
        let digest = *f.fixed_bytes()?;
        let start = f.uint()?;
        let encoded = f.uint()?;
        let decoded = f.uint()?;
        let ordinal = f.uint()?;
        let predecessor = *f.fixed_bytes()?;
        let location = if let Some(parent) = parent {
            if ordinal == 0 || ordinal >= parent.ordinal {
                return Err(SnapshotError::Structure);
            }
            SnapshotLocation::from_parent(parent.location.start, digest, start, encoded, decoded)?
        } else {
            SnapshotLocation {
                digest,
                start,
                encoded,
                decoded,
            }
        };
        Ok(Self {
            location,
            ordinal,
            predecessor,
        })
    }

    fn end(self) -> Result<u64, SnapshotError> {
        self.location
            .start
            .checked_add(self.location.encoded)
            .ok_or(SnapshotError::Extent)
    }

    fn failure(self, cause: SnapshotError) -> SnapshotError {
        match purrdf_lex::allocation::try_boxed(cause) {
            Ok(cause) => SnapshotError::PrivateBlock {
                location: self.location,
                cause,
            },
            Err(e) => SnapshotError::Allocation(e),
        }
    }

    fn admit<R>(self, reader: &SnapshotReader<R>) -> Result<(), SnapshotError> {
        let loc = self.location;
        if loc.encoded == 0 || self.end()? > reader.size {
            return Err(SnapshotError::Extent);
        }
        let limits = reader.limits;
        if loc.encoded > limits.per_encoded_frame.min(limits.range_output)
            || loc.decoded > limits.per_frame
        {
            return Err(SnapshotError::Capacity);
        }
        Ok(())
    }

    fn fetch<R: SnapshotRangeInput>(
        self,
        reader: &mut SnapshotReader<R>,
    ) -> Result<Vec<u8>, SnapshotError> {
        self.admit(reader)?;
        reader.admit_decode(self.location.decoded)?;
        reader.fetch(self.location.start, self.location.encoded)
    }

    fn frame<'b, R: SnapshotRangeInput>(
        self,
        bytes: &'b [u8],
        reader: &mut SnapshotReader<R>,
        setup: bool,
    ) -> Result<FrameEnvelope<'b>, SnapshotError> {
        let frame = exact_frame(bytes)?;
        let expected = if self.ordinal == 0 {
            FrameType::Keys
        } else {
            FrameType::Sealed
        };
        if frame.field(FrameField::Storage) != [0x81, 1] {
            return Err(SnapshotError::Structure);
        }
        let length = frame.read_field(FrameField::DecodedLength).uint()?;
        if setup {
            if length != self.location.decoded {
                return Err(SnapshotError::Identity);
            }
        } else {
            reader.admit_decode(length)?;
        }
        let mut budget = PayloadBudget::new(PayloadCapacity {
            stored_bytes_per_frame: self.location.encoded,
            decoded_bytes_per_frame: length,
            decoded_bytes_per_read: length,
        });
        let checked = frame.check(&self.predecessor, None, REGISTRY, &mut budget)?;
        if let Some(error) = checked.malformed {
            return Err(error.into());
        }
        if checked.kind != Some(expected)
            || checked.link.state != LinkState::Linked
            || (setup && checked.link.effective_identifier != Some(self.location.digest))
        {
            return Err(SnapshotError::Identity);
        }
        match checked.payload.state {
            PayloadState::Verified(_) => {}
            PayloadState::Damaged(error) => return Err(SnapshotError::Damaged(error)),
            PayloadState::Unchecked(error) => return Err(SnapshotError::PayloadRefused(error)),
        }
        if self.ordinal != 0 {
            let length = frame.read_field(FrameField::Payload).bytes()?.len() as u64;
            if !crate::v2::sealing::CIPHERTEXT_LENGTH.contains(&length) {
                return Err(SnapshotError::Extent);
            }
            let mut content = frame.read_field(FrameField::Content);
            content.record(3)?;
            if content.uint()? != 0 || content.uint()? != self.ordinal {
                return Err(SnapshotError::Structure);
            }
            content.fixed_bytes::<32>()?;
            content.finish()?;
        }
        Ok(frame)
    }
}

struct Packet<'a> {
    opener: Digest,
    key_id: Digest,
    context: &'a [u8],
    publication: Digest,
    root: Address,
    keys: Address,
    first: Address,
}

impl<'a> Packet<'a> {
    fn parse(bytes: &'a [u8], grant: &RecipientGrant<'_>) -> Result<Self, SnapshotError> {
        let mut f = Fields::new(bytes);
        f.record(9)?;
        if f.uint()? != 1 || grant.representation.is_empty() || f.bytes()? != grant.representation {
            return Err(SnapshotError::Selector);
        }
        let opener = *f.fixed_bytes()?;
        let key_id = *f.fixed_bytes()?;
        let context = f.bytes()?;
        if context.len() > 64
            || grant.header.registry_version() != REGISTRY
            || grant.header.identifier() != Some(opener)
            || f.fixed_bytes::<32>()? != &grant.scope.audience
        {
            return Err(SnapshotError::Selector);
        }
        let publication = *f.fixed_bytes()?;
        let root = Address::parse(&mut f, None)?;
        f.record(2)?;
        let keys = Address::parse(&mut f, None)?;
        let first = Address::parse(&mut f, None)?;
        f.finish()?;
        if !crate::v2::sealing::CIPHERTEXT_LENGTH.contains(&first.location.decoded) {
            return Err(SnapshotError::Extent);
        }
        if keys.ordinal != 0
            || keys.predecessor != opener
            || first.ordinal != 1
            || first.predecessor != keys.location.digest
            || first.location.start != keys.end()?
            || root.ordinal <= 1
            || root.location.start < first.end()?
        {
            return Err(SnapshotError::Structure);
        }
        Ok(Self {
            opener,
            key_id,
            context,
            publication,
            root,
            keys,
            first,
        })
    }

    fn setup<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        inputs: &SealingInputs,
    ) -> Result<KeyTable<'static>, SnapshotError> {
        let bytes = self.keys.fetch(reader)?;
        let frame = self.keys.frame(&bytes, reader, true)?;
        if frame.field(FrameField::Content) != [0x82, 1, 0] {
            return Err(SnapshotError::Structure);
        }
        let mut table = KeyTable::default();
        let key = table
            .prepare(
                1,
                REGISTRY,
                frame.field(FrameField::Content),
                true,
                frame.read_field(FrameField::Payload).bytes()?,
                inputs,
            )
            .map_err(|e| match e {
                TableError::Wire(e) => SnapshotError::Wire(e),
                TableError::Allocation(e) => SnapshotError::Allocation(e),
            })?;
        if !key.matches_direct(&self.key_id, self.context) || !table.settle(key, Some((0, 2)))? {
            return Err(SnapshotError::Identity);
        }
        Ok(table)
    }
}

struct Openings<'a> {
    keys: &'a SealingInputs,
    table: KeyTable<'static>,
    failures: OpeningCounts,
    credit: Credit<'a>,
}

impl Openings<'_> {
    // The range account admits both the outer ciphertext and the inner
    // payload before opening. Limit the actual inner decode to that claim.
    fn open(
        &mut self,
        opener: &Digest,
        at: Address,
        frame: &FrameEnvelope<'_>,
        role: SnapshotRole,
    ) -> Result<Plaintext, SnapshotError> {
        let cipher = frame.read_field(FrameField::Payload).bytes()?;
        self.credit.locate(at.location.start);
        let (_, plain) = self.failures.open(
            &mut self.table,
            self.keys,
            opener,
            at.ordinal,
            frame,
            cipher,
            Some(&mut self.credit),
        )?;
        let mut budget = PayloadBudget::new(PayloadCapacity {
            stored_bytes_per_frame: at.location.decoded,
            decoded_bytes_per_frame: at.location.decoded,
            decoded_bytes_per_read: at.location.decoded,
        });
        let inner = OpenedInner::decode(plain.as_slice(), REGISTRY, &mut budget, |_| {})?;
        if inner.kind != InnerKind::Snapshot
            || inner.payload.len() as u64 != at.location.decoded
            || payload_role(&inner.payload)? != role
            || payload_digest(&inner.payload) != at.location.digest
        {
            return Err(SnapshotError::Identity);
        }
        Ok(Plaintext::copy_of(&inner.payload)?)
    }
}

fn root_children(
    payload: &[u8],
    root: Address,
    grant: &RecipientGrant<'_>,
) -> Result<(Address, Address), SnapshotError> {
    let mut f = Fields::new(&payload[2..]);
    f.record(9)?;
    if f.uint()? != 1
        || f.fixed_bytes::<32>()? != &grant.scope.audience
        || f.fixed_bytes::<32>()? != &grant.scope.history
    {
        return Err(SnapshotError::Selector);
    }
    f.record(2)?;
    if f.uint()? != 1 || f.fixed_bytes::<32>()? != &grant.scope.state {
        return Err(SnapshotError::Selector);
    }
    f.record(2)?;
    if f.uint()? != 1
        || f.uint()? != u64::from(grant.scope.variant.code())
        || f.count_and_digest()? != (grant.quad_count, &grant.dataset)
    {
        return Err(SnapshotError::Selector);
    }
    f.record(3)?;
    if f.uint()? != 1
        || f.array()? != grant.families.len() as u64
        || !super::trust::supported_families(grant.families)
    {
        return Err(SnapshotError::Selector);
    }
    for family in grant.families {
        if f.uint()? != u64::from(*family) {
            return Err(SnapshotError::Selector);
        }
    }
    f.record(0)?;
    let manifest = Address::parse(&mut f, Some(root))?;
    if !f.present()? {
        return Err(SnapshotError::Structure);
    }
    let authority = Address::parse(&mut f, Some(root))?;
    f.finish()?;
    if manifest.location.decoded > catalog::PAGE
        || manifest.ordinal == authority.ordinal
        || (manifest.end()? > authority.location.start
            && authority.end()? > manifest.location.start)
    {
        return Err(SnapshotError::Structure);
    }
    Ok((manifest, authority))
}

fn verify_authority<R: SnapshotRangeInput>(
    reader: &mut SnapshotReader<R>,
    credit: &mut Credit<'_>,
    payload: &[u8],
    expected: SelectedSnapshot<'_>,
    grant: &RecipientGrant<'_>,
    keys: &SignatureInputs<'_>,
) -> Result<(), SnapshotError> {
    let mut f = Fields::new(&payload[2..]);
    let inner = f.bytes()?;
    f.finish()?;
    let frames = inner
        .strip_prefix(&HEADER)
        .ok_or(SnapshotError::Structure)?;
    let bounded = &frames[..frames.len().min(super::MAX_AUTHORITY_FRAME)];
    let item = Item::first(bounded)?.ok_or(SnapshotError::Structure)?;
    let opener = catalog::opener();
    let frame = AuthorityFrame {
        bytes: item.bytes(),
        registry: REGISTRY,
        opener,
        predecessor: opener,
    };
    let envelope = item.frame()?.ok_or(SnapshotError::Structure)?;
    reader.admit_decode(envelope.read_field(FrameField::DecodedLength).uint()?)?;
    let proof = frame
        .verify_for(keys, Some(&grant.scope.audience), Some(credit))?
        .map_err(SnapshotError::Authority)?;
    if proof.signer() != &grant.issuer
        || !matches!(proof.statement, Statement::Derivation(actual) if actual == expected)
    {
        return Err(SnapshotError::Selector);
    }
    let id = envelope.read_field(FrameField::Identifier).fixed_bytes()?;
    catalog::check_commit(&frames[frame.bytes.len()..], id)?;
    Ok(())
}

/// A confidential bootstrap and its verified setup for delegated inline reads.
///
/// A session fixes the grant, representation, key generation and both setup
/// references. Drop it when authorization changes. The caller must isolate the
/// range transcript, diagnostics, keys and returned data inside this audience.
pub struct RecipientSession<'a> {
    grant: RecipientGrant<'a>,
    packet: Packet<'a>,
    opening: Openings<'a>,
    signatures: &'a SignatureInputs<'a>,
    admitted: Option<u64>,
}
purrdf_hash::debug_non_exhaustive!(RecipientSession<'_> {});

impl<'a> RecipientSession<'a> {
    /// Bind a private bootstrap to an authenticated transport and provisioned keys.
    /// Share the cryptographic allowance across the session, including setup
    /// and warm reads. Source labelling uses its own admission allowance.
    ///
    /// # Errors
    /// Rejects malformed references, a foreign opener, mismatched scope,
    /// cancelled key validation or insufficient work credit.
    pub fn new(
        grant: RecipientGrant<'a>,
        bootstrap: &'a [u8],
        keys: &'a SealingInputs,
        signatures: &'a SignatureInputs<'a>,
        work: ReadWork,
    ) -> Result<Self, SnapshotError> {
        let packet = Packet::parse(bootstrap, &grant)?;
        let mut credit = Credit::new(work.cryptographic_units, signatures.stop());
        credit.verification = signatures.verification;
        credit
            .debit_key_inputs(signatures, Some(keys))
            .map_err(ReadFailure::Stopped)?;
        Ok(Self {
            grant,
            packet,
            signatures,
            opening: Openings {
                keys,
                table: KeyTable::default(),
                failures: OpeningCounts::default(),
                credit,
            },
            admitted: None,
        })
    }

    /// Verify a delegated inline layout against its complete admitted source.
    ///
    /// Pass a fresh grant for every call, or `None` on revocation. Unavailable
    /// authorization returns no projection and issues no requests. Bind every
    /// response to the immutable transport pin. A successful range read establishes
    /// neither file validity nor membership in the outer commitment.
    ///
    /// # Errors
    /// Reports range, capacity, wire, authentication and projection failures
    /// privately. A withheld block leaves the query incomplete. Only inline
    /// revision one layouts without descriptor catalogs are supported.
    pub fn read_inline<'p, R: SnapshotRangeInput>(
        &mut self,
        reader: &mut SnapshotReader<R>,
        authorized: Option<&RecipientGrant<'_>>,
        source: &'p RecipientVisibility<'_>,
    ) -> Result<Option<&'p SnapshotProjection>, SnapshotError> {
        if authorized != Some(&self.grant) {
            self.admitted = None;
            return Ok(None);
        }
        let Some(projection) = source.projection(Some(self.grant.scope)) else {
            self.admitted = None;
            return Ok(None);
        };
        if projection.dataset_digest() != &self.grant.dataset
            || projection.quad_count() as u64 != self.grant.quad_count
            || self.admitted.is_some_and(|size| size != reader.size)
        {
            return Err(SnapshotError::Selector);
        }
        let p = &self.packet;
        for at in [p.keys, p.first, p.root] {
            at.admit(reader).map_err(|e| at.failure(e))?;
        }
        let opening = &mut self.opening;
        let mut first = if self.admitted.is_none() {
            let table = p
                .setup(reader, opening.keys)
                .map_err(|e| p.keys.failure(e))?;
            let bytes = p.first.fetch(reader).map_err(|e| p.first.failure(e))?;
            p.first
                .frame(&bytes, reader, true)
                .map_err(|e| p.first.failure(e))?;
            opening.table = table;
            Some(bytes)
        } else {
            None
        };
        let (manifest, authority) = (|| {
            let bytes = p.root.fetch(reader)?;
            let frame = p.root.frame(&bytes, reader, false)?;
            let root = opening.open(&p.opener, p.root, &frame, SnapshotRole::Root)?;
            root_children(root.as_slice(), p.root, &self.grant)
        })()
        .map_err(|e| p.root.failure(e))?;
        for at in [manifest, authority] {
            at.admit(reader).map_err(|e| at.failure(e))?;
            if (at.ordinal == 1
                && (at.predecessor != p.first.predecessor
                    || at.location.start != p.first.location.start
                    || at.location.encoded != p.first.location.encoded))
                || (at.ordinal != 1 && at.location.start < p.first.end()?)
            {
                return Err(at.failure(SnapshotError::Structure));
            }
        }
        if reader.usage.blocks >= reader.limits.blocks {
            return Err(manifest.failure(SnapshotError::Capacity));
        }
        reader.usage.blocks += 1;
        let mut child = |at: Address, role| {
            let (bytes, checked) = if at.ordinal == 1
                && let Some(bytes) = first.take()
            {
                reader.admit_decode(at.location.decoded)?;
                (bytes, true)
            } else {
                (at.fetch(reader)?, false)
            };
            let frame = if checked {
                exact_frame(&bytes)?
            } else if at.ordinal == 1 {
                reader.admit_decode(p.first.location.decoded)?;
                p.first.frame(&bytes, reader, true)?
            } else {
                at.frame(&bytes, reader, false)?
            };
            let plain = opening.open(&p.opener, at, &frame, role)?;
            Ok((bytes, plain))
        };
        let (bytes, body) =
            child(manifest, SnapshotRole::Block).map_err(|e| manifest.failure(e))?;
        let (_, proof) =
            child(authority, SnapshotRole::Authority).map_err(|e| authority.failure(e))?;
        let expected = SelectedSnapshot {
            scope: DerivationScope {
                history: self.grant.scope.history,
                projection: self.grant.scope.variant,
                layout_revision: 1,
                families: self.grant.families,
            },
            state: self.grant.scope.state,
            dataset: self.grant.dataset,
            quad_count: self.grant.quad_count,
            manifest: manifest.location.digest,
        };
        verify_authority(
            reader,
            &mut opening.credit,
            proof.as_slice(),
            expected,
            &self.grant,
            self.signatures,
        )
        .map_err(|e| authority.failure(e))?;
        let binding = SnapshotBinding {
            state: expected.state,
            variant: expected.scope.projection,
            manifest: manifest.location,
            authority: Some(authority.location),
        };
        let selected =
            reader.parse_manifest(binding, p.publication, SnapshotBlock::private(bytes, body))?;
        let layout = NativeManifest::open(&selected)?;
        if !layout.all_inline() {
            return Err(SnapshotError::Structure);
        }
        if !layout.reconstruct(reader, expected, projection)?.agrees {
            return Err(SnapshotError::Identity);
        }
        self.admitted = Some(reader.size);
        reader.usage.verified_frames += 3;
        Ok(Some(projection))
    }
}
