// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Preserve descriptor placement and effective identifiers only while
//! replaying the selected P12 release. No guest is loaded or invoked.

use super::{
    Digest, Error, Meter, Release, Resource, ValueName, copy,
    definition::{RECORD, pin},
    observation::FieldRange,
};
use crate::{
    FastMap, FastSet,
    v2::{
        Referent, ResolvedLeaf, ResolvedReferent, StateFold, Term,
        fields::{Fields, push},
        working::label,
    },
};
use std::{borrow::Cow, collections::TryReserveError};

struct Descriptor<'a> {
    identifier: Digest,
    offset: usize,
    bytes: Cow<'a, [u8]>,
}

pub(in crate::v2) fn descriptor_size(bytes: &[u8]) -> Result<u64, Error> {
    let size = bytes.len() as u64;
    if size > RECORD {
        return Err(Error::Capacity {
            resource: Resource::Decoded,
            requested: size,
        });
    }
    Ok(size)
}

impl Drop for Descriptor<'_> {
    fn drop(&mut self) {
        crate::v2::read::Plaintext::wipe_owned(&mut self.bytes);
    }
}

pub(in crate::v2) struct Operations<'a> {
    pub(super) segment: u64,
    descriptors: Vec<Descriptor<'a>>,
    offsets: Vec<usize>,
    bindings: FastMap<Vec<u8>, Option<(Referent, usize)>>,
    hidden: FastMap<Digest, FastSet<Vec<u8>>>,
}
purrdf_hash::debug_non_exhaustive!(['a] Operations<'a> {});

impl<'a> Operations<'a> {
    pub(in crate::v2) fn new(segment: u64) -> Self {
        Self {
            segment,
            descriptors: Vec::new(),
            offsets: Vec::new(),
            bindings: FastMap::default(),
            hidden: FastMap::default(),
        }
    }

    pub(in crate::v2) fn origins(&mut self) -> Option<&mut Vec<usize>> {
        (!self.descriptors.is_empty()).then_some(&mut self.offsets)
    }

    pub(in crate::v2) fn record(
        &mut self,
        segment: u64,
        offset: usize,
        identifier: Digest,
        bytes: Cow<'a, [u8]>,
    ) -> Result<(), TryReserveError> {
        if segment == self.segment {
            push(
                &mut self.descriptors,
                Descriptor {
                    identifier,
                    offset,
                    bytes,
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn resolve(
        &mut self,
        state: &StateFold<'_>,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        if self.descriptors.is_empty() {
            return Ok(());
        }
        let folded = &state.references;
        if folded.bindings.len() != self.offsets.len() {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::Work, folded.bindings.len() as u64)?;
        self.bindings.try_reserve(folded.bindings.len())?;
        for (i, (binding, offset)) in folded
            .bindings
            .iter()
            .zip(std::mem::take(&mut self.offsets))
            .enumerate()
        {
            let ResolvedLeaf::Named(id) = binding.term else {
                continue;
            };
            let Some(Term::Iri(iri)) = state.rdf.term(id) else {
                continue;
            };
            if iri.len() > crate::v2::working::IRI_LIMIT {
                continue;
            }
            let target = binding.referent;
            if folded.visible.hides_binding(i) {
                // Suppression applies to the exact pair. A hidden alias
                // for this frame does not hide its operation IRI.
                if let Referent::Frame(frame) = target {
                    meter.debit(Resource::Work, iri.len() as u64)?;
                    self.hidden.try_reserve(1)?;
                    let names = self.hidden.entry(frame).or_default();
                    names.try_reserve(1)?;
                    names.insert(copy(iri.as_bytes())?);
                }
                continue;
            }
            let valid = match folded.referents.get(&target) {
                Some(ResolvedReferent::Frame(found)) => {
                    found.segment == self.segment && found.offset < offset
                }
                Some(ResolvedReferent::Blob(name)) => !folded.visible.hides_blob(&name.digest),
                // The IRI can name the expected code even when no body
                // arrived. Inspect the declaration and check custody separately.
                Some(ResolvedReferent::Missing(crate::v2::MissingReferent::Blob)) => true,
                _ => false,
            };
            meter.debit(Resource::Work, iri.len() as u64)?;
            self.bindings
                .entry(copy(iri.as_bytes())?)
                .and_modify(|r| {
                    if r.is_some_and(|(seen, _)| seen != target) || !valid {
                        *r = None;
                    }
                })
                .or_insert_with(|| valid.then_some((target, offset)));
        }
        Ok(())
    }

    fn binding(&self, iri: &str, target: Referent) -> Result<usize, Error> {
        match self.bindings.get(iri.as_bytes()) {
            Some(Some((found, offset))) if *found == target => Ok(*offset),
            Some(_) => Err(Error::Mismatch),
            None => Err(Error::Incomplete),
        }
    }

    fn select(&self, iri: &str, meter: &mut Meter) -> Result<(Digest, Fields<'_>), Error> {
        let mut selected = None;
        meter.debit(Resource::Work, self.descriptors.len() as u64)?;
        for descriptor in &self.descriptors {
            if let Some(names) = self.hidden.get(&descriptor.identifier) {
                meter.debit(Resource::Work, iri.len() as u64)?;
                if names.contains(iri.as_bytes()) {
                    continue;
                }
            }
            let size = descriptor_size(&descriptor.bytes)?;
            meter.debit(Resource::Decoded, size)?;
            meter.debit(Resource::Work, size)?;
            let mut f = Fields::new(&descriptor.bytes);
            f.record(15)?;
            if f.text()? == iri {
                let offset = self.binding(iri, Referent::Frame(descriptor.identifier))?;
                if selected.is_some() || descriptor.offset >= offset {
                    return Err(Error::Mismatch);
                }
                selected = Some((descriptor.identifier, f));
            }
        }
        selected.ok_or(Error::Incomplete)
    }
}

/// A parameter in the release's declared transfer order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parameter<'a> {
    /// Parameter name within its list.
    pub name: &'a str,
    /// P12 integer, object or byte string type.
    pub kind: &'a str,
    /// Exact application unit.
    pub unit: &'a str,
    /// Transfer width in bytes.
    pub width: u64,
}

/// An inert executable description selected by release and operation IRI.
/// No code or permission to execute crosses this inspection boundary.
pub struct Operation<'a> {
    /// Effective frame identifier.
    pub descriptor: Digest,
    /// Declared code asset.
    pub code: ValueName,
    /// The exact named program is bound and verified in this release.
    pub code_available: bool,
    /// Entry label.
    pub entry: &'a str,
    /// Declared runtime, including runtimes unknown to this host.
    pub runtime: &'a str,
    /// ABI revision.
    pub abi: u64,
    /// Released state definition.
    pub definition: ValueName,
    /// Schema of the admitted definition.
    pub schema: ValueName,
    /// Physical layout of that schema.
    pub layout: ValueName,
    /// Ordered inputs.
    pub inputs: Vec<Parameter<'a>>,
    /// Ordered outputs.
    pub outputs: Vec<Parameter<'a>>,
    /// Declared host calls.
    pub imports: Vec<&'a str>,
    /// Requested read ranges.
    pub reads: Vec<FieldRange>,
    /// Requested write ranges.
    pub writes: Vec<FieldRange>,
    /// Declared effect labels.
    pub effects: Vec<&'a str>,
    /// Maximum instructions, memory bytes, host calls, output bytes and dirty bytes.
    pub limits: [u64; 5],
}
purrdf_hash::debug_non_exhaustive!(['a] Operation<'a> {});

// The generic frame reader validates list ceilings, order, widths and
// syntax. Materialize only the selected contract, after charging for it.
fn list<'a, T>(
    fields: &mut Fields<'a>,
    meter: &mut Meter,
    mut read: impl FnMut(&mut Fields<'a>) -> Result<T, Error>,
) -> Result<Vec<T>, Error> {
    let count = fields.array()?;
    meter.debit(Resource::Fields, count)?;
    let mut items = Vec::new();
    items.try_reserve_exact(usize::try_from(count).map_err(|_| Error::Overflow)?)?;
    for _ in 0..count {
        items.push(read(fields)?);
    }
    Ok(items)
}

fn parameter<'a>(f: &mut Fields<'a>) -> Result<Parameter<'a>, Error> {
    f.record(4)?;
    Ok(Parameter {
        name: label(f)?,
        kind: label(f)?,
        unit: label(f)?,
        width: f.uint()?,
    })
}

impl Release<'_> {
    /// Inspect a selected operation without loading its program. The caller
    /// supplies the exact operation IRI independently of the carrier.
    ///
    /// # Errors
    /// Refuse ambiguous or misplaced bindings, changed release pins, invalid
    /// field ranges and exhausted limits. An absent code asset leaves
    /// `code_available` false so the caller can still inspect the contract.
    pub fn inspect_operation(&self, iri: &str, meter: &mut Meter) -> Result<Operation<'_>, Error> {
        self.operation(iri, false, meter)
    }

    pub(super) fn operation(
        &self,
        iri: &str,
        require_code: bool,
        meter: &mut Meter,
    ) -> Result<Operation<'_>, Error> {
        if iri.is_empty() || iri.len() > crate::v2::working::IRI_LIMIT {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::References, 3)?;
        let (descriptor, mut f) = self.operations.select(iri, meter)?;
        f.record(2)?;
        let program = f.text()?;
        let code = pin(&mut f)?;
        let code_available = match self
            .operations
            .binding(program, Referent::Blob(code.digest))
            .and_then(|_| self.assets.bytes(code, meter))
        {
            Ok(_) => true,
            Err(Error::Incomplete) if !require_code => false,
            Err(e) => return Err(e),
        };
        let entry = label(&mut f)?;
        let runtime = label(&mut f)?;
        let abi = f.uint()?;
        f.record(2)?;
        let asset = f.text()?;
        let definition = pin(&mut f)?;
        let schema = pin(&mut f)?;
        let layout = pin(&mut f)?;
        self.operations
            .binding(asset, Referent::Blob(definition.digest))?;
        if definition != self.admission.definition
            || schema != self.definition.schema
            || layout != self.definition.layout
        {
            return Err(Error::Mismatch);
        }
        let inputs = list(&mut f, meter, parameter)?;
        let outputs = list(&mut f, meter, parameter)?;
        let imports = list(&mut f, meter, |f| Ok(label(f)?))?;
        let grant = |f: &mut Fields<'_>| {
            f.record(3)?;
            let range = FieldRange {
                field: f.uint()?,
                first: f.uint()?,
                count: f.uint()?,
            };
            self.fields.access(range.field, range.last()?)?;
            Ok(range)
        };
        let reads = list(&mut f, meter, grant)?;
        let writes = list(&mut f, meter, grant)?;
        let effects = list(&mut f, meter, |f| Ok(label(f)?))?;
        f.record(5)?;
        let mut limits = [0; 5];
        for item in &mut limits {
            *item = f.uint()?;
        }
        f.finish()?;
        Ok(Operation {
            descriptor,
            code,
            code_available,
            entry,
            runtime,
            abi,
            definition,
            schema,
            layout,
            inputs,
            outputs,
            imports,
            reads,
            writes,
            effects,
            limits,
        })
    }
}
