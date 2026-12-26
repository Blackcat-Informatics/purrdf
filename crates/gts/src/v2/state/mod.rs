// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Explicit P12 working-state operations over an independently admitted
//! release. A generic file read does not select or publish a generation.

mod decision;
mod definition;
mod delivery;
mod directory;
mod evidence;
mod freeze;
pub mod guest;
mod handoff;
pub mod host;
mod initialize;
mod layout;
mod meter;
pub mod observation;
pub(super) mod operations;
mod page;
mod protection;
mod receipt;
mod recovery;
mod request;
mod session;
mod slot;
mod storage;
#[cfg(test)]
mod tests;
mod transaction;

#[cfg(test)]
pub(in crate::v2) use tests::executable::{observe_executable, observe_publication};
#[cfg(test)]
pub(in crate::v2) use tests::operations::observe_state_operation;
#[cfg(test)]
pub(in crate::v2) use tests::page::observe_directory;
#[cfg(test)]
pub(in crate::v2) use tests::working_pair;

pub use definition::{Admission, Previous, Release};
pub use delivery::{Delivery, Grant};
pub use freeze::{Export, Frozen, representation_pin};
pub use handoff::{
    Evidence, Handoff, Installation, Origin, Prepared, Reservation, Switch, Witness,
};
pub use initialize::{Candidate, Protection};
pub use layout::mapping::{Elements, Mapping};
pub use meter::{Charges, Meter, Resource};
pub use operations::{Operation, Parameter};
pub use page::{
    DecisionPin, Disclosure, FieldRequest, Membership, Page, PageGrant, PageProof, RangePin,
    RangeSource,
};
pub use protection::{
    Allowance, CustodyReport, ENCRYPTIONS, EpochKey, FAILURES, Provisioning, Reservations,
    Thresholds,
};
pub use receipt::{
    AttestedPublication, Current, Finding, Freshness, Issuer, Receipt, ReceiptCheck, ReceiptGrant,
    ReceiptReport, ReceiptStorage,
};
pub use recovery::{Head, Recovery, SelectedPage};
pub use request::{Action, Change, Invocation, Request};
pub use session::{Continuity, Method, Session, Traffic};
pub use storage::{Access, Authority, FilePin, Storage};
pub use transaction::{Mode, Publication};

use crate::v2::{ReadError, ValueName, WireError, fields::copy_bytes as copy};
use std::{collections::TryReserveError, fmt, io};

type Digest = [u8; 32];

/// Physical location of a data page or a decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Bank {
    /// First physical bank.
    Zero,
    /// Second physical bank.
    One,
}

impl Bank {
    const fn other(self) -> Self {
        match self {
            Self::Zero => Self::One,
            Self::One => Self::Zero,
        }
    }
}

/// The slot format, independent of the file registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Revision {
    /// Read-only state with whole-bank selection.
    WholeBank = 1,
    /// One independent selector per page.
    Selected = 2,
}

struct Geometry<'a> {
    release: Digest,
    definition: ValueName,
    initial: ValueName,
    pages: &'a [u32],
    key: Option<Digest>,
    revision: Revision,
}

/// The invocation and exact request named by a decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestId {
    /// Nonzero for every explicit request.
    pub invocation: Digest,
    /// Digest of the encoded request, independent of recovery mode.
    pub digest: Digest,
}

impl RequestId {
    const ZERO: Self = Self {
        invocation: [0; 32],
        digest: [0; 32],
    };
}

/// Strict release findings and the underlying native failure, if any.
/// Keep signer and segment evidence within the authorized verifier.
pub struct Rejection {
    /// Independent P7 dimensions and ordered findings.
    pub acceptance: crate::v2::secure::Acceptance,
    /// Native refusal when the underlying read failed.
    pub read: Option<ReadError>,
}

impl thin_rust_error::StructuredError for Rejection {
    thin_rust_error::error_visit! {
        @record self {acceptance,read}=>"gts-state-rejection"{
            "acceptance"=>Record(&self.acceptance),
            "read"=>Value(self.read.as_ref().map_or(thin_rust_error::ErrorValue::Absent,|cause|thin_rust_error::ErrorValue::Cause(cause))),
        }
    }
}

impl fmt::Debug for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rejection")
            .field("decision", &self.acceptance.decision)
            .finish_non_exhaustive()
    }
}

/// Why a working-state operation cannot report success.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// P7 refused the recovery opener before any segment could be opened.
    RecoveryCapacity {
        /// Original offset of the candidate.
        offset: usize,
        /// Bytes required to inspect this candidate.
        length: usize,
        /// Decoded total including this candidate.
        requested_total: u64,
    },
    /// The immutable evidence carrier could not be written.
    Carrier(Box<crate::v2::SegmentWriteError>),
    /// The whole release could not be read.
    Release(Box<ReadError>),
    /// The independently checked release did not meet the strict policy.
    Rejected(Box<Rejection>),
    /// A deterministic field was malformed.
    Wire(WireError),
    /// The operation or storage primitive is unsupported.
    Unsupported,
    /// Execution stopped before the next metered operation.
    Cancelled,
    /// The adapter trapped before publication.
    Trap,
    /// The guest did not return an integer from its declared entry point.
    InvalidResult,
    /// The guest returned nonzero or supplied the wrong number of outputs.
    GuestStatus {
        /// Signed result from the guest entry point.
        status: i64,
        /// Number of outputs received.
        actual: usize,
        /// Number of outputs declared.
        expected: usize,
    },
    /// The Lua chunk contains invalid UTF-8.
    GuestLuaUtf8(std::str::Utf8Error),
    /// A WebAssembly name contains invalid UTF-8.
    GuestWasmUtf8(std::str::Utf8Error),
    /// A Lua numeral lies outside the supported integer representation.
    GuestLuaInteger(std::num::ParseIntError),
    /// The guest meter refused the next debit.
    GuestCapacity {
        /// First exhausted guest resource.
        cost: guest::Cost,
        /// Cumulative cost including the refused debit.
        requested: u64,
    },
    /// Required storage is absent.
    Incomplete,
    /// A pinned range no longer belongs to the same representation.
    ChangedRepresentation,
    /// No independently trusted recovery or attestation binds this decision.
    Untrusted,
    /// An expected extent ended before all of its bytes were read.
    ShortRead(io::Error),
    /// A record, pin, selected page or field violates its contract.
    Invalid,
    /// An extent or charge exceeds the unsigned range.
    Overflow,
    /// A caller ceiling would be exceeded.
    Capacity {
        /// First refused resource.
        resource: Resource,
        /// Total that would have been consumed.
        requested: u64,
    },
    /// Attempted use of an ungranted operation or field.
    Denied,
    /// The admitted epoch key is unavailable.
    Opaque,
    /// Atomic key usage could not be established.
    Usage(io::Error),
    /// An unknown or exhausted per-secret allowance refused a reservation.
    KeyCapacity,
    /// The host failed to supply fresh randomness.
    Entropy(crate::writer::RandomnessError),
    /// The original release or definition differs.
    Mismatch,
    /// The invocation identifier was already used for different bytes.
    Conflict,
    /// The request expected a different generation.
    Stale,
    /// The host lost continuous protection of the working file.
    ContinuityLost,
    /// A matching invocation needs a durable reread before acceptance.
    RecoveryRequired,
    /// The recovered decision cannot establish the intended outcome.
    Unproven,
    /// The host could not store or access a required extent.
    Storage(io::Error),
    /// Insufficient storage for an admitted operation.
    Allocation(TryReserveError),
    /// The model rejected the physical field table.
    Layout(purrdf_model::layout::LayoutError),
    /// The model refused the state image or typed access.
    Access(purrdf_model::layout::AccessError),
}

thin_rust_error::variant_from!(Error {
    Wire(WireError),Storage(io::Error),Allocation(TryReserveError),
    Layout(purrdf_model::layout::LayoutError),Access(purrdf_model::layout::AccessError)
});

fn unopened(file: &crate::v2::UnopenedFile<'_>) -> Error {
    use crate::v2::{FileFinding, ReadFailure};
    match file.recovery_finding().unwrap_or_else(|| file.finding()) {
        FileFinding::ItemCount(item) => ReadError::from(item).into(),
        FileFinding::ReadFailed(source) => ReadError {
            offset: source.offset as usize,
            failure: ReadFailure::SourceRead(source),
        }
        .into(),
        FileFinding::RecoveryCapacity {
            offset,
            length,
            requested_total,
        } => Error::RecoveryCapacity {
            offset,
            length,
            requested_total,
        },
        FileFinding::UnsupportedGeneration { .. } => Error::Unsupported,
        _ => Error::Invalid,
    }
}

impl From<crate::v2::SegmentWriteError> for Error {
    fn from(cause: crate::v2::SegmentWriteError) -> Self {
        purrdf_lex::allocation::try_boxed(cause).map_or_else(Self::Allocation, Self::Carrier)
    }
}

impl From<ReadError> for Error {
    fn from(cause: ReadError) -> Self {
        purrdf_lex::allocation::try_boxed(cause).map_or_else(Self::Allocation, Self::Release)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Carrier(e) => Some(e.as_ref()),
            Self::Release(e) => Some(e.as_ref()),
            Self::Rejected(e) => e.read.as_ref().map(|cause| cause as _),
            Self::GuestLuaUtf8(e) | Self::GuestWasmUtf8(e) => Some(e),
            Self::GuestLuaInteger(e) => Some(e),
            Self::Wire(e) => Some(e),
            Self::Storage(e) | Self::Usage(e) | Self::ShortRead(e) => Some(e),
            Self::Entropy(e) => Some(e),
            Self::Allocation(e) => Some(e),
            Self::Layout(e) => Some(e),
            Self::Access(e) => Some(e),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChangedRepresentation => {
                f.write_str("working representation changed between reads")
            }
            Self::Untrusted => f.write_str("working decision lacks an independent trust basis"),
            Self::RecoveryCapacity {
                offset,
                length,
                requested_total,
            } => write!(
                f,
                "P7 recovery at byte {offset} needs {length} bytes and {requested_total} decoded bytes in total"
            ),
            Self::Carrier(e) => write!(f, "working state evidence write failed ({e})"),
            Self::Release(e) => write!(f, "working release read failed ({e})"),
            Self::Rejected(e) => write!(
                f,
                "working release acceptance failed ({:?})",
                e.acceptance.decision
            ),
            Self::Wire(e) => write!(f, "invalid working record ({e})"),
            Self::Unsupported | Self::GuestLuaInteger(_) => {
                f.write_str("unsupported working-state operation")
            }
            Self::Cancelled => f.write_str("working-state invocation cancelled"),
            Self::Trap => f.write_str("working-state guest trap"),
            Self::InvalidResult | Self::GuestStatus { .. } => {
                f.write_str("invalid working-state guest result")
            }
            Self::GuestCapacity { cost, requested } => {
                write!(f, "guest {cost:?} requires {requested} units")
            }
            Self::Incomplete => f.write_str("required state extent missing"),
            Self::ShortRead(e) => write!(f, "incomplete state extent ({e})"),
            Self::Invalid | Self::GuestWasmUtf8(_) | Self::GuestLuaUtf8(_) => {
                f.write_str("invalid working state")
            }
            Self::Overflow => f.write_str("working-state arithmetic overflow"),
            Self::Capacity {
                resource,
                requested,
            } => write!(
                f,
                "working state requires {requested} units of {resource:?}"
            ),
            Self::Denied => f.write_str("working-state operation denied"),
            Self::Opaque => f.write_str("epoch key unavailable"),
            Self::Usage(e) => write!(f, "epoch key allowance unavailable ({e})"),
            Self::KeyCapacity => f.write_str("unknown or insufficient epoch key allowance"),
            Self::Entropy(e) => write!(f, "private page randomness unavailable ({e})"),
            Self::Mismatch => f.write_str("working release or definition mismatch"),
            Self::Conflict => f.write_str("invocation already bound to different request"),
            Self::Stale => f.write_str("working generation has changed"),
            Self::ContinuityLost => f.write_str("continuous storage protection lost"),
            Self::RecoveryRequired => f.write_str("existing decision requires durable recovery"),
            Self::Unproven => f.write_str("durable decision unavailable"),
            Self::Storage(e) => write!(f, "state storage unavailable ({e})"),
            Self::Allocation(e) => write!(f, "working storage refused ({e})"),
            Self::Layout(e) => write!(f, "invalid working layout ({e})"),
            Self::Access(e) => write!(f, "working image refused ({e})"),
        }
    }
}

/// Failure of a fenced operation. Neither outcome releases tentative data.
#[derive(Debug)]
pub enum Failure {
    /// No new publication was attempted or a conflict was proved.
    Refused(Error),
    /// The outcome is unproved. Retain the fence until reconciliation.
    Indeterminate(Error),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(cause) => write!(f, "state operation refused ({cause})"),
            Self::Indeterminate(cause) => {
                write!(f, "state operation durability indeterminate ({cause})")
            }
        }
    }
}
impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(cause) | Self::Indeterminate(cause) => Some(cause),
        }
    }
}

impl thin_rust_error::StructuredError for Failure {
    thin_rust_error::error_visit! {
        Refused(cause) => "gts-state-refused" { "cause" => Cause(cause) },
        Indeterminate(cause) => "gts-state-indeterminate" { "cause" => Cause(cause) },
    }
}

impl thin_rust_error::StructuredError for Error {
    thin_rust_error::error_visit! {
        RecoveryCapacity {offset,length,requested_total} => "gts-state-recovery-capacity" {
            "offset" => ByteCount(*offset as u128),
            "length" => ByteCount(*length as u128),
            "requested" => ByteCount(u128::from(*requested_total))
        },
        Carrier(cause) => "gts-state-carrier" { "cause" => Cause(cause.as_ref()) },
        Release(cause) => "gts-state-release" { "cause" => Cause(cause.as_ref()) },
        Rejected(e) => "gts-state-rejected" {
            "decision" => Unsigned(u128::from(e.acceptance.decision as u8)),
            "findings" => Unsigned(e.acceptance.findings.len() as u128), "rejection"=>Record(e.as_ref())
        },
        Wire(cause) => "gts-state-wire" { "cause" => Cause(cause) },
        Unsupported => "gts-state-unsupported" {},
        Cancelled => "gts-state-cancelled" {},
        Trap => "gts-state-guest-trap" {},
        InvalidResult => "gts-state-guest-result" {},
        GuestStatus{status,actual,expected}=>"gts-state-guest-status"{
            "status"=>Signed(i128::from(*status)), "actual"=>Unsigned(*actual as u128),"expected"=>Unsigned(*expected as u128),
        },
        GuestLuaUtf8(cause)=>"gts-state-invalid-lua-utf8"{"cause"=>Cause(cause)},
        GuestWasmUtf8(cause)=>"gts-state-invalid-wasm-utf8"{"cause"=>Cause(cause)},
        GuestLuaInteger(cause)=>"gts-state-unsupported-lua-integer"{"cause"=>Cause(cause)},
        GuestCapacity { cost, requested } => "gts-state-guest-capacity" {
            "resource" => Record(cost),
            "requested" => Unsigned(u128::from(*requested))
        },
        Incomplete => "gts-state-incomplete" {},
        ChangedRepresentation => "gts-state-changed-representation" {},
        Untrusted => "gts-state-untrusted" {},
        ShortRead(cause) => "gts-state-short-read" { "cause" => Cause(cause) },
        Invalid => "gts-state-invalid" {},
        Overflow => "gts-state-overflow" {},
        Capacity { resource, requested } => "gts-state-capacity" {
            "resource" => Record(resource),
            "requested" => Unsigned(u128::from(*requested))
        },
        Denied => "gts-state-denied" {},
        Opaque => "gts-state-opaque" {},
        Usage(cause) => "gts-state-usage" { "cause" => Cause(cause) },
        KeyCapacity => "gts-state-key-capacity" {},
        Entropy(cause) => "gts-state-entropy" { "cause" => Cause(cause) },
        Mismatch => "gts-state-mismatch" {},
        Conflict => "gts-state-conflict" {},
        Stale => "gts-state-stale" {},
        ContinuityLost => "gts-state-continuity-lost" {},
        RecoveryRequired => "gts-state-recovery-required" {},
        Unproven => "gts-state-unproven" {},
        Storage(cause) => "gts-state-storage" { "cause" => Cause(cause) },
        Allocation(cause) => "gts-state-allocation" { "cause" => Cause(cause) },
        Layout(cause) => "gts-state-layout" { "cause" => Cause(cause) },
        Access(cause) => "gts-state-access" { "cause" => Cause(cause) },
    }
}
