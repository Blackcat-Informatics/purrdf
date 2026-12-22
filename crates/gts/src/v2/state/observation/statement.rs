// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 §7 validation records. The statement, the request and the signer
//! grant each own their scope. None supplies a default for either of the others.

use super::super::{
    Digest, Error, Meter, Release, Resource, ValueName,
    definition::{RECORD, pin, write_pin},
    protection::Plain,
};
use crate::v2::{
    fields::{Fields, write_option, write_uint},
    rdf::LiteralValue,
    working::{IRI_LIMIT, LABEL_LIMIT, bounded_text, label},
    writer::write_value,
};
use purrdf_lex::cbor::head::{self, write_bytes, write_text};
use std::io::{self, Write};

pub(super) const RECORD_TAG: &str = "gts2 validation";

/// A contiguous set of elements of one released field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldRange {
    /// Positive field identifier.
    pub field: u64,
    /// First included index.
    pub first: u64,
    /// Positive element count.
    pub count: u64,
}

impl FieldRange {
    pub(in crate::v2::state) fn last(self) -> Result<u64, Error> {
        self.first
            .checked_add(self.count.checked_sub(1).ok_or(Error::Invalid)?)
            .ok_or(Error::Overflow)
    }
}

/// Execution evidence admitted independently from the validation statement.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Execution<'a> {
    /// Operation IRI in the selected release.
    pub operation: &'a str,
    /// Exact executable frame identifier.
    pub descriptor: Digest,
    /// Compiled or interpreted program bytes.
    pub code: ValueName,
    /// P1 list of the admitted input byte strings.
    pub inputs: ValueName,
    /// P1 list of the admitted observation byte strings.
    pub observations: ValueName,
    /// Runtime revision.
    pub runtime: &'a str,
    /// Execution meter revision.
    pub meter: &'a str,
}
purrdf_hash::debug_non_exhaustive!(['a] Execution<'a> {});

/// The step from an admitted preceding image to the observed image.
/// An intent asserts no external delivery.
#[derive(PartialEq, Eq)]
pub struct Transition<'a> {
    /// Pin of the preceding generation's manifest.
    pub previous: ValueName,
    /// Invocation identifier.
    pub invocation: Digest,
    /// Authenticated principal.
    pub actor: Digest,
    /// Resulting logical image.
    pub image: ValueName,
    /// Admitted effect labels and bytes in dispatch order.
    pub intents: Vec<(&'a str, &'a [u8])>,
}
purrdf_hash::debug_non_exhaustive!(['a] Transition<'a> {});

/// Subject details for checking or issuing one statement. Keep the
/// requested scope separate from the independent policy grant.
#[derive(PartialEq, Eq)]
pub struct Scope<'a> {
    /// Ordered, disjoint grants for the exact elements checked.
    pub fields: Vec<FieldRange>,
    /// Optional predicate IRI.
    pub predicate: Option<&'a str>,
    /// Requested use and intended audience. Absent only when inspecting
    /// a statement without a signed scope.
    pub use_for: Option<(&'a str, Digest)>,
    /// Pinned policy asset of the admitted release.
    pub policy: ValueName,
    /// Policy version.
    pub version: &'a str,
    /// Required assets sorted by their P1 pin encodings.
    pub evidence: Vec<ValueName>,
    /// Required whenever the judgment depends on a program.
    pub execution: Option<Execution<'a>>,
    /// If present, the execution also claims a state transition.
    pub transition: Option<Transition<'a>>,
}
purrdf_hash::debug_non_exhaustive!(['a] Scope<'a> {});

/// Claimed time in UTC, separate from the trusted clock and timestamp token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instant {
    /// Signed whole seconds since the Unix epoch.
    pub seconds: i64,
    /// Additional nanoseconds, strictly below one billion.
    pub nanos: u32,
}

/// Signed outcome independent of signature, scope and currency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The policy condition held.
    Pass,
    /// The policy condition failed.
    Fail,
    /// The signer did not establish the condition's truth.
    Indeterminate,
}

/// A single assertion over a frozen manifest.
pub struct Statement<'a> {
    /// Pin of the preceding manifest blob.
    pub subject: ValueName,
    /// Exact scope of the signer.
    pub scope: Scope<'a>,
    /// Signed result.
    pub outcome: Outcome,
    /// P6 key identifier.
    pub signer: Digest,
    /// Signer role.
    pub role: &'a str,
    /// Claimed instant.
    pub claimed: Instant,
}
purrdf_hash::debug_non_exhaustive!(['a] Statement<'a> {});

fn charge(meter: &mut Meter, resource: Resource, used: u64, count: u64) -> Result<u64, Error> {
    let requested = used.checked_add(count).ok_or(Error::Overflow)?;
    if requested > 1024 {
        return Err(Error::Capacity {
            resource,
            requested,
        });
    }
    meter.debit(resource, count)?;
    Ok(requested)
}

fn list<T>(count: u64) -> Result<Vec<T>, Error> {
    let mut items = Vec::new();
    items.try_reserve_exact(usize::try_from(count).map_err(|_| Error::Overflow)?)?;
    Ok(items)
}

fn text(value: &str, max: usize) -> Result<(), Error> {
    if value.is_empty() || value.len() > max {
        return Err(Error::Invalid);
    }
    Ok(())
}

impl Scope<'_> {
    pub(super) fn admits_invocation(&self, audience: Option<Digest>) -> bool {
        self.execution.is_none() || self.use_for.is_some_and(|(_, id)| Some(id) == audience)
    }

    pub(super) fn validate(&self, release: &Release<'_>) -> Result<(), Error> {
        let mut previous = (0, 0);
        if self.fields.is_empty() {
            return Err(Error::Invalid);
        }
        for field in &self.fields {
            if field.count == 0 || field.field == 0 || (field.field, field.first) < previous {
                return Err(Error::Invalid);
            }
            let last = field.last()?;
            release.fields.access(field.field, last)?;
            previous = (field.field, last.checked_add(1).ok_or(Error::Overflow)?);
        }
        // Algorithm and digest widths are constant. P1 encodes each
        // unsigned length in shortest form, preserving numeric order.
        if self
            .evidence
            .windows(2)
            .any(|pair| (pair[0].digest, pair[0].length) >= (pair[1].digest, pair[1].length))
        {
            return Err(Error::Invalid);
        }
        if let Some(predicate) = self.predicate {
            text(predicate, IRI_LIMIT)?;
        }
        if let Some((purpose, _)) = self.use_for {
            text(purpose, LABEL_LIMIT)?;
        }
        text(self.version, LABEL_LIMIT)?;
        if let Some(execution) = self.execution {
            text(execution.operation, IRI_LIMIT)?;
            text(execution.runtime, LABEL_LIMIT)?;
            text(execution.meter, LABEL_LIMIT)?;
        }
        if let Some(step) = &self.transition {
            if self.execution.is_none() || step.invocation == [0; 32] {
                return Err(Error::Invalid);
            }
            for (effect, data) in &step.intents {
                text(effect, LABEL_LIMIT)?;
                if data.len() > 65536 {
                    return Err(Error::Invalid);
                }
            }
        }
        Ok(())
    }
}

impl<'a> Statement<'a> {
    pub(super) fn read(
        bytes: &'a [u8],
        release: &Release<'_>,
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        if bytes.len() as u64 > RECORD {
            return Err(Error::Capacity {
                resource: Resource::Decoded,
                requested: bytes.len() as u64,
            });
        }
        meter.debit(Resource::Decoded, bytes.len() as u64)?;
        meter.debit(Resource::Work, bytes.len() as u64)?;
        let mut f = Fields::new(bytes);
        let len = f.array()?;
        if f.text()? != RECORD_TAG {
            return Err(Error::Invalid);
        }
        let scoped = match f.uint()? {
            1 if len == 14 => false,
            2 if len == 16 => true,
            1 | 2 => return Err(Error::Invalid),
            _ => return Err(Error::Unsupported),
        };
        // The subject and the policy are mandatory in both revisions.
        let mut pins = charge(meter, Resource::References, 0, 2)?;
        let subject = pin(&mut f)?;
        let count = charge(meter, Resource::Fields, 0, f.array()?)?;
        let mut fields = list(count)?;
        for _ in 0..count {
            f.record(3)?;
            fields.push(FieldRange {
                field: f.uint()?,
                first: f.uint()?,
                count: f.uint()?,
            });
        }
        let predicate = f.option(|f| bounded_text(f, IRI_LIMIT))?;
        let use_for = if scoped {
            Some((label(&mut f)?, *f.fixed_bytes()?))
        } else {
            None
        };
        let policy = pin(&mut f)?;
        let version = label(&mut f)?;
        let outcome = match label(&mut f)? {
            "pass" => Outcome::Pass,
            "fail" => Outcome::Fail,
            "indeterminate" => Outcome::Indeterminate,
            _ => return Err(Error::Invalid),
        };
        let signer = *f.fixed_bytes()?;
        let role = label(&mut f)?;
        f.record(3)?;
        if f.uint()? != 4 {
            return Err(Error::Invalid);
        }
        let (seconds, nanos) = crate::v2::terms::time_parts(&mut f)?;
        let claimed = Instant { seconds, nanos };
        let n = f.array()?;
        pins = charge(meter, Resource::References, pins, n)?;
        let mut evidence = list(n)?;
        for _ in 0..n {
            evidence.push(pin(&mut f)?);
        }
        let execution = if f.present()? {
            pins = charge(meter, Resource::References, pins, 3)?;
            f.record(7)?;
            Some(Execution {
                operation: bounded_text(&mut f, IRI_LIMIT)?,
                descriptor: *f.fixed_bytes()?,
                code: pin(&mut f)?,
                inputs: pin(&mut f)?,
                observations: pin(&mut f)?,
                runtime: label(&mut f)?,
                meter: label(&mut f)?,
            })
        } else {
            None
        };
        let transition = if f.present()? {
            charge(meter, Resource::References, pins, 2)?;
            f.record(5)?;
            let previous = pin(&mut f)?;
            let invocation = *f.fixed_bytes()?;
            let actor = *f.fixed_bytes()?;
            let image = pin(&mut f)?;
            let n = f.array()?;
            // A pair head, a nonempty label and a byte string need four
            // bytes at minimum. Intent count has no descriptor ceiling.
            if n > (f.remaining().len() / 4) as u64 {
                return Err(Error::Invalid);
            }
            meter.debit(Resource::Work, n)?;
            let mut intents = list(n)?;
            for _ in 0..n {
                f.record(2)?;
                intents.push((label(&mut f)?, f.bytes()?));
            }
            Some(Transition {
                previous,
                invocation,
                actor,
                image,
                intents,
            })
        } else {
            None
        };
        f.finish()?;
        let scope = Scope {
            fields,
            predicate,
            use_for,
            policy,
            version,
            evidence,
            execution,
            transition,
        };
        scope.validate(release)?;
        Ok(Self {
            subject,
            scope,
            outcome,
            signer,
            role,
            claimed,
        })
    }
}

// Bound the complete encoding before reserving any payload memory.
// This pass only counts headers and borrows the intent payloads.
#[derive(Default)]
struct EncodedLength(u64);

impl Write for EncodedLength {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len() as u64)
            .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Statement<'_> {
    pub(super) fn encode(&self, release: &Release<'_>, meter: &mut Meter) -> Result<Plain, Error> {
        let scope = &self.scope;
        let Some((purpose, audience)) = &scope.use_for else {
            return Err(Error::Invalid);
        };
        charge(meter, Resource::Fields, 0, scope.fields.len() as u64)?;
        let fixed = 2
            + 3 * u64::from(scope.execution.is_some())
            + 2 * u64::from(scope.transition.is_some());
        let pins = fixed
            .checked_add(scope.evidence.len() as u64)
            .ok_or(Error::Overflow)?;
        charge(meter, Resource::References, 0, pins)?;
        if let Some(step) = &scope.transition {
            meter.debit(Resource::Work, step.intents.len() as u64)?;
        }
        scope.validate(release)?;
        text(self.role, LABEL_LIMIT)?;
        let (seconds, nanos) = (self.claimed.seconds, self.claimed.nanos);
        crate::v2::terms::check_time(seconds, nanos)?;
        let mut length = EncodedLength::default();
        self.write(&mut length, purpose, audience)?;
        if length.0 > RECORD {
            return Err(Error::Capacity {
                resource: Resource::Decoded,
                requested: length.0,
            });
        }
        meter.debit(Resource::Work, length.0)?;
        let mut bytes = Plain(Vec::new());
        bytes
            .0
            .try_reserve_exact(usize::try_from(length.0).map_err(|_| Error::Overflow)?)?;
        self.write(&mut bytes.0, purpose, audience)?;
        Ok(bytes)
    }

    fn write(&self, out: &mut impl Write, purpose: &str, audience: &Digest) -> io::Result<()> {
        let scope = &self.scope;
        head::write_head(out, head::ARRAY, 16)?;
        write_text(out, RECORD_TAG)?;
        write_uint(out, 2)?;
        write_pin(out, self.subject)?;
        head::write_head(out, head::ARRAY, scope.fields.len() as u64)?;
        for span in &scope.fields {
            head::write_head(out, head::ARRAY, 3)?;
            write_uint(out, span.field)?;
            write_uint(out, span.first)?;
            write_uint(out, span.count)?;
        }
        write_option::<_, _, io::Error>(out, scope.predicate, write_text)?;
        write_text(out, purpose)?;
        write_bytes(out, audience)?;
        write_pin(out, scope.policy)?;
        write_text(out, scope.version)?;
        write_text(
            out,
            match self.outcome {
                Outcome::Pass => "pass",
                Outcome::Fail => "fail",
                Outcome::Indeterminate => "indeterminate",
            },
        )?;
        write_bytes(out, &self.signer)?;
        write_text(out, self.role)?;
        write_value(
            out,
            &LiteralValue::Time(self.claimed.seconds, self.claimed.nanos),
        )?;
        head::write_head(out, head::ARRAY, scope.evidence.len() as u64)?;
        for name in &scope.evidence {
            write_pin(out, *name)?;
        }
        write_option::<_, _, io::Error>(out, scope.execution.as_ref(), |out, run| {
            head::write_head(out, head::ARRAY, 7)?;
            write_text(out, run.operation)?;
            write_bytes(out, &run.descriptor)?;
            for name in [run.code, run.inputs, run.observations] {
                write_pin(out, name)?;
            }
            write_text(out, run.runtime)?;
            write_text(out, run.meter)
        })?;
        write_option(out, scope.transition.as_ref(), |out, step| {
            head::write_head(out, head::ARRAY, 5)?;
            write_pin(out, step.previous)?;
            write_bytes(out, &step.invocation)?;
            write_bytes(out, &step.actor)?;
            write_pin(out, step.image)?;
            head::write_head(out, head::ARRAY, step.intents.len() as u64)?;
            for (effect, data) in &step.intents {
                head::write_head(out, head::ARRAY, 2)?;
                write_text(out, effect)?;
                write_bytes(out, data)?;
            }
            Ok(())
        })
    }
}
