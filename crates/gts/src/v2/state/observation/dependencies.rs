// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The release fixes policy and code. Later evidence must resolve by exact
//! pin. No validation check invokes a guest.

use super::super::{
    Parameter,
    definition::{RECORD, pin},
};
use super::{
    Error, Meter, Objects, Release, Required, Resource, Scope, Status, Subject, ValueName,
};
use crate::v2::fields::Fields;

fn arguments(
    data: &[u8],
    parameters: Option<&[Parameter<'_>]>,
    meter: &mut Meter,
) -> Result<(), Error> {
    meter.debit(Resource::Work, data.len() as u64)?;
    let mut f = Fields::new(data);
    let count = f.array()?;
    if count > 1024 {
        return Err(Error::Capacity {
            resource: Resource::References,
            requested: count,
        });
    }
    if parameters.is_some_and(|p| p.len() as u64 != count) {
        return Err(Error::Mismatch);
    }
    for i in 0..count as usize {
        let value = f.bytes()?;
        if value.len() > 65536 || parameters.is_some_and(|p| p[i].width != value.len() as u64) {
            return Err(Error::Mismatch);
        }
    }
    f.finish()?;
    Ok(())
}

struct Dependencies<'a> {
    release: &'a Release<'a>,
    objects: &'a Objects<'a>,
    read: Option<&'a Required<'a>>,
    missing: Vec<ValueName>,
    status: Status,
}

impl<'a> Dependencies<'a> {
    fn missing(&mut self, name: ValueName, cause: Status) -> Result<(), Error> {
        self.status = self.status.combine(cause);
        self.missing.try_reserve(1)?;
        self.missing.push(name);
        Ok(())
    }

    fn hidden(&self, name: ValueName) -> bool {
        self.read
            .is_some_and(|r| r.graph.references.visible.hides_blob(&name.digest))
    }

    fn object(&mut self, name: ValueName, meter: &mut Meter) -> Result<Option<&'a [u8]>, Error> {
        meter.debit(Resource::References, 1)?;
        if self.hidden(name) {
            self.missing(name, Status::Opaque)?;
        } else if self
            .read
            .is_some_and(|r| r.view.unavailable.contains(&name.digest))
        {
            self.missing(name, Status::Unavailable)?;
        } else if let Some(&data) = self.objects.get(&name.digest) {
            meter.debit(Resource::Decoded, data.len() as u64)?;
            if data.len() as u64 != name.length || meter.unit(data)? != name.digest {
                self.status = Status::Invalid;
            } else {
                return Ok(Some(data));
            }
        } else if self.read.is_none() {
            match self.release.assets.bytes(name, meter) {
                Ok(bytes) => return Ok(Some(bytes)),
                Err(Error::Incomplete) => self.missing(name, Status::Incomplete)?,
                Err(error) => return Err(error),
            }
        } else {
            self.missing(name, Status::Incomplete)?;
        }
        Ok(None)
    }

    fn predecessor(
        &mut self,
        subject: &Subject,
        name: ValueName,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        if name.length > RECORD {
            return Err(Error::Capacity {
                resource: Resource::Decoded,
                requested: name.length,
            });
        }
        let Some(manifest) = self.object(name, meter)? else {
            return Ok(());
        };
        let release = self.release;
        meter.debit(Resource::Work, name.length)?;
        let mut f = Fields::new(manifest);
        f.record(12)?;
        if f.text()? != "gts2 frozen state"
            || f.uint()? != 1
            || *f.fixed_bytes::<32>()? != subject.release
            || pin(&mut f)? != subject.definition
            || *f.fixed_bytes::<32>()? != subject.instance
            || f.uint()? != subject.epoch
            || pin(&mut f)? != release.definition.schema
            || pin(&mut f)? != release.definition.layout
            || f.uint()?.checked_add(1) != Some(subject.generation)
        {
            return Err(Error::Invalid);
        }
        let image = pin(&mut f)?;
        if image.length != release.definition.initial.length
            || (subject.generation == 1 && image != release.definition.initial)
        {
            return Err(Error::Invalid);
        }
        let state = f.option(|f| {
            f.record(2)?;
            f.fixed_uint(3, crate::v2::MalformedReason::UnregisteredValue)?;
            Ok(*f.fixed_bytes()?)
        })?;
        let projection = f.option(|f| f.fixed_bytes().copied())?;
        f.finish()?;
        if state.is_none() && projection.is_some() {
            return Err(Error::Invalid);
        }
        let pins = state.map(|id| (id, projection));
        let (canonical, actual) =
            release.manifest_for(subject.generation - 1, image.digest, pins, meter)?;
        if actual != name || canonical.0 != manifest {
            return Err(Error::Invalid);
        }
        if let Some(data) = self.object(image, meter)? {
            release.fields.open(data, &release.assets, meter)?;
            if let Some(read) = self.read {
                let offset = read
                    .view
                    .placement(release, read.graph, image, name, meter)?;
                if let Some((id, digest)) = pins {
                    let binding = match digest {
                        None => super::Graph::State(id),
                        Some(_) => read.check.previous_graph.ok_or(Error::Incomplete)?,
                    };
                    if binding.pins() != (id, digest) {
                        return Err(Error::Mismatch);
                    }
                    let mut missing = false;
                    let status = binding.check(read, image, offset, &mut missing, meter)?;
                    self.status = self.status.combine(status);
                    if missing {
                        self.missing(image, status)?;
                    }
                }
            } else if pins.is_some() {
                // Issuance with only raw P4 objects has no admitted P3
                // history or independent projection grant.
                return Err(Error::Incomplete);
            }
        }
        Ok(())
    }

    fn scope(
        &mut self,
        subject: &Subject,
        scope: &Scope<'_>,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        if scope.evidence.len() > 1024 {
            return Err(Error::Capacity {
                resource: Resource::References,
                requested: scope.evidence.len() as u64,
            });
        }
        if self.hidden(scope.policy) {
            self.missing(scope.policy, Status::Opaque)?;
        } else {
            match self.release.assets.bytes(scope.policy, meter) {
                Ok(_) => {}
                Err(Error::Incomplete) => self.missing(scope.policy, Status::Incomplete)?,
                Err(e) => return Err(e),
            }
        }
        for &name in &scope.evidence {
            self.object(name, meter)?;
        }
        let Some(run) = scope.execution else {
            return Ok(());
        };
        let inputs = self.object(run.inputs, meter)?;
        let observed = self.object(run.observations, meter)?;
        if let Some(step) = &scope.transition {
            if step.image != subject.image {
                self.status = Status::Invalid;
            }
            self.predecessor(subject, step.previous, meter)?;
        }
        if self.hidden(run.code) {
            self.missing(run.code, Status::Opaque)?;
            return Ok(());
        }
        let op = self.release.inspect_operation(run.operation, meter)?;
        if op.descriptor != run.descriptor || op.code != run.code || op.runtime != run.runtime {
            return Err(Error::Mismatch);
        }
        if !op.code_available {
            self.missing(run.code, Status::Incomplete)?;
        }
        if op.abi != 1 || !matches!(op.runtime, "lua-5.4" | "wasm-core-1") {
            self.status = self.status.combine(Status::Unsupported);
        }
        if let Some(data) = inputs {
            arguments(data, Some(&op.inputs), meter)?;
        }
        if let Some(data) = observed {
            arguments(data, None, meter)?;
        }
        if let Some(step) = &scope.transition {
            meter.debit(Resource::Work, op.imports.len() as u64)?;
            if !step.intents.is_empty() && !op.imports.contains(&"effect") {
                return Err(Error::Mismatch);
            }
            meter.debit(
                Resource::Work,
                (step.intents.len() as u64)
                    .checked_mul(op.effects.len() as u64)
                    .ok_or(Error::Overflow)?,
            )?;
            for (label, _) in &step.intents {
                if !op.effects.contains(label) {
                    return Err(Error::Mismatch);
                }
            }
        }
        Ok(())
    }
}

impl Release<'_> {
    pub(super) fn check_dependencies(
        &self,
        objects: &Objects<'_>,
        subject: &Subject,
        scope: &Scope<'_>,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        let mut dependencies = Dependencies {
            release: self,
            objects,
            read: None,
            missing: Vec::new(),
            status: Status::Verified,
        };
        dependencies.scope(subject, scope, meter)?;
        match dependencies.status {
            Status::Verified => Ok(()),
            Status::Incomplete => Err(Error::Incomplete),
            Status::Unsupported => Err(Error::Unsupported),
            _ => Err(Error::Invalid),
        }
    }
}

// A bad value invalidates this judgment. Exhaustion and operational
// errors stop the whole verification, including earlier positive rows.
fn classify(error: Error) -> Result<Status, Error> {
    use purrdf_model::layout::AccessError;
    match error {
        Error::Invalid
        | Error::Mismatch
        | Error::Wire(_)
        | Error::Access(
            AccessError::Noncanonical { .. }
            | AccessError::InvalidStored { .. }
            | AccessError::ImageSize { .. }
            | AccessError::InvalidEnum { .. }
            | AccessError::BadReference { .. },
        ) => Ok(Status::Invalid),
        Error::Incomplete => Ok(Status::Incomplete),
        Error::Opaque => Ok(Status::Opaque),
        Error::Unsupported => Ok(Status::Unsupported),
        error => Err(error),
    }
}

impl<'a> Required<'a> {
    fn blocked(&self, name: ValueName) -> Option<Status> {
        if self.graph.references.visible.hides_blob(&name.digest) {
            Some(Status::Opaque)
        } else if self.view.unavailable.contains(&name.digest) {
            Some(Status::Unavailable)
        } else if self.view.values.contains_key(&name.digest) {
            None
        } else {
            Some(Status::Incomplete)
        }
    }

    pub(super) fn image(
        &self,
        meter: &mut Meter,
    ) -> Result<(Status, Option<super::Image<'a>>), Error> {
        let subject = &self.check.subject;
        if !subject.admitted(self.release) {
            return Ok((Status::Invalid, None));
        }
        let blocked = [subject.image, subject.manifest]
            .into_iter()
            .filter_map(|name| self.blocked(name))
            .reduce(Status::combine);
        if let Some(status) = blocked {
            return Ok((status, None));
        }
        match self
            .view
            .image(self.release, self.graph, subject, self.check.graph, meter)
        {
            Ok(Some(image)) => Ok((Status::Verified, Some(image))),
            Ok(None) => Ok((Status::Invalid, None)),
            Err(error) => Ok((classify(error)?, None)),
        }
    }

    pub(super) fn resolve(
        &self,
        subject: &Subject,
        requested: &Scope<'_>,
        signed: Option<&Scope<'_>>,
        meter: &mut Meter,
    ) -> Result<(Status, Vec<ValueName>), Error> {
        let mut deps = Dependencies {
            release: self.release,
            objects: &self.view.values,
            read: Some(self),
            missing: Vec::new(),
            status: self.projection,
        };
        for name in [subject.image, subject.manifest] {
            if let Some(status) = self.blocked(name) {
                deps.missing(name, status)?;
            }
        }
        if self.missing_binding {
            deps.missing(subject.image, self.projection)?;
        }
        for scope in [Some(requested), signed.filter(|s| *s != requested)]
            .into_iter()
            .flatten()
        {
            if let Err(error) = deps.scope(subject, scope, meter) {
                deps.status = deps.status.combine(classify(error)?);
            }
        }
        let n = deps.missing.len() as u64;
        meter.debit(
            Resource::Work,
            n * u64::from(n.next_power_of_two().ilog2() + 1),
        )?;
        deps.missing
            .sort_unstable_by_key(|name| (name.digest, name.length));
        deps.missing.dedup();
        Ok((deps.status, deps.missing))
    }
}
