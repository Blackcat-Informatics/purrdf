// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::{ReadCapacity, ReadLabellingLimits, ReadWork, SignatureInputs};
use crate::v2::{
    Profile, ProfileCapability, REGISTRY_VERSION, WHOLE_PROFILE_CAPABILITIES, forward,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::v2) enum ReaderClaim {
    /// Generation 2 with no application profiles.
    Core,
    /// Both generations with no generation 2 application profiles.
    CoreWithDispatch,
    /// Both generations and the complete check set for one generation 2 profile.
    Single(Profile),
    /// Generation 2 with exactly one complete profile.
    SecondProfile(Profile),
    SecondOnly,
    #[default]
    FirstAndSecond,
}

impl ReaderClaim {
    pub(in crate::v2) const fn reads_first(self) -> bool {
        matches!(
            self,
            Self::CoreWithDispatch | Self::FirstAndSecond | Self::Single(_)
        )
    }

    pub(in crate::v2) const fn checks_profiles(self) -> bool {
        matches!(self, Self::SecondOnly | Self::FirstAndSecond)
    }

    pub(super) fn whole_profiles(self) -> &'static [ProfileCapability] {
        if let Self::Single(profile) | Self::SecondProfile(profile) = self {
            // Each typed profile has exactly one advertised whole-read capability.
            std::slice::from_ref(
                WHOLE_PROFILE_CAPABILITIES
                    .iter()
                    .find(|entry| entry.profile == profile)
                    .expect("each profile has a whole-read capability"),
            )
        } else if self.checks_profiles() {
            WHOLE_PROFILE_CAPABILITIES
        } else {
            &[]
        }
    }
}

/// The first six fields of a P7 read result.
#[derive(Clone, Copy, Debug)]
pub(in crate::v2) struct ReportHeader<'keys> {
    pub(in crate::v2) readers: ReaderClaim,
    pub(in crate::v2) read: ReadCapacity,
    pub(in crate::v2) marks: Option<crate::v2::MarkLimits>,
    pub(in crate::v2) labelling: ReadLabellingLimits,
    /// The credits of the work budget when the read begins, before its key
    /// input schedule: for a nested read, what the reads before it left.
    pub(in crate::v2) work: ReadWork,
    pub(in crate::v2) signatures: &'keys SignatureInputs<'keys>,
}

impl ReportHeader<'_> {
    pub(super) fn write<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        self.write_for(sink, ReportAccess::Whole, self.readers.whole_profiles())
    }

    pub(in crate::v2) fn write_forward<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        let profiles = if self.readers.checks_profiles() {
            forward::PROFILE_CAPABILITIES
        } else {
            &[]
        };
        self.write_for(sink, ReportAccess::Forward, profiles)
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
        uint(sink, if self.readers.reads_first() { 2 } else { 1 })?;
        uint(sink, REGISTRY_VERSION)?;
        array(sink, profiles.len() as u64)?;
        for capability in profiles {
            array(sink, 2)?;
            uint(sink, capability.profile as u64)?;
            uint(sink, u64::from(capability.checks))?;
        }

        write_capacity(sink, self.read, self.labelling, self.work, access)?;

        crate::v2::fields::write_option(sink, self.marks, |sink, limit| {
            array(sink, 8)?;
            for value in [
                limit.payload.stored_bytes_per_frame,
                limit.payload.decoded_bytes_per_frame,
                limit.labelling_units,
                limit.labelled_lines,
                limit.payload.decoded_bytes_per_read,
                limit.rebuilt_bytes,
                limit.formed_bytes,
                limit.labelled_bytes,
            ] {
                uint(sink, value)?;
            }
            Ok::<(), io::Error>(())
        })?;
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

/// Write the P7 `capacity` record. An L1 walk limit belongs to the
/// mark input. This record carries the separate work credit.
pub(in crate::v2) fn write_capacity<W: Write + ?Sized>(
    sink: &mut W,
    read: ReadCapacity,
    labelling: ReadLabellingLimits,
    work: ReadWork,
    access: ReportAccess,
) -> io::Result<()> {
    head::write_head(sink, 4, 11)?;
    for value in [
        read.payload.stored_bytes_per_frame,
        read.payload.decoded_bytes_per_frame,
        work.labelling_units,
        work.cryptographic_units,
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
