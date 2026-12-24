// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{
    ReadError, ReadFailure, ReadLimits, SignatureInputs, SourceReadFailure, WholeFileRead,
    report_header, whole_file_outcome,
};
use crate::v2::sealing::SealingInputs;

/// Read a generation 2 file without application profile checks.
///
/// Generation 1 openers yield an unsupported-generation finding. Each readable
/// segment declaring a profile reports that the profile was not checked.
/// The result carries the same declaration even when no segment opens.
///
/// # Errors
/// Returns a native failure that has no unopened-file result.
pub fn read_core_with_file_outcome<'a, 'keys>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a SealingInputs>,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    whole_file_outcome(
        bytes,
        limits,
        signatures,
        sealing,
        None,
        report_header::ReaderClaim::Core,
    )
}

/// Dispatch both generations and check only the selected generation 2 profile.
///
/// Report other declared profiles as unchecked. Use this entry point when
/// comparing readers that advertise the same single P7 capability.
///
/// # Errors
/// Returns a native failure that has no unopened-file result.
pub fn read_profile_with_dispatch<'a, 'keys>(
    bytes: &'a [u8],
    profile: crate::v2::Profile,
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a SealingInputs>,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    whole_file_outcome(
        bytes,
        limits,
        signatures,
        sealing,
        None,
        report_header::ReaderClaim::Single(profile),
    )
}

/// Read only generation 2 and check exactly one declared profile.
///
/// # Errors
/// Returns a native failure without a whole-file finding, including a work stop.
pub fn read_second_profile<'a, 'keys>(
    bytes: &'a [u8],
    profile: crate::v2::Profile,
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a SealingInputs>,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    whole_file_outcome(
        bytes,
        limits,
        signatures,
        sealing,
        None,
        report_header::ReaderClaim::SecondProfile(profile),
    )
}

/// Dispatch both file generations without checking generation 2 profiles.
///
/// Pass a first-generation input intact to its reader. Report each declared
/// generation 2 profile as unchecked. Preserve the generation and profile
/// declarations even when no segment opens.
///
/// # Errors
/// Returns a native failure that has no unopened-file result.
pub fn read_core_with_dispatch<'a, 'keys>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a SealingInputs>,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    whole_file_outcome(
        bytes,
        limits,
        signatures,
        sealing,
        None,
        report_header::ReaderClaim::CoreWithDispatch,
    )
}

/// Read a whole slice, retaining a typed file finding even when no segment opens.
///
/// Uses the same bounded dispatch, recovery and labelling as
/// [`super::read_with_inputs`], with default labelling capacities when not
/// supplied. Host failures and resource refusals without a P7 file
/// finding remain errors.
///
/// # Errors
/// Returns a native failure that has no unopened-file result.
pub fn read_with_file_outcome<'a, 'keys>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a SealingInputs>,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    whole_file_outcome(
        bytes,
        limits,
        signatures,
        sealing,
        None,
        report_header::ReaderClaim::FirstAndSecond,
    )
}

/// Read a generation 2 whole slice without dispatching to the legacy reader.
///
/// A first-generation opener produces an unsupported-generation finding whose
/// length is the first item. This reader does not inspect its remaining items.
///
/// # Errors
/// Returns a native failure that has no unopened-file result.
pub fn read_second_only_with_file_outcome<'a, 'keys>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a SealingInputs>,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    whole_file_outcome(
        bytes,
        limits,
        signatures,
        sealing,
        None,
        report_header::ReaderClaim::SecondOnly,
    )
}

/// Produce the whole generation 2 read result after an input request failed.
///
/// Supply the actual failed request and the contiguous bytes before it, not a
/// padded image or a slice treated as EOF. This generation 2 entry point never
/// dispatches an incomplete source to a generation 1 slice reader.
///
/// # Errors
/// Returns an invalid extent, a recognized generation 1 handoff, or a native
/// failure for which there is no P7 result.
pub fn read_v2_with_failed_source<'a, 'keys>(
    prefix: &'a [u8],
    failure: SourceReadFailure,
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a SealingInputs>,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    failed_source(
        prefix,
        failure,
        limits,
        signatures,
        sealing,
        report_header::ReaderClaim::FirstAndSecond,
    )
}

/// Read a failed generation 2 source with the Core claim and no profile checks.
///
/// # Errors
/// Returns an invalid extent or a failure without a P7 result. Supply the
/// contiguous prefix preceding the failed request.
pub fn read_core_with_failed_source<'a, 'keys>(
    prefix: &'a [u8],
    failure: SourceReadFailure,
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a SealingInputs>,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    failed_source(
        prefix,
        failure,
        limits,
        signatures,
        sealing,
        report_header::ReaderClaim::Core,
    )
}

fn failed_source<'a, 'keys>(
    prefix: &'a [u8],
    failure: SourceReadFailure,
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a SealingInputs>,
    readers: report_header::ReaderClaim,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    if u64::try_from(prefix.len()).ok() != Some(failure.offset)
        || failure.offset.checked_add(failure.length).is_none()
    {
        return Err(ReadError {
            offset: prefix.len(),
            failure: ReadFailure::InvalidSourceReadExtent {
                failure,
                prefix_length: prefix.len(),
            },
        });
    }
    whole_file_outcome(prefix, limits, signatures, sealing, Some(failure), readers)
}
