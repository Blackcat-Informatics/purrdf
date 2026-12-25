// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Pin the exact immutable release and resolve the definition through
//! its own P3 visibility, including for an offline working file.

use super::{Digest, Error, Geometry, Meter, Resource, Revision, ValueName, layout::Table};
use crate::v2::{
    MalformedReason, ReadGraph, ReadLimits, Referent, SignatureInputs, StateFold, WholeFileRead,
    WireError, fields::Fields, read_second_only_with_file_outcome,
};
use crate::{FastMap, FastSet};
use std::borrow::Cow;

pub(super) const RECORD: u64 = 1024 * 1024;

/// Independent pins for the epoch immediately preceding a migration.
#[derive(Clone, Copy, Debug)]
pub struct Previous {
    /// Prior definition pin.
    pub definition: ValueName,
    /// Independently authenticated frozen manifest of that epoch.
    pub manifest: ValueName,
}

/// Pins obtained from a trusted source outside the working file.
#[derive(Clone, Copy, Debug)]
pub struct Admission {
    /// Effective P5 commit identifier.
    pub release: Digest,
    /// P4 name and length of the state definition.
    pub definition: ValueName,
    /// Required exactly for a nonzero epoch.
    pub previous: Option<Previous>,
}

/// A checked release. Retain the exact prefix for comparison under the
/// host lock. No working segment or mutable bytes belong to this view.
pub struct Release<'a> {
    pub(super) authentication: Option<(Digest, crate::v2::secure::Acceptance)>,
    pub(super) prefix: &'a [u8],
    pub(super) maximum: u64,
    pub(super) admission: Admission,
    pub(super) definition: Definition,
    pub(super) fields: Table,
    pub(super) assets: Assets<'a>,
    pub(super) operations: crate::v2::state::operations::Operations<'a>,
}

impl std::fmt::Debug for Release<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Release")
            .field("authenticated", &self.authentication.is_some())
            .finish_non_exhaustive()
    }
}

pub(super) struct Assets<'a>(FastMap<Digest, Cow<'a, [u8]>>);

impl Drop for Assets<'_> {
    fn drop(&mut self) {
        for bytes in self.0.values_mut() {
            crate::v2::read::Plaintext::wipe_owned(bytes);
        }
    }
}

impl<'a> Assets<'a> {
    fn resolve(state: StateFold<'a>, meter: &mut Meter) -> Result<Self, Error> {
        let visible = &state.references.visible;
        meter.debit(
            Resource::Work,
            state.references.bindings.len() as u64 + state.blobs.len() as u64,
        )?;
        let mut names = FastSet::default();
        names.try_reserve(state.references.bindings.len())?;
        for (position, binding) in state.references.bindings.iter().enumerate() {
            if let Referent::Blob(digest) = binding.referent
                && !visible.hides_binding(position)
                && !visible.hides_blob(&digest)
            {
                names.insert(digest);
            }
        }
        let mut blobs = Self(FastMap::default());
        blobs.0.try_reserve(state.blobs.len())?;
        for mut blob in state.blobs {
            if !names.contains(&blob.name.digest) {
                continue;
            }
            let index = state
                .blob_set
                .binary_search_by_key(&blob.name.digest, |b| b.name.digest)
                .map_err(|_| Error::Invalid)?;
            let declared = &state.blob_set[index];
            if !declared.present || declared.name != blob.name {
                return Err(Error::Invalid);
            }
            blobs
                .0
                .entry(blob.name.digest)
                .or_insert_with(|| std::mem::take(&mut blob.bytes));
        }
        Ok(blobs)
    }

    pub(super) fn object(&self, digest: &Digest, meter: &mut Meter) -> Result<(), Error> {
        meter.debit(Resource::References, 1)?;
        self.0
            .contains_key(digest)
            .then_some(())
            .ok_or(Error::Invalid)
    }

    pub(super) fn bytes(&self, pin: ValueName, meter: &mut Meter) -> Result<&[u8], Error> {
        meter.debit(Resource::References, 1)?;
        let bytes = self.0.get(&pin.digest).ok_or(Error::Incomplete)?;
        if pin.length != bytes.len() as u64 {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::Decoded, pin.length)?;
        if meter.unit(bytes)? != pin.digest {
            return Err(Error::Invalid);
        }
        Ok(bytes)
    }

    pub(super) fn record(&self, pin: ValueName, meter: &mut Meter) -> Result<&[u8], Error> {
        if pin.length > RECORD {
            return Err(Error::Capacity {
                resource: Resource::Decoded,
                requested: pin.length,
            });
        }
        meter.debit(Resource::Work, pin.length)?;
        self.bytes(pin, meter)
    }
}

pub(super) struct Definition {
    pub(super) instance: Digest,
    pub(super) epoch: u64,
    pub(super) schema: ValueName,
    pub(super) layout: ValueName,
    pub(super) initial: ValueName,
    pub(super) pages: Vec<u32>,
    pub(super) key: Option<Digest>,
    migration: Option<ValueName>,
}

pub(super) fn write_pin(output: &mut impl std::io::Write, name: ValueName) -> std::io::Result<()> {
    use purrdf_lex::cbor::head;
    head::write_head(output, head::ARRAY, 2)?;
    crate::v2::references::write_blob_name(output, &name.digest)?;
    crate::v2::fields::write_uint(output, name.length)
}

pub(super) fn pin(fields: &mut Fields<'_>) -> Result<ValueName, WireError> {
    fields.record(2)?;
    fields.record(2)?;
    fields.fixed_uint(1, MalformedReason::UnregisteredValue)?;
    Ok(ValueName {
        digest: *fields.fixed_bytes()?,
        length: fields.uint()?,
    })
}

impl Definition {
    fn read(data: &[u8], meter: &mut Meter) -> Result<Self, Error> {
        let mut fields = Fields::new(data);
        fields.record(10)?;
        if fields.text()? != "gts2 state" {
            return Err(Error::Invalid);
        }
        if fields.uint()? != 1 {
            return Err(Error::Unsupported);
        }
        let instance = *fields.fixed_bytes()?;
        let epoch = fields.uint()?;
        let schema = pin(&mut fields)?;
        let layout = pin(&mut fields)?;
        let initial = pin(&mut fields)?;
        let count = fields.array()?;
        if count > 4096 {
            return Err(Error::Capacity {
                resource: Resource::Pages,
                requested: count,
            });
        }
        if count == 0 {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::Pages, count)?;
        let mut pages = Vec::new();
        pages.try_reserve_exact(count as usize)?;
        let mut total = 0;
        for _ in 0..count {
            let length = fields.uint()?;
            if length == 0 {
                return Err(Error::Invalid);
            }
            if length > 65536 {
                return Err(Error::Capacity {
                    resource: Resource::Decoded,
                    requested: length,
                });
            }
            pages.push(length as u32);
            total += length;
        }
        if total != initial.length {
            return Err(Error::Invalid);
        }
        fields.record(2)?;
        let key = match (fields.text()?, fields.option(Fields::fixed_bytes)?.copied()) {
            ("clear", None) => None,
            ("private", Some(key)) => Some(key),
            _ => return Err(Error::Invalid),
        };
        let migration = fields.option(pin)?;
        fields.finish()?;
        if (epoch == 0) != migration.is_none() {
            return Err(Error::Invalid);
        }
        Ok(Self {
            instance,
            epoch,
            schema,
            layout,
            initial,
            pages,
            key,
            migration,
        })
    }

    fn check_previous(
        &self,
        previous: Option<Previous>,
        assets: &Assets<'_>,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        let Some(migration) = self.migration else {
            return if previous.is_none() {
                Ok(())
            } else {
                Err(Error::Mismatch)
            };
        };
        let prior = previous.ok_or(Error::Mismatch)?;
        let mut fields = Fields::new(assets.record(migration, meter)?);
        fields.record(3)?;
        if pin(&mut fields)? != prior.definition
            || pin(&mut fields)? != prior.manifest
            || pin(&mut fields)? != self.initial
        {
            return Err(Error::Mismatch);
        }
        fields.finish()?;
        let parent = Self::read(assets.record(prior.definition, meter)?, meter)?;
        if parent.instance != self.instance
            || parent.epoch.checked_add(1).ok_or(Error::Overflow)? != self.epoch
            || self.key.is_some() && self.key == parent.key
        {
            return Err(Error::Mismatch);
        }
        let mut manifest = Fields::new(assets.record(prior.manifest, meter)?);
        manifest.record(12)?;
        if manifest.text()? != "gts2 frozen state" || manifest.uint()? != 1 {
            return Err(Error::Invalid);
        }
        manifest.fixed_bytes::<32>()?;
        if pin(&mut manifest)? != prior.definition
            || *manifest.fixed_bytes::<32>()? != parent.instance
            || manifest.uint()? != parent.epoch
            || pin(&mut manifest)? != parent.schema
            || pin(&mut manifest)? != parent.layout
        {
            return Err(Error::Mismatch);
        }
        let generation = manifest.uint()?;
        let image = pin(&mut manifest)?;
        if image.length != parent.initial.length || (generation == 0 && image != parent.initial) {
            return Err(Error::Mismatch);
        }
        let graph = manifest.option(|f| {
            f.record(2)?;
            f.fixed_uint(3, MalformedReason::UnregisteredValue)?;
            f.fixed_bytes::<32>()
        })?;
        let projection = manifest.option(Fields::fixed_bytes::<32>)?;
        if projection.is_some() && graph.is_none() {
            return Err(Error::Invalid);
        }
        manifest.finish()?;
        Ok(())
    }
}

impl<'a> Release<'a> {
    /// Open an exact, independently delimited release prefix. Verify every
    /// generation 2 opener, the named P5 state and its visible P4 bindings.
    /// Compile the physical table and validate the full initial image.
    ///
    /// # Errors
    /// Reject missing pins, malformed assets, bad geometry, incomplete
    /// releases, unavailable state and exhausted limits.
    pub fn admit(
        prefix: &'a [u8],
        admission: Admission,
        limits: ReadLimits,
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        meter.debit(Resource::Input, prefix.len() as u64)?;
        let keys = SignatureInputs::default();
        let file = match read_second_only_with_file_outcome(prefix, limits, &keys, None)? {
            WholeFileRead::Opened(file) => file,
            WholeFileRead::Unopened(file) => return Err(super::unopened(&file)),
        };
        Self::resolve(prefix, admission, file.graph, None, meter)
    }

    /// Admit a release for handoff using independent P6 publisher grants
    /// and a trusted exact-byte checkpoint under the strict P7 policy.
    /// Every trusted key in `publishers` is required. Supply P8 inputs only
    /// for a protected view. Keep opened assets within the authorized host.
    ///
    /// # Errors
    /// Reject a missing signature, failed checkpoint, incomplete view,
    /// invalid release or resource refusal before exposing any asset.
    pub fn admit_signed(
        prefix: &'a [u8],
        admission: Admission,
        limits: ReadLimits,
        publishers: &SignatureInputs<'_>,
        checkpoint: &Digest,
        sealing: Option<&'a crate::v2::sealing::SealingInputs>,
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        let (graph, acceptance) = Self::authenticate(
            prefix,
            limits,
            publishers,
            checkpoint,
            sealing,
            meter,
            crate::v2::secure::Traversal::Whole,
        )?;
        Self::resolve(
            prefix,
            admission,
            graph,
            Some((*checkpoint, acceptance)),
            meter,
        )
    }

    pub(super) fn authenticate(
        prefix: &'a [u8],
        limits: ReadLimits,
        publishers: &SignatureInputs<'_>,
        checkpoint: &Digest,
        sealing: Option<&'a crate::v2::sealing::SealingInputs>,
        meter: &mut Meter,
        traversal: crate::v2::secure::Traversal,
    ) -> Result<(ReadGraph<'a>, crate::v2::secure::Acceptance), Error> {
        use crate::v2::{
            secure::{Decision, Policy, observe_input},
            signature::COMPOSITE,
        };
        meter.debit(Resource::Input, prefix.len() as u64)?;
        meter.hash(prefix.len() as u64)?;
        let policy = Policy::strict(publishers.trusted_keys(), &[COMPOSITE]);
        let budget = super::meter::Verification::new(meter);
        let observed = observe_input(
            prefix,
            limits,
            &publishers.metered(&budget),
            sealing,
            policy,
            traversal,
        );
        budget.finish()?;
        let observed = observed?;
        if let Some(length) = observed.checkpoint_length() {
            meter.hash(length)?;
        }
        let acceptance = observed.judge(None, checkpoint)?;
        let result = observed.into_read_result();
        if acceptance.decision != Decision::Accepted {
            let refusal = super::Rejection {
                acceptance,
                read: result.and_then(Result::err),
            };
            return Err(Error::Rejected(purrdf_lex::allocation::try_boxed(refusal)?));
        }
        Ok((result.ok_or(Error::Incomplete)??, acceptance))
    }

    fn resolve(
        prefix: &'a [u8],
        admission: Admission,
        graph: ReadGraph<'a>,
        authentication: Option<(Digest, crate::v2::secure::Acceptance)>,
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        let ReadGraph::Second(graph) = graph else {
            return Err(Error::Invalid);
        };
        let graph = graph.require_complete_content()?;
        meter.debit(Resource::Work, graph.frame_wire.len() as u64)?;
        if !graph.blob_length_conflicts.is_empty()
            || graph.left_out != 0
            || graph
                .frame_wire
                .iter()
                .any(|frame| frame.frame_type == Some(crate::v2::FrameType::StatePage as u64))
        {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::References, 1)?;
        let crate::v2::references::StateResolution::Named(named) =
            graph.state_resolution(&admission.release)
        else {
            return Err(Error::Mismatch);
        };
        meter.replay(named)?;
        let budget = super::meter::Verification::new(meter);
        let keys = SignatureInputs::default();
        let state = graph.replay_release(&admission.release, &keys.metered(&budget));
        budget.finish()?;
        let mut state = state?.ok_or(Error::Mismatch)?;
        let mut operations = state.operations.take().ok_or(Error::Invalid)?;
        operations.resolve(&state, meter)?;
        let assets = Assets::resolve(state, meter)?;
        let definition = Definition::read(assets.record(admission.definition, meter)?, meter)?;
        definition.check_previous(admission.previous, &assets, meter)?;
        let schema = assets.record(definition.schema, meter)?;
        let layout = assets.record(definition.layout, meter)?;
        let fields = Table::compile(schema, layout, &definition.pages, &assets, meter)?;
        fields.open(assets.bytes(definition.initial, meter)?, &assets, meter)?;
        let maximum = super::slot::maximum(prefix.len(), &definition)?;
        Ok(Self {
            authentication,
            prefix,
            maximum,
            admission,
            definition,
            fields,
            assets,
            operations,
        })
    }

    pub(super) fn geometry(&self, revision: Revision) -> Geometry<'_> {
        Geometry {
            release: self.admission.release,
            definition: self.admission.definition,
            initial: self.definition.initial,
            pages: &self.definition.pages,
            key: self.definition.key,
            revision,
        }
    }
}
