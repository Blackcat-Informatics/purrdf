// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! C-ABI carriers for SPARQL execution governors, receipts, and cancellation.

use std::sync::Arc;
use std::time::Duration;

use purrdf_rs::xsd::ErrorCode;
use purrdf_sparql_eval::{
    CancellationFlag, GovernorEvidence, HostStopWatch, QueryGovernors, ResourceDimension,
    StopCause, StopSignal, TrippedGovernor, WallDeadline,
};
use purrdf_validate::governors::{
    GovernorParts, GovernorPartsError, from_parts, from_update_parts,
};

use crate::error::PurrdfError;
use crate::handles::{free_handle, into_handle};
use crate::status::PurrdfStatus;

/// Bit values for [`PurrdfQueryGovernors::enabled`].
///
/// The struct stores a plain `uint32_t`, not this enum, so C may combine values safely.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurrdfGovernorFlag {
    /// Enforce `fuel`.
    Fuel = 1 << 0,
    /// Enforce `max_answers` (query only; UPDATE rejects this flag).
    MaxAnswers = 1 << 1,
    /// Enforce `max_intermediate_cells`.
    MaxIntermediateCells = 1 << 2,
    /// Enforce `max_scratch_bytes`.
    MaxScratchBytes = 1 << 3,
    /// Enforce `max_remote_requests`, which bounds host fetches: each `SERVICE` request
    /// and each fetch of a `LOAD`, the first fetch and each redirect hop, counts one. A
    /// redirect the host follows itself is part of its fetch.
    MaxRemoteRequests = 1 << 4,
    /// Enforce `deadline_millis` from the start of the call.
    DeadlineMillis = 1 << 5,
    /// Poll `cancellation`.
    Cancellation = 1 << 6,
    /// Enforce the inclusive logical depth in `max_udf_depth`.
    MaxUdfDepth = 1 << 7,
    /// Remove the default logical user-function depth ceiling.
    UnlimitedUdfDepth = 1 << 8,
}

const KNOWN_FLAGS: u32 = PurrdfGovernorFlag::Fuel as u32
    | PurrdfGovernorFlag::MaxAnswers as u32
    | PurrdfGovernorFlag::MaxIntermediateCells as u32
    | PurrdfGovernorFlag::MaxScratchBytes as u32
    | PurrdfGovernorFlag::MaxRemoteRequests as u32
    | PurrdfGovernorFlag::DeadlineMillis as u32
    | PurrdfGovernorFlag::Cancellation as u32
    | PurrdfGovernorFlag::MaxUdfDepth as u32
    | PurrdfGovernorFlag::UnlimitedUdfDepth as u32;

/// Caller-supplied governors for one C-ABI query or UPDATE call.
///
/// Set the corresponding [`PurrdfGovernorFlag`] bit in `enabled` for every field that is
/// meaningful. Zero is a valid inclusive ceiling. Unset numeric fields are ignored, and
/// every governed call still meters them at the native `METERED` ceiling so its evidence
/// is useful. Logical UDF depth defaults to 32. Enable MaxUdfDepth for an inclusive
/// finite depth or UnlimitedUdfDepth to remove it; enabling both is an error.
/// `reserved` must be zero. `cancellation`, when enabled, must remain a live
/// handle until the synchronous call returns.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PurrdfQueryGovernors {
    /// OR-ed [`PurrdfGovernorFlag`] values.
    pub enabled: u32,
    /// Reserved for ABI-compatible extension; must be zero.
    pub reserved: u32,
    /// Inclusive fuel ceiling.
    pub fuel: u64,
    /// Inclusive query-answer ceiling.
    pub max_answers: u64,
    /// Inclusive peak intermediate-cell ceiling.
    pub max_intermediate_cells: u64,
    /// Inclusive scratch-byte ceiling.
    pub max_scratch_bytes: u64,
    /// Inclusive remote-request ceiling on host fetches: each `SERVICE` request and each
    /// fetch of a `LOAD`, the first fetch and each redirect hop, counts one. A redirect
    /// the host follows itself is part of its fetch.
    pub max_remote_requests: u64,
    /// Inclusive logical depth when MaxUdfDepth is enabled.
    /// MaxUdfDepth and UnlimitedUdfDepth are mutually exclusive.
    pub max_udf_depth: u64,
    /// Relative wall-clock budget in milliseconds.
    pub deadline_millis: u64,
    /// Optional shareable cancellation handle.
    pub cancellation: *const PurrdfCancellation,
}

impl PurrdfQueryGovernors {
    const METERED: Self = Self {
        enabled: 0,
        reserved: 0,
        fuel: 0,
        max_answers: 0,
        max_intermediate_cells: 0,
        max_scratch_bytes: 0,
        max_remote_requests: 0,
        max_udf_depth: 0,
        deadline_millis: 0,
        cancellation: std::ptr::null(),
    };

    pub(crate) const fn flag(&self, flag: PurrdfGovernorFlag) -> bool {
        self.enabled & flag as u32 != 0
    }
}

/// Initialize `*out` as a metered governed call with the default UDF depth limit.
/// Other resource dimensions have no finite caller ceiling.
///
/// # Safety
/// `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_query_governors_init(out: *mut PurrdfQueryGovernors) -> i32 {
    unsafe {
        ffi_guard!(PurrdfStatus::Panic as i32, {
            if out.is_null() {
                return PurrdfStatus::NullPointer as i32;
            }
            *out = PurrdfQueryGovernors::METERED;
            PurrdfStatus::Ok as i32
        })
    }
}

/// A shareable, monotone cancellation handle. Create one per cancellation lifetime.
#[derive(Debug)]
pub struct PurrdfCancellation(CancellationFlag);

impl purrdf_core::StopSignal for PurrdfCancellation {
    fn stopped(&self) -> bool {
        self.0.is_cancelled()
    }
}

/// Allocate a fresh, uncancelled handle in `*out`.
///
/// # Safety
/// `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_cancellation_new(out: *mut *mut PurrdfCancellation) -> i32 {
    unsafe {
        ffi_guard!(PurrdfStatus::Panic as i32, {
            if out.is_null() {
                return PurrdfStatus::NullPointer as i32;
            }
            *out = into_handle(PurrdfCancellation(CancellationFlag::new()));
            PurrdfStatus::Ok as i32
        })
    }
}

/// Latch `cancellation`. Idempotent and safe to call from another thread.
///
/// # Safety
/// `cancellation` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_cancellation_cancel(
    cancellation: *const PurrdfCancellation,
) -> i32 {
    unsafe {
        ffi_guard!(PurrdfStatus::Panic as i32, {
            if cancellation.is_null() {
                return PurrdfStatus::NullPointer as i32;
            }
            (*cancellation).0.cancel();
            PurrdfStatus::Ok as i32
        })
    }
}

/// Write `1` when `cancellation` has latched, otherwise `0`.
///
/// # Safety
/// `cancellation` must be live and `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_cancellation_is_cancelled(
    cancellation: *const PurrdfCancellation,
    out: *mut u8,
) -> i32 {
    unsafe {
        ffi_guard!(PurrdfStatus::Panic as i32, {
            if cancellation.is_null() || out.is_null() {
                return PurrdfStatus::NullPointer as i32;
            }
            *out = u8::from((*cancellation).0.is_cancelled());
            PurrdfStatus::Ok as i32
        })
    }
}

/// Release a cancellation handle. No-op on null.
///
/// # Safety
/// `cancellation` must be null or a live handle not already freed. A handle referenced by
/// an active governed call must remain live until that call returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_cancellation_free(cancellation: *mut PurrdfCancellation) {
    unsafe { free_handle::<PurrdfCancellation>(cancellation) }
}

/// Stable C discriminants for governed resource dimensions.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurrdfResourceDimension {
    /// Abstract execution fuel.
    Fuel = 0,
    /// Final answer sequence units.
    AnswerRows = 1,
    /// Peak intermediate cells.
    IntermediateCells = 2,
    /// Scratch-arena bytes.
    ScratchBytes = 3,
    /// Remote requests.
    RemoteRequests = 4,
    /// UDF recursion depth.
    UdfDepth = 5,
    /// Demand-paged pages.
    Pages = 6,
    /// Demand-paged bytes.
    Bytes = 7,
    /// Evaluator workspace bytes simultaneously admitted by a native prepared `SELECT`.
    /// A trip on this dimension names it here; the fixed evidence vectors keep their
    /// eight-dimension layout and do not carry its consumption.
    LiveBytes = 8,
}

/// Stable C discriminants for the shape of a tripped governor.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurrdfGovernorTripKind {
    /// No governor tripped.
    None = 0,
    /// An observed resource ceiling was exceeded.
    Budget = 1,
    /// A cancellation or deadline fired.
    Stopped = 2,
    /// Admission rejected a plan estimate before evaluation.
    Refused = 3,
    /// A future kernel trip this ABI version cannot decode.
    Unknown = 4,
}

/// Stable C discriminants for stop causes.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurrdfStopCause {
    /// No stop signal fired.
    None = 0,
    /// Explicit cancellation.
    Cancelled = 1,
    /// Wall deadline expired.
    Deadline = 2,
}

/// A fixed projection of the kernel's eight currently named resource dimensions.
///
/// This layout remains fixed when the Rust vocabulary grows. New dimensions need
/// an additional C evidence carrier retaining the complete native receipt.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PurrdfResourceVector {
    /// Fuel units.
    pub fuel: u64,
    /// Final answer units.
    pub answer_rows: u64,
    /// Peak intermediate cells.
    pub intermediate_cells: u64,
    /// Scratch bytes.
    pub scratch_bytes: u64,
    /// Remote requests.
    pub remote_requests: u64,
    /// UDF recursion depth.
    pub udf_depth: u64,
    /// Demand-paged pages.
    pub pages: u64,
    /// Demand-paged bytes.
    pub bytes: u64,
}

impl PurrdfResourceVector {
    pub(crate) const ZERO: Self = Self {
        fuel: 0,
        answer_rows: 0,
        intermediate_cells: 0,
        scratch_bytes: 0,
        remote_requests: 0,
        udf_depth: 0,
        pages: 0,
        bytes: 0,
    };
}

/// Typed details of the governor that stopped an execution.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PurrdfGovernorTrip {
    /// [`PurrdfGovernorTripKind`] discriminant.
    pub kind: i32,
    /// [`PurrdfResourceDimension`] discriminant, or `-1` when absent or not represented
    /// by this ABI. A budget/refusal still retains its kind and counts in that case.
    pub dimension: i32,
    /// [`PurrdfStopCause`] discriminant.
    pub stop_cause: i32,
    /// Inclusive ceiling for a budget/refusal; zero otherwise.
    pub limit: u64,
    /// Observed consumption for a budget trip; zero otherwise.
    pub consumed: u64,
    /// Planner estimate for an admission refusal; zero otherwise.
    pub estimate: u64,
}

impl PurrdfGovernorTrip {
    pub(crate) const NONE: Self = Self {
        kind: PurrdfGovernorTripKind::None as i32,
        dimension: -1,
        stop_cause: PurrdfStopCause::None as i32,
        limit: 0,
        consumed: 0,
        estimate: 0,
    };
}

/// Stable C discriminants for the XPath and XQuery Functions and Operators 3.1 error
/// codes (Appendix C) a SPARQL expression can raise. Each is also the index of its
/// count in [`PurrdfGovernorEvidence::expression_errors`], so the order is the
/// kernel's own code order and is append-only.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurrdfExpressionErrorCode {
    /// `err:FOAR0001`: division by zero.
    Foar0001 = 0,
    /// `err:FOAR0002`: numeric operation overflow/underflow — a result the caller's
    /// configuration (for instance an `exact` division policy) cannot express.
    Foar0002 = 1,
    /// `err:FOCA0001`: input value too large for decimal.
    Foca0001 = 2,
    /// `err:FOCA0002`: invalid lexical value (`NaN` or an infinity cast to an exact type).
    Foca0002 = 3,
    /// `err:FOCA0003`: input value too large for integer.
    Foca0003 = 4,
    /// `err:FOCA0006`: string to be cast to decimal has too many digits of precision.
    Foca0006 = 5,
    /// `err:FORG0001`: invalid value for cast/constructor.
    Forg0001 = 6,
    /// `err:XPTY0004`: type error — an operand of the wrong type.
    Xpty0004 = 7,
}

/// The number of [`PurrdfExpressionErrorCode`] discriminants: the length of
/// [`PurrdfGovernorEvidence::expression_errors`].
pub const PURRDF_EXPRESSION_ERROR_CODE_COUNT: usize = 8;

// The carrier's array, the discriminants and the kernel's code list are one list.
const _: () = assert!(ErrorCode::ALL.len() == PURRDF_EXPRESSION_ERROR_CODE_COUNT);

/// The C discriminant of a kernel error code: its index in [`ErrorCode::ALL`].
fn expression_error_index(code: ErrorCode) -> usize {
    let discriminant = match code {
        ErrorCode::Foar0001 => PurrdfExpressionErrorCode::Foar0001,
        ErrorCode::Foar0002 => PurrdfExpressionErrorCode::Foar0002,
        ErrorCode::Foca0001 => PurrdfExpressionErrorCode::Foca0001,
        ErrorCode::Foca0002 => PurrdfExpressionErrorCode::Foca0002,
        ErrorCode::Foca0003 => PurrdfExpressionErrorCode::Foca0003,
        ErrorCode::Foca0006 => PurrdfExpressionErrorCode::Foca0006,
        ErrorCode::Forg0001 => PurrdfExpressionErrorCode::Forg0001,
        ErrorCode::Xpty0004 => PurrdfExpressionErrorCode::Xpty0004,
        // `ErrorCode` is non-exhaustive, but the assertion above pins `ErrorCode::ALL` to
        // the eight codes matched here, so a code the kernel adds fails this crate's build
        // there (its list grows) before any evaluation could report it.
        _ => unreachable!("an XPath error code missing from ErrorCode::ALL"),
    };
    discriminant as usize
}

/// One governed execution's deterministic accounting receipt projected to this ABI.
///
/// The consumed and limit vectors retain their eight fixed fields. Complete evidence
/// for a future Rust dimension needs an additive carrier owning the native receipt;
/// the projected fields cannot recover measurements that they do not represent.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PurrdfGovernorEvidence {
    /// Consumption charged per dimension.
    pub consumed: PurrdfResourceVector,
    /// Ceilings in force per dimension.
    pub limits: PurrdfResourceVector,
    /// The terminal trip, or `kind == NONE` on completion.
    pub trip: PurrdfGovernorTrip,
    /// Every XPath F&O numeric error the execution absorbed into an unbound value (an
    /// expression error is not a query error, SPARQL 1.1 §17.2), counted per code and
    /// indexed by [`PurrdfExpressionErrorCode`]: `expression_errors[0]` counts
    /// `err:FOAR0001` (`1 / 0`), `[1]` `err:FOAR0002`, `[2]` `err:FOCA0001`, `[3]`
    /// `err:FOCA0002`, `[4]` `err:FOCA0003`, `[5]` `err:FOCA0006`, `[6]` `err:FORG0001`
    /// and `[7]` `err:XPTY0004`. All zero for an execution that raised none.
    pub expression_errors: [u64; 8],
}

impl PurrdfGovernorEvidence {
    pub(crate) const EMPTY: Self = Self {
        consumed: PurrdfResourceVector::ZERO,
        limits: PurrdfResourceVector::ZERO,
        trip: PurrdfGovernorTrip::NONE,
        expression_errors: [0; PURRDF_EXPRESSION_ERROR_CODE_COUNT],
    };
}

/// The ceilings and stop signal a validated C carrier names, before they are engaged.
///
/// # Safety
/// `config` and any enabled cancellation handle must remain live for this call.
unsafe fn decode_parts(
    config: *const PurrdfQueryGovernors,
) -> Result<(GovernorParts, Option<Arc<dyn StopSignal>>), PurrdfError> {
    unsafe {
        if config.is_null() {
            return Err(PurrdfError::new(
                PurrdfStatus::NullPointer,
                "governors is null",
            ));
        }
        let config = &*config;
        if config.reserved != 0 {
            return Err(PurrdfError::new(
                PurrdfStatus::InvalidArgument,
                "PurrdfQueryGovernors.reserved must be zero",
            ));
        }
        if config.enabled & !KNOWN_FLAGS != 0 {
            return Err(PurrdfError::new(
                PurrdfStatus::InvalidArgument,
                format!(
                    "unknown governor flag bits: 0x{:08x}",
                    config.enabled & !KNOWN_FLAGS
                ),
            ));
        }

        let mut parts = GovernorParts::new();
        parts.fuel = config.flag(PurrdfGovernorFlag::Fuel).then_some(config.fuel);
        parts.max_answers = config
            .flag(PurrdfGovernorFlag::MaxAnswers)
            .then_some(config.max_answers);
        parts.max_intermediate_cells = config
            .flag(PurrdfGovernorFlag::MaxIntermediateCells)
            .then_some(config.max_intermediate_cells);
        parts.max_scratch_bytes = config
            .flag(PurrdfGovernorFlag::MaxScratchBytes)
            .then_some(config.max_scratch_bytes);
        parts.max_remote_requests = config
            .flag(PurrdfGovernorFlag::MaxRemoteRequests)
            .then_some(config.max_remote_requests);
        parts.max_udf_depth = config
            .flag(PurrdfGovernorFlag::MaxUdfDepth)
            .then_some(config.max_udf_depth);
        parts.unlimited_udf_depth = config.flag(PurrdfGovernorFlag::UnlimitedUdfDepth);

        let cancellation = if config.flag(PurrdfGovernorFlag::Cancellation) {
            if config.cancellation.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "cancellation flag is enabled but its handle is null",
                ));
            }
            Some((*config.cancellation).0.clone())
        } else {
            None
        };
        let deadline = config
            .flag(PurrdfGovernorFlag::DeadlineMillis)
            .then(|| WallDeadline::after(Duration::from_millis(config.deadline_millis)));
        Ok((
            parts,
            HostStopWatch::new(cancellation, deadline).into_signal(),
        ))
    }
}

/// The ABI's wording of a [`GovernorPartsError`].
fn parts_error(error: GovernorPartsError) -> PurrdfError {
    let diagnostic = purrdf_validate::native_error::diagnostic("governor-parts", error, None);
    if matches!(error, GovernorPartsError::AnswerCapOnUpdate { .. })
        && diagnostic.storage_error().is_none()
    {
        PurrdfError::from_owned_diagnostic_with_message(
            PurrdfStatus::InvalidArgument,
            diagnostic,
            "max_answers is not accepted by governed UPDATE: UPDATE has no answer sequence",
        )
    } else {
        PurrdfError::from_owned_diagnostic_plain(PurrdfStatus::InvalidArgument, diagnostic)
    }
}

/// Build native governors for a query from a validated C carrier, through
/// [`purrdf_validate::governors::from_parts`]: the metered base with each enabled
/// ceiling engaged.
///
/// # Safety
/// `config` and any enabled cancellation handle must remain live for this call.
pub(crate) unsafe fn decode_governors(
    config: *const PurrdfQueryGovernors,
) -> Result<QueryGovernors, PurrdfError> {
    let (parts, stop) = unsafe { decode_parts(config) }?;
    from_parts(&parts, stop).map_err(parts_error)
}

/// Build native governors for an UPDATE, through
/// [`purrdf_validate::governors::from_update_parts`], which refuses an answer cap: an
/// UPDATE's answer sequence is empty by definition.
///
/// # Safety
/// `config` and any enabled cancellation handle must remain live for this call.
pub(crate) unsafe fn decode_update_governors(
    config: *const PurrdfQueryGovernors,
) -> Result<QueryGovernors, PurrdfError> {
    let (parts, stop) = unsafe { decode_parts(config) }?;
    from_update_parts(&parts, stop).map_err(parts_error)
}

/// Convert kernel evidence into its ABI-stable C carrier.
pub(crate) fn encode_evidence(evidence: &GovernorEvidence) -> PurrdfGovernorEvidence {
    let mut expression_errors = [0; PURRDF_EXPRESSION_ERROR_CODE_COUNT];
    for &(code, count) in evidence.expression_errors() {
        expression_errors[expression_error_index(code)] = count;
    }
    PurrdfGovernorEvidence {
        consumed: encode_vector(evidence.consumed()),
        limits: encode_vector(evidence.limits()),
        trip: encode_trip(evidence.tripped()),
        expression_errors,
    }
}

fn encode_vector(vector: purrdf_core::ResourceVector) -> PurrdfResourceVector {
    PurrdfResourceVector {
        fuel: vector.get(ResourceDimension::Fuel),
        answer_rows: vector.get(ResourceDimension::AnswerRows),
        intermediate_cells: vector.get(ResourceDimension::IntermediateCells),
        scratch_bytes: vector.get(ResourceDimension::ScratchBytes),
        remote_requests: vector.get(ResourceDimension::RemoteRequests),
        udf_depth: vector.get(ResourceDimension::UdfDepth),
        pages: vector.get(ResourceDimension::Pages),
        bytes: vector.get(ResourceDimension::Bytes),
    }
}

fn encode_dimension(dimension: ResourceDimension) -> i32 {
    match dimension {
        ResourceDimension::Fuel => PurrdfResourceDimension::Fuel as i32,
        ResourceDimension::AnswerRows => PurrdfResourceDimension::AnswerRows as i32,
        ResourceDimension::IntermediateCells => PurrdfResourceDimension::IntermediateCells as i32,
        ResourceDimension::ScratchBytes => PurrdfResourceDimension::ScratchBytes as i32,
        ResourceDimension::RemoteRequests => PurrdfResourceDimension::RemoteRequests as i32,
        ResourceDimension::UdfDepth => PurrdfResourceDimension::UdfDepth as i32,
        ResourceDimension::Pages => PurrdfResourceDimension::Pages as i32,
        ResourceDimension::Bytes => PurrdfResourceDimension::Bytes as i32,
        ResourceDimension::LiveBytes => PurrdfResourceDimension::LiveBytes as i32,
        _ => -1,
    }
}

pub(crate) fn encode_trip(tripped: Option<TrippedGovernor>) -> PurrdfGovernorTrip {
    let mut out = PurrdfGovernorTrip::NONE;
    match tripped {
        None => {}
        Some(TrippedGovernor::Budget {
            dimension,
            limit,
            consumed,
        }) => {
            out.kind = PurrdfGovernorTripKind::Budget as i32;
            out.dimension = encode_dimension(dimension);
            out.limit = limit;
            out.consumed = consumed;
        }
        Some(TrippedGovernor::Stopped { cause }) => {
            out.kind = PurrdfGovernorTripKind::Stopped as i32;
            out.stop_cause = match cause {
                StopCause::Cancelled => PurrdfStopCause::Cancelled as i32,
                StopCause::Deadline => PurrdfStopCause::Deadline as i32,
            };
        }
        Some(TrippedGovernor::Refused {
            dimension,
            limit,
            estimate,
        }) => {
            out.kind = PurrdfGovernorTripKind::Refused as i32;
            out.dimension = encode_dimension(dimension);
            out.limit = limit;
            out.estimate = estimate;
        }
        Some(_) => out.kind = PurrdfGovernorTripKind::Unknown as i32,
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializer_is_metered_without_a_finite_caller_ceiling() {
        let mut config = PurrdfQueryGovernors::METERED;
        assert_eq!(unsafe { purrdf_query_governors_init(&raw mut config) }, 0);
        let governors = unsafe { decode_governors(&raw const config) }.expect("decode");
        assert_eq!(config.enabled, 0);
        assert_eq!(config.reserved, 0);
        assert!(governors.is_engaged());
        assert_eq!(
            governors.limits().get(ResourceDimension::Fuel),
            u64::MAX - 1
        );
    }

    #[test]
    fn cancellation_handle_is_shared_and_latched() {
        let mut cancellation = std::ptr::null_mut();
        assert_eq!(unsafe { purrdf_cancellation_new(&raw mut cancellation) }, 0);
        let mut observed = 1;
        assert_eq!(
            unsafe { purrdf_cancellation_is_cancelled(cancellation, &raw mut observed) },
            0
        );
        assert_eq!(observed, 0);
        assert_eq!(unsafe { purrdf_cancellation_cancel(cancellation) }, 0);
        assert_eq!(
            unsafe { purrdf_cancellation_is_cancelled(cancellation, &raw mut observed) },
            0
        );
        assert_eq!(observed, 1);
        unsafe { purrdf_cancellation_free(cancellation) };
    }
}
