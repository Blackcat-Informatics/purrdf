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

        array(sink, 10)?;
        for value in [
            self.read.payload.stored_bytes_per_frame,
            self.read.payload.decoded_bytes_per_frame,
            self.labelling.work.get(),
            self.labelling.lines_per_fold,
            self.read.payload.decoded_bytes_per_read,
            self.read.items,
            self.read.rebuilt_bytes,
            self.read.formed_bytes,
            self.labelling.bytes_per_read,
            1, // Whole access.
        ] {
            uint(sink, value)?;
        }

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
