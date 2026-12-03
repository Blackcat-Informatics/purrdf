// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::{ReadCapacity, ReadLabellingLimits, SignatureInputs};
use crate::v2::{REGISTRY_VERSION, WHOLE_PROFILE_CAPABILITIES};

/// The first six fields of a P7 whole-read result.
#[derive(Clone, Copy, Debug)]
pub(super) struct ReportHeader<'keys> {
    pub(super) read: ReadCapacity,
    pub(super) labelling: ReadLabellingLimits,
    pub(super) signatures: &'keys SignatureInputs<'keys>,
}

impl ReportHeader<'_> {
    pub(super) fn write<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        let uint = |sink: &mut W, value| head::write_head(sink, 0, value);
        let array = |sink: &mut W, length| head::write_head(sink, 4, length);
        array(sink, 7)?;
        uint(sink, 2)?; // This reader implements both generations.
        uint(sink, REGISTRY_VERSION)?;
        array(sink, WHOLE_PROFILE_CAPABILITIES.len() as u64)?;
        for capability in WHOLE_PROFILE_CAPABILITIES {
            array(sink, 2)?;
            uint(sink, capability.profile as u64)?;
            uint(sink, u64::from(capability.checks))?;
        }

        write_capacity(sink, self.read, self.labelling, ReportAccess::Whole)?;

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
