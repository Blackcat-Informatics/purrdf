// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Freeze an independently witnessed generation as two ordered P4 objects.
//! No slot, generation header, secret or protection overhead enters the image.

use super::{
    Authority, Digest, EpochKey, Error, Head, Meter, Release, Resource, Storage, ValueName,
    definition::write_pin, protection::Plain, storage::Locked,
};
use crate::v2::{
    fields::{write_option, write_uint},
    writer::Buffer,
};
use purrdf_lex::cbor::head;

/// A full-image export grant request. Verify both identities and the exact
/// independent head under the storage fence before releasing any bytes.
#[derive(Debug, Clone, Copy)]
pub struct Export {
    /// Authenticated principal.
    pub actor: Digest,
    /// Destination authorized to receive the entire image and manifest.
    pub audience: Digest,
    /// Exact independently held current head.
    pub expected: Head,
}

/// The image and unsigned manifest of a witnessed generation. Retain them
/// together. The holder must protect both under the authorized audience.
pub struct Frozen {
    pub(super) restored: bool,
    head: Head,
    image: Plain,
    manifest: Plain,
    pin: ValueName,
}

impl std::fmt::Debug for Frozen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frozen").finish_non_exhaustive()
    }
}

impl Frozen {
    /// The verified head used for this export.
    #[must_use]
    pub const fn head(&self) -> Head {
        self.head
    }

    /// Immutable P4 objects in publication order. Publish the image first
    /// and then its manifest, after the named release commit.
    #[must_use]
    pub fn objects(&self) -> [(ValueName, &[u8]); 2] {
        [
            (
                ValueName {
                    digest: self.head.image,
                    length: self.image.0.len() as u64,
                },
                &self.image.0,
            ),
            (self.pin, &self.manifest.0),
        ]
    }
}

/// The P4 name and length of every byte in one locked or immutable
/// representation, including inactive and torn slots. Use the digest as
/// a strong validator only for ranges served from this exact snapshot.
///
/// # Errors
/// Returns the first exhausted input or hash limit.
pub fn representation_pin(snapshot: &[u8], meter: &mut Meter) -> Result<ValueName, Error> {
    let length = snapshot.len() as u64;
    meter.debit(Resource::Input, length)?;
    Ok(ValueName {
        digest: meter.unit(snapshot)?,
        length,
    })
}

// Four 46-byte pins, two 34-byte identifiers, two 9-byte integers
// and 24 bytes of fixed framing and absent options.
pub(super) const MANIFEST_WORK: u64 = 294;

impl Release<'_> {
    pub(super) fn manifest(
        &self,
        generation: u64,
        digest: Digest,
        meter: &mut Meter,
    ) -> Result<(Plain, ValueName), Error> {
        self.manifest_for(generation, digest, None, meter)
    }

    pub(super) fn manifest_for(
        &self,
        generation: u64,
        digest: Digest,
        graph: Option<(Digest, Option<Digest>)>,
        meter: &mut Meter,
    ) -> Result<(Plain, ValueName), Error> {
        let image = ValueName {
            digest,
            length: self.definition.initial.length,
        };
        let mut out = Buffer::default();
        let extra = graph.map_or(0, |(_, projection)| {
            36 + 34 * u64::from(projection.is_some())
        });
        meter.debit(Resource::Work, MANIFEST_WORK + extra)?;
        head::write_head(&mut out, head::ARRAY, 12)?;
        head::write_text(&mut out, "gts2 frozen state")?;
        write_uint(&mut out, 1)?;
        head::write_bytes(&mut out, &self.admission.release)?;
        write_pin(&mut out, self.admission.definition)?;
        head::write_bytes(&mut out, &self.definition.instance)?;
        write_uint(&mut out, self.definition.epoch)?;
        write_pin(&mut out, self.definition.schema)?;
        write_pin(&mut out, self.definition.layout)?;
        write_uint(&mut out, generation)?;
        write_pin(&mut out, image)?;
        write_option(&mut out, graph, |w, (state, _)| {
            crate::v2::references::write_referent(w, &crate::v2::Referent::State(state))
        })?;
        write_option(&mut out, graph.and_then(|(_, pin)| pin), |w, pin| {
            head::write_bytes(w, &pin)
        })?;
        let bytes = Plain(out.into_inner());
        let pin = ValueName {
            digest: meter.unit(&bytes.0)?,
            length: bytes.0.len() as u64,
        };
        Ok((bytes, pin))
    }

    /// Verify an independently held, immutable image and unsigned
    /// manifest after loss of access to the original working slots.
    /// Authenticate the entire expected head and authorize full disclosure
    /// independently. This verifies the generation, image and manifest.
    /// The request and decision identifier come only from the trusted head.
    /// Recheck currency separately before any migration or dependent use.
    ///
    /// # Errors
    /// Reject an unrelated release, inconsistent image, changed manifest,
    /// invalid value or exhausted limit. Never opens a private working slot.
    pub fn restore_export(
        &self,
        expected: &Head,
        image: &[u8],
        manifest: &[u8],
        meter: &mut Meter,
    ) -> Result<Frozen, Error> {
        if expected.release != self.admission.release
            || expected.definition != self.admission.definition
            || expected.instance != self.definition.instance
            || expected.epoch != self.definition.epoch
            || image.len() as u64 != self.definition.initial.length
            || manifest.len() as u64 != expected.manifest.length
        {
            return Err(Error::Mismatch);
        }
        super::decision::Decision::check_request(
            expected.generation,
            expected.image,
            expected.request,
            self.definition.initial.digest,
        )?;
        meter.debit(Resource::Input, image.len() as u64)?;
        meter.debit(Resource::Input, manifest.len() as u64)?;
        if meter.unit(image)? != expected.image {
            return Err(Error::Mismatch);
        }
        self.fields.open(image, &self.assets, meter)?;
        let (encoded, pin) = self.manifest(expected.generation, expected.image, meter)?;
        if pin != expected.manifest || encoded.0 != manifest {
            return Err(Error::Mismatch);
        }
        meter.debit(Resource::Work, image.len() as u64)?;
        Ok(Frozen {
            restored: true,
            head: *expected,
            image: Plain(super::copy(image)?),
            manifest: encoded,
            pin,
        })
    }

    /// Recover, flush, and independently reread a generation under the
    /// same fence. Recheck the trusted head and disclosure authority before
    /// returning the immutable image and manifest. Supports both slot formats.
    ///
    /// # Errors
    /// Refuse an ungranted or displaced export. A failed durability barrier,
    /// lost fence or unproved reread leaves the outcome indeterminate.
    pub fn freeze(
        &self,
        host: &mut dyn Storage,
        export: &Export,
        mut key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Frozen, super::Failure> {
        use super::Failure::{Indeterminate, Refused};
        if export.expected.release != self.admission.release
            || export.expected.definition != self.admission.definition
        {
            return Err(Refused(Error::Mismatch));
        }
        let authority = Authority::Freeze(export);
        let pin = host.check(authority).map_err(Refused)?;
        let mut locked = Locked {
            proof: None,
            host,
            maximum: self.maximum,
            pin,
            authority,
        };
        {
            let before = locked.read(meter).map_err(Refused)?;
            let first = self
                .read_accessed(&before.0, key.as_deref_mut(), false, meter)
                .map_err(Refused)?;
            if first.head != export.expected {
                return Err(Refused(Error::Mismatch));
            }
            locked.host.current(&first.head).map_err(Refused)?;
        }
        locked.flush().map_err(Indeterminate)?;
        let file = locked.read(meter).map_err(Indeterminate)?;
        let selected = self
            .read_accessed(&file.0, key, false, meter)
            .map_err(Indeterminate)?;
        if selected.head != export.expected {
            return Err(Indeterminate(Error::Unproven));
        }
        locked.check().map_err(Indeterminate)?;
        locked.host.current(&selected.head).map_err(Refused)?;
        Ok(Frozen {
            restored: false,
            head: selected.head,
            image: selected.image.into_bytes(),
            manifest: selected.manifest,
            pin: selected.head.manifest,
        })
    }
}
