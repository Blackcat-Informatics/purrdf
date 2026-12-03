// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::{ReadCapacity, ReadLabellingLimits, SignatureInputs};
use crate::v2::{ProfileCapability, REGISTRY_VERSION, WHOLE_PROFILE_CAPABILITIES, forward};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::v2) enum ReaderClaim {
    SecondOnly = 1,
    #[default]
    FirstAndSecond = 2,
}

/// The first six fields of a P7 read result.
#[derive(Clone, Copy, Debug)]
pub(in crate::v2) struct ReportHeader<'keys> {
    pub(in crate::v2) readers: ReaderClaim,
    pub(in crate::v2) read: ReadCapacity,
    pub(in crate::v2) labelling: ReadLabellingLimits,
    pub(in crate::v2) signatures: &'keys SignatureInputs<'keys>,
}

impl ReportHeader<'_> {
    pub(super) fn write<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        self.write_for(sink, ReportAccess::Whole, WHOLE_PROFILE_CAPABILITIES)
    }

    pub(in crate::v2) fn write_forward<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        self.write_for(sink, ReportAccess::Forward, forward::PROFILE_CAPABILITIES)
    }

    fn write_for<W: Write + ?Sized>(
        self,
        sink: &mut W,
        access: ReportAccess,
        profiles: &[ProfileCapability],
    ) -> io::Result<()> {
        let uint = |sink: &mut W, value| head::write_head(sink, 0, value);
        let array = |sink: &mut W, length| head::write_head(sink, 4, length);
        array(sink, 7)?;
        uint(sink, self.readers as u64)?;
        uint(sink, REGISTRY_VERSION)?;
        array(sink, profiles.len() as u64)?;
        for capability in profiles {
            array(sink, 2)?;
            uint(sink, capability.profile as u64)?;
            uint(sink, u64::from(capability.checks))?;
        }

        write_capacity(sink, self.read, self.labelling, access)?;

        sink.write_all(&[0x81, 1])?; // This entry point honors no marks.
        array(sink, 2)?;
        let trusted = self.signatures.trusted_keys();
        array(sink, trusted.len() as u64)?;
        for key_id in trusted {
            head::write_bytes(sink, key_id)?;
        }
        let held = self.signatures.held_keys();
        array(sink, held.len() as u64)?;
        for key in held {
            array(sink, 3)?;
            head::write_bytes(sink, &key.key_id)?;
            uint(sink, key.algorithm)?;
            head::write_bytes(sink, key.public_key)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(in crate::v2) enum ReportAccess {
    Whole = 1,
    Forward = 2,
    Sparse = 3,
}

pub(in crate::v2) fn write_capacity<W: Write + ?Sized>(
    sink: &mut W,
    read: ReadCapacity,
    labelling: ReadLabellingLimits,
    access: ReportAccess,
) -> io::Result<()> {
    head::write_head(sink, 4, 10)?;
    for value in [
        read.payload.stored_bytes_per_frame,
        read.payload.decoded_bytes_per_frame,
        labelling.work.get(),
        labelling.lines_per_fold,
        read.payload.decoded_bytes_per_read,
        read.items,
        read.rebuilt_bytes,
        read.formed_bytes,
        labelling.bytes_per_read,
        access as u64,
    ] {
        head::write_head(sink, 0, value)?;
    }
    Ok(())
}
