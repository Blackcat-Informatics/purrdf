// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact-byte GTS certification. The caller selects the archive, trust policy and
//! expected latest head. Content bytes and predecessor references are checked by
//! the engine. PKI validation and signing use the host's explicit evidence provider.

use purrdf_hash::{sha2::Sha512, sha3::Sha3_512};
use purrdf_lex::cbor::{BoundedStructuralFramer, DecodeErrorKind, StructuralAdvance, head};
use std::{
    collections::BTreeSet,
    io::{self, Write},
    sync::Arc,
};

#[cfg(all(test, not(target_arch = "wasm32")))]
mod acvp;
pub(in crate::v2) mod admission;
mod cms;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod qualification;
mod slh;

use super::fields::Fields;
use super::snapshot::transport::HEADER;
use super::{FrameField, Header, Item, ItemKind, MalformedReason, WireError};

// The aligned registry 3 example also supplies the P7 lineage check.
// Only the three-item layout is at issue here. The explicit certification
// test checks the detached signature, certificate and revocation status.
#[cfg(test)]
pub(super) fn certification_pair() -> (Vec<u8>, Vec<u8>) {
    use purrdf_lex::{cbor, json};
    let policy = json::read(include_str!("../../tests/fixtures/v2/P11/manifest.json")).unwrap();
    let mut writer = super::SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"certified bytes", None).unwrap();
    writer.add_commit().unwrap();
    let source = writer.into_inner();
    let mut digests = Digests::new();
    digests.update(&source);
    let prefix = Prefix {
        policy_archive: purrdf_hash::hex::decode_32(policy["archive"].as_str().unwrap()).unwrap(),
        verification_time: 1_797_742_434,
        consumed: Usage::default(),
        purpose: policy["purpose"].as_str().unwrap().to_owned(),
        mode: Mode::Aligned,
        length: source.len() as u64,
        digests,
        previous: None,
        previous_evidence: None,
        largest_item: source.len(),
    };
    let statement = prefix
        .statement(Roles {
            ml: Sha512::digest(include_bytes!(
                "../../tests/golden/registry-three-signer.der"
            )),
            slh: None,
        })
        .unwrap();
    let payload = cbor::encode(&cbor::Value::Array(vec![
        cbor::Value::Bytes(statement),
        cbor::Value::Array(vec![cbor::Value::Bytes(
            include_bytes!("../../tests/golden/registry-three-signature.der").to_vec(),
        )]),
        cbor::Value::Array(vec![cbor::Value::from(1_u8)]),
        cbor::Value::Array(Vec::new()),
    ]));
    (
        source,
        super::writer::certification_segment(&payload).unwrap(),
    )
}

/// The two policy identifiers in the certification statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    /// CNSA-selected general-purpose signing parameters.
    Aligned = 1,
    /// Two signature families, two content digests and a trusted timestamp.
    Archival = 2,
}

/// Algorithms required for a single detached DER CMS signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmsSuite {
    /// Pure ML-DSA-87 with the SHA-512 CMS message digest.
    MlDsa87Sha512,
    /// Pure ML-DSA-87 with the 64-byte SHAKE-256 CMS message digest.
    MlDsa87Shake256,
    /// SLH-DSA-SHA2-256s with the SHA-512 CMS message digest.
    SlhDsaSha2_256s,
}

/// Trust inputs independent of the candidate bytes.
#[derive(Clone, Copy, Debug)]
pub struct Policy<'a> {
    /// Named archive and signing purpose.
    pub archive: [u8; 32],
    /// UTF-8 purpose, from one through 255 bytes.
    pub purpose: &'a str,
    /// Required attestation algorithms.
    pub mode: Mode,
    /// Caller-supplied reference time in Unix seconds.
    pub verification_time: i64,
}

/// Bounds apply cumulatively over one verification, except for the per-item limit.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum bytes in the complete input.
    pub bytes: u64,
    /// Maximum complete or in-flight top-level CBOR items.
    pub items: u64,
    /// Maximum retained bytes of a single top-level item.
    pub item_bytes: usize,
    /// Maximum number of certification carriers examined.
    pub links: u64,
    /// Maximum bytes of evidence in each certification carrier.
    pub evidence_bytes: u64,
    /// Maximum total number of presented revocation lists.
    pub crls: u64,
    /// Cumulative verification work. Each current signer and TSA costs four units
    /// plus one per CRL. An archival renewal also charges each of the three prior
    /// roles one unit plus one per CRL. An aligned carrier with one CRL costs five.
    pub crypto_operations: u64,
}

/// Authenticated reference to a complete certification segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    /// Sequence of the accepted link, starting at one.
    pub sequence: u64,
    /// First byte of the segment, also the length of its certified prefix.
    pub offset: u64,
    /// Length of the whole carrier.
    pub length: u64,
    /// SHA-512 of the carrier.
    pub sha512: [u8; 64],
    /// SHA3-512 of the carrier.
    pub sha3_512: [u8; 64],
}

/// An archive may retain a previously certified prefix after an interrupted append.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suffix {
    /// Input ends exactly at the authenticated head's complete carrier.
    Certified,
    /// Observed subsequent bytes have no accepted certification, including malformed input.
    Uncertified,
    /// The source ended inside a top-level item or an unfinished certification.
    Torn,
}

/// Digest algorithms recorded in a verified link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DigestAlgorithm {
    /// SHA-512, required by both policies.
    Sha512,
    /// SHA3-512, additionally required by the archival policy.
    Sha3_512,
}

/// The validated identity and role of a detached CMS signer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signer {
    /// Exact suite authenticated by CMS.
    pub suite: CmsSuite,
    /// SHA-512 of the independently authorized end-entity certificate.
    pub certificate: [u8; 64],
}

/// Authenticated RFC 3161 generation time, preserving all DER fractional digits.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GenerationTime {
    /// Whole Unix seconds. A leap second shares the preceding second's Unix value.
    pub seconds: i64,
    /// True during the inserted UTC second, after every fraction of the preceding second.
    pub leap_second: bool,
    /// Canonical ASCII decimal fraction without a point or trailing zeroes.
    pub fraction: Vec<u8>,
}
// Unix midnights immediately following positive UTC insertions. The first
// IERS row is the initial TAI−UTC offset, not a leap. Source:
// https://data.iana.org/time-zones/tzdb-2026f/leap-seconds.list
// Continuous UTC takes effect on 20 May 2027 under CGPM Resolution 5 (2026).
const UTC_INSERTIONS: &[i64] = &[
    78_796_800,
    94_694_400,
    126_230_400,
    157_766_400,
    189_302_400,
    220_924_800,
    252_460_800,
    283_996_800,
    315_532_800,
    362_793_600,
    394_329_600,
    425_865_600,
    489_024_000,
    567_993_600,
    631_152_000,
    662_688_000,
    709_948_800,
    741_484_800,
    773_020_800,
    820_454_400,
    867_715_200,
    915_148_800,
    1_136_073_600,
    1_230_768_000,
    1_341_100_800,
    1_435_708_800,
    1_483_228_800,
];

impl GenerationTime {
    /// Whether this instant falls within the inclusive maximum age measured
    /// from a whole Unix second. Count inserted UTC seconds and retain the
    /// generation time's complete fractional precision at the boundary.
    #[must_use]
    pub fn within_age_since(&self, since: i64, max_age: u64) -> bool {
        let utc_second = |unix: i64| {
            i128::from(unix) + UTC_INSERTIONS.partition_point(|&midnight| midnight <= unix) as i128
        };
        let elapsed = utc_second(self.seconds) + i128::from(self.leap_second) - utc_second(since);
        let limit = i128::from(max_age);
        (0..=limit).contains(&elapsed) && (elapsed < limit || self.fraction.is_empty())
    }
}
/// Effective infrastructure algorithms as (purpose, dotted OID) pairs.
pub type Infrastructure = BTreeSet<(&'static str, &'static str)>;

/// Certificate, issuer and infrastructure authenticated by the trust provider.
#[derive(Debug)]
pub struct Credential<'a> {
    /// Verified, independently authorized DER end-entity certificate.
    pub certificate: &'a [u8],
    /// Its exact directly issuing trust anchor.
    pub issuer: &'a [u8],
    /// Algorithms authenticated for this operation.
    pub infrastructure: Infrastructure,
}

/// Outcome of an offline trust decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustKind {
    /// Invalid syntax, signature or other contradictory evidence.
    Invalid,
    /// An authority, time, or status condition is unsatisfied.
    Untrusted,
    /// The required operation is unavailable or exceeds a bound.
    Refused,
    /// Authenticated successor evidence invalidates an established predecessor.
    Revoked,
}

/// The native cause and classification of a trust decision.
#[derive(Clone, Debug)]
pub struct TrustError {
    /// Machine-readable trust outcome.
    pub kind: TrustKind,
    cause: TrustCause,
}
#[derive(Clone, Debug)]
enum TrustCause {
    Message(Arc<str>),
    Native(Arc<dyn purrdf_hash::error::NativeError>),
}
impl TrustError {
    /// Record a provider or policy diagnostic.
    pub fn new(kind: TrustKind, message: impl Into<Arc<str>>) -> Self {
        Self {
            kind,
            cause: TrustCause::Message(message.into()),
        }
    }
    /// Retain a typed native error produced by an evidence provider.
    pub fn from_native(
        kind: TrustKind,
        cause: impl purrdf_hash::error::NativeError + 'static,
    ) -> Self {
        Self {
            kind,
            cause: TrustCause::Native(Arc::new(cause)),
        }
    }
}
impl std::fmt::Display for TrustError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.cause {
            TrustCause::Native(e) => std::fmt::Display::fmt(e, f),
            TrustCause::Message(msg) => f.write_str(msg),
        }
    }
}
impl std::error::Error for TrustError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.cause {
            TrustCause::Native(e) => Some(e.as_ref()),
            TrustCause::Message(_) => None,
        }
    }
}
impl purrdf_hash::error::StructuredError for TrustError {
    purrdf_hash::error_visit! { @record self { kind,cause } => "gts-v2-certification-trust" {
        "kind" => Code(match self.kind {TrustKind::Invalid=>"invalid",TrustKind::Untrusted=>"untrusted",TrustKind::Refused=>"refused",TrustKind::Revoked=>"revoked"}),
        "cause" => Value(match &self.cause {TrustCause::Native(e)=>purrdf_hash::error::ErrorValue::Cause(e.as_ref()),TrustCause::Message(m)=>purrdf_hash::error::ErrorValue::Message(m)})
    } }
}

/// Observation of a required component of the current candidate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Check {
    /// The required component has not been checked.
    #[default]
    Unchecked,
    /// The component matched or authenticated successfully.
    Valid,
    /// The cryptographic or byte comparison failed.
    Invalid,
}
/// Per-candidate results. Slot zero is SHA-512 or ML-DSA; slot one is SHA3-512 or SLH-DSA.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Checks {
    /// Selected hash results in wire order.
    pub hashes: [Check; 2],
    /// Selected signer results in wire order.
    pub signers: [Check; 2],
}
/// Relationship of the caller's checkpoint to the authenticated chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointRelation {
    /// Caller supplied no checkpoint.
    NotSupplied,
    /// Caller supplied the final verified head.
    Exact,
    /// Verified successors extend the caller's checkpoint.
    Ancestor,
    /// The checkpoint is missing from the authenticated walk.
    Unseen,
}
/// Complete operation outcome, independent of any earlier retained head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The last carrier certifies the complete input.
    Certified,
    /// Further complete items follow the latest accepted carrier.
    UncertifiedSuffix,
    /// No certification matches the selected scope.
    Absent,
    /// The stream ends inside a carrier or item.
    Torn,
    /// A required provider operation or capacity was unavailable.
    Refused,
    /// The caller's trust conditions are unsatisfied.
    Untrusted,
    /// Malformed data or an integrity check failed.
    Invalid,
    /// A complete candidate omits the caller's checkpoint.
    CheckpointMismatch,
}
/// Evidence established for the latest accepted carrier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    /// Both the algorithm and the independently recomputed digest of the original prefix.
    pub digests: Vec<(DigestAlgorithm, [u8; 64])>,
    /// Every mandated signer, in wire order.
    pub signers: Vec<Signer>,
    /// Authenticated Unix time of the RFC 3161 token, when required.
    pub timestamp: Option<GenerationTime>,
    /// SHA-512 fingerprint of the exact verified timestamp leaf.
    pub tsa: Option<[u8; 64]>,
    /// Algorithms established across the accepted chain.
    pub infrastructure: Infrastructure,
}

/// Evidence available after observing the selected bytes.
#[derive(Clone, Debug)]
pub struct Report<V = Verified> {
    /// Last accepted link for the selected archive and purpose.
    pub head: Option<Head>,
    /// Per-algorithm evidence for this head.
    pub evidence: Option<V>,
    /// Number of bytes observed up to the end of input or the first failure.
    pub length: u64,
    /// Relation of the remaining bytes to the last accepted link.
    pub suffix: Suffix,
    /// P11 verdict for the carrier walk, including the checkpoint and suffix.
    /// A certified carrier can cover bytes from an ineligible registry.
    /// Use [`Self::status`] for whole-file acceptance.
    pub carrier_status: Status,
    /// Complete operation outcome including registry eligibility.
    pub status: Status,
    /// Relationship of the caller-supplied checkpoint to the retained head.
    pub checkpoint: CheckpointRelation,
    requested_checkpoint: Option<Head>,
    /// Component results for the last matching candidate.
    pub checks: Checks,
    /// The first fatal diagnostic, including its native cause.
    pub failure: Option<Error<TrustError>>,
}

impl<V> Report<V> {
    /// Accept an exact final head or a checkpoint supplied before the verified archival walk.
    pub fn matches_checkpoint(&self, expected: &Head) -> bool {
        self.status == Status::Certified
            && (self.head.as_ref() == Some(expected)
                || self.checkpoint == CheckpointRelation::Ancestor
                    && self.requested_checkpoint.as_ref() == Some(expected))
    }
}

/// Error returned by framing, integrity, trust or resource checks.
#[derive(Debug, Clone)]
pub enum Error<E> {
    /// The host's cryptographic or historical validation failed.
    Evidence(E),
    /// An authenticated renewal proves that the prior head was already revoked.
    Retrospective(E),
    /// The certified identity, CMS encoding, digest or signature did not match the required role.
    Signer(CmsSuite),
    /// Malformed timestamp token, generation time or message imprint.
    Timestamp,
    /// A timestamp token contains a calendar value outside RFC 3339.
    TimestampCalendar {
        /// The signing attribute is present instead of the generation-time field.
        signing_time: bool,
        /// Original ASN.1 time tag.
        tag: u8,
        /// Original calendar digits with the UTCTime century restored.
        digits: [u8; 14],
        /// Native calendar failure and position in the RFC 3339 representation.
        cause: purrdf_xsd::rfc3339::ParseError,
    },
    /// A revision, signing policy or critical timestamp extension is unsupported.
    Unsupported,
    /// Invalid ASN.1 DER evidence.
    Der,
    /// Input is outside the caller's resource limits.
    Capacity,
    /// Allocation or serialization failed.
    Io(Arc<io::Error>),
    /// A certification field violates its CBOR grammar.
    Wire(WireError),
    /// The top-level CBOR stream is malformed or is not GTS v2.
    Framing,
    /// The stream violates the structural CBOR grammar.
    Structure(purrdf_lex::cbor::StructuralError),
    /// The structural walk exceeded its depth or size allowance.
    StructureCapacity(purrdf_lex::cbor::StructuralError),
    /// A segment in the observed prefix declares a noncurrent registry.
    Registry(u64),
    /// The certification's encoding or segment framing is invalid.
    Carrier,
    /// The declared policy, archive scope or roles disagree.
    Policy,
    /// The predecessor or sequence disagrees with the last verified link.
    Predecessor,
    /// The certified length or a required byte digest disagrees.
    Digest(DigestAlgorithm),
    /// Signed prefix length differs from the actual carrier offset.
    Extent,
}

impl<E: std::fmt::Display> std::fmt::Display for Error<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retrospective(cause) => write!(f, "retrospective revocation ({cause})"),
            Self::Evidence(cause) => write!(f, "certification trust validation failed ({cause})"),
            Self::Signer(suite) => write!(f, "invalid detached CMS signature for {suite:?}"),
            Self::Unsupported => f.write_str(
                "unsupported certification revision, signing policy or timestamp extension",
            ),
            Self::Timestamp | Self::TimestampCalendar { .. } => {
                f.write_str("invalid timestamp token, generation time or evidence imprint")
            }
            Self::Der => f.write_str("invalid ASN.1 DER evidence"),
            Self::Capacity | Self::StructureCapacity(_) => {
                f.write_str("certification work exceeds the selected limits")
            }
            Self::Io(cause) => write!(f, "certification processing failed ({cause})"),
            Self::Wire(cause) => write!(f, "invalid certification CBOR ({cause})"),
            Self::Framing | Self::Structure(_) => {
                f.write_str("invalid GTS certification stream framing")
            }
            Self::Registry(code) => {
                write!(f, "GTS certification requires registry 3, found {code}")
            }
            Self::Carrier => f.write_str("invalid certification carrier"),
            Self::Policy => f.write_str("invalid certification policy or role assignment"),
            Self::Predecessor => f.write_str("certification predecessor or sequence mismatch"),
            Self::Digest(which) => write!(f, "certified {which:?} digest mismatch"),
            Self::Extent => f.write_str("certified prefix length mismatch"),
        }
    }
}
impl<E: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError for Error<E> {
    purrdf_hash::error_visit! {
        Evidence(cause) => "gts-v2-certification-evidence" { "cause" => Cause(cause) },
        Retrospective(cause) => "gts-v2-certification-retrospective" { "cause" => Cause(cause) },
        Signer(suite) => "gts-v2-certification-signer" { "suite" => Code(match suite {CmsSuite::MlDsa87Sha512=>"ml-dsa-87-sha512",CmsSuite::MlDsa87Shake256=>"ml-dsa-87-shake256",CmsSuite::SlhDsaSha2_256s=>"slh-dsa-sha2-256s-sha512"}) },
        Timestamp => "gts-v2-certification-timestamp" {},
        TimestampCalendar{signing_time,tag,digits,cause}=>"gts-v2-certification-timestamp-calendar"{
            "signing_time"=>Boolean(*signing_time),"tag"=>Unsigned(u128::from(*tag)),"digits"=>Bytes(digits),"cause"=>Cause(cause),
        },
        Unsupported => "gts-v2-certification-unsupported" {},
        Der => "gts-v2-certification-der" {},
        Capacity => "gts-v2-certification-capacity" {},
        Io(cause) => "gts-v2-certification-io" {"cause"=>Cause(cause.as_ref())},
        Wire(cause) => "gts-v2-certification-wire" {"cause"=>Cause(cause)},
        Framing => "gts-v2-certification-framing" {},
        Structure(cause) => "gts-v2-certification-structure" {"cause"=>Cause(cause)},
        StructureCapacity(cause) => "gts-v2-certification-structure-capacity" {"cause"=>Cause(cause)},
        Registry(code) => "gts-v2-certification-registry" { "version" => Unsigned(u128::from(*code)) },
        Carrier => "gts-v2-certification-carrier" {},
        Policy => "gts-v2-certification-policy" {},
        Predecessor => "gts-v2-certification-predecessor" {},
        Digest(algorithm) => "gts-v2-certification-digest" { "algorithm"=>Code(match algorithm {DigestAlgorithm::Sha512=>"sha512",DigestAlgorithm::Sha3_512=>"sha3-512"}) },
        Extent => "gts-v2-certification-extent" {}
    }
}
impl Error<TrustError> {
    /// Outcome associated with this failure.
    pub fn status(&self) -> Status {
        match self {
            Self::Retrospective(_) => Status::Untrusted,
            Self::Evidence(e) => match e.kind {
                TrustKind::Invalid => Status::Invalid,
                TrustKind::Untrusted | TrustKind::Revoked => Status::Untrusted,
                TrustKind::Refused => Status::Refused,
            },
            Self::Unsupported | Self::Capacity | Self::StructureCapacity(_) | Self::Io(_) => {
                Status::Refused
            }
            _ => Status::Invalid,
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for Error<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Evidence(e) | Self::Retrospective(e) => Some(e),
            Self::Structure(e) | Self::StructureCapacity(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::TimestampCalendar { cause, .. } => Some(cause),
            Self::Wire(e) => Some(e),
            _ => None,
        }
    }
}

purrdf_lex::variant_from!(impl<E> Error<E> { Wire(WireError) });

impl<E> From<io::Error> for Error<E> {
    fn from(e: io::Error) -> Self {
        Self::Io(Arc::new(e))
    }
}

/// An implementation uses its own trust anchors, historical policy and key
/// grants. Presented certificates and CRLs are untrusted until validated.
pub trait Evidence {
    /// Independently supplied status records for the aligned policy.
    fn aligned_crls(&self) -> &[Vec<u8>];
    /// Validate a DER RFC 3161 TimeStampToken, its TSA authority, policy and
    /// SHA-512 message imprint at the supplied generation time. Return the
    /// exact verified TSA certificate to check key separation and TSA name.
    fn timestamp(&self, evidence: TimestampEvidence<'_>) -> Result<Credential<'_>, TrustError>;
    /// Resolve the independently authorized DER end-entity certificate for this
    /// scope and role. Verify its trust path, lifetime and revocation at the
    /// evidenced time. The engine verifies the pin, CMS and signature with
    /// this certificate before accepting the link.
    fn signer(&self, input: SignerEvidence<'_>) -> Result<Credential<'_>, TrustError>;
    /// Revalidate each actual predecessor leaf against the authenticated new CRLs.
    fn predecessor(
        &self,
        policy: Policy<'_>,
        previous: &Verified,
        crls: &[&[u8]],
        when: &GenerationTime,
    ) -> Result<Infrastructure, TrustError>;
}

/// Timestamp data whose authority the host must establish.
#[derive(Debug)]
pub struct TimestampEvidence<'a> {
    /// Detached caller-selected grant scope.
    pub scope: Policy<'a>,
    /// Exact DER RFC 3161 token.
    pub token: &'a [u8],
    /// SHA-512 ESSCertIDv2 selector, bound by the token signature.
    pub certificate: &'a [u8; 64],
    /// SHA-512 imprint already matched to the signed evidence record.
    pub imprint: &'a [u8; 64],
    /// Expected policy must match these DER OBJECT IDENTIFIER contents.
    pub policy_oid: &'a [u8],
    /// Claimed generation time in Unix seconds, authenticated by the provider.
    pub time: &'a GenerationTime,
    /// Certification sequence to which the TSA grant applies.
    pub sequence: u64,
    /// Dotted OID of the timestamp CMS digest.
    pub digest_oid: &'static str,
    /// Dotted OID of the timestamp CMS signature.
    pub signature_oid: &'static str,
    /// Historical revocation evidence in the archive.
    pub crls: &'a [&'a [u8]],
}

/// Inputs for an individual cryptographic and trust decision.
#[derive(Debug)]
pub struct SignerEvidence<'a> {
    /// Archive, purpose and policy independently selected by the caller.
    pub policy: Policy<'a>,
    /// Sequence being certified.
    pub sequence: u64,
    /// Required signer algorithm and CMS digest.
    pub suite: CmsSuite,
    /// SHA-512 of the exact DER signer certificate named by the statement.
    pub certificate: &'a [u8; 64],
    /// Exact detached content of this CMS signature.
    pub statement: &'a [u8],
    /// DER CMS SignedData.
    pub cms: &'a [u8],
    /// Trusted generation time, or the verification time for the aligned policy.
    pub time: &'a GenerationTime,
    /// Revocation material supplied by the archive.
    pub crls: &'a [&'a [u8]],
}

#[derive(Clone)]
struct Digests {
    sha512: Sha512,
    sha3: Sha3_512,
}
impl Digests {
    fn new() -> Self {
        Self {
            sha512: Sha512::new(),
            sha3: Sha3_512::new(),
        }
    }
    fn update(&mut self, bytes: &[u8]) {
        self.sha512.update(bytes);
        self.sha3.update(bytes);
    }
    fn values(&self) -> ([u8; 64], [u8; 64]) {
        (self.sha512.clone().finalize(), self.sha3.clone().finalize())
    }
}

/// Exact encoded prefix after a verified forward read, ready for signing.
pub struct Prefix {
    policy_archive: [u8; 32],
    verification_time: i64,
    consumed: Usage,
    purpose: String,
    mode: Mode,
    length: u64,
    digests: Digests,
    previous: Option<Head>,
    previous_evidence: Option<Verified>,
    largest_item: usize,
}

purrdf_hash::debug_non_exhaustive!(Prefix {
    length,
    mode,
    previous
});

/// The caller's independently authorized certificate identities.
#[derive(Clone, Copy, Debug)]
pub struct Roles {
    /// SHA-512 of the DER ML-DSA-87 signer certificate.
    pub ml: [u8; 64],
    /// SHA-512 of the DER SLH-DSA-SHA2-256s certificate in archival mode.
    pub slh: Option<[u8; 64]>,
}

struct Decoded<'a> {
    mode: Mode,
    archive: &'a [u8; 32],
    purpose: &'a str,
    sequence: u64,
    prev: Option<Head>,
    length: u64,
    sha512: &'a [u8; 64],
    sha3: Option<&'a [u8; 64]>,
    roles: Roles,
}

fn labeled<'a>(fields: &mut Fields<'a>, tag: u64) -> Result<&'a [u8; 64], WireError> {
    fields.record(2)?;
    fields.fixed_uint(tag, MalformedReason::UnregisteredValue)?;
    fields.fixed_bytes()
}

fn decode_statement<E>(s: &[u8]) -> Result<Decoded<'_>, Error<E>> {
    let mut f = Fields::new(s);
    f.record(10)?;
    if f.text()? != "gts2 certification" {
        return Err(Error::Policy);
    }
    if f.uint()? != 1 {
        return Err(Error::Unsupported);
    }
    let mode = match f.uint()? {
        1 => Mode::Aligned,
        2 => Mode::Archival,
        _ => return Err(Error::Unsupported),
    };
    let archive = f.fixed_bytes()?;
    let purpose = f.text()?;
    if purpose.is_empty() || purpose.len() > 255 {
        return Err(Error::Policy);
    }
    let sequence = f.uint()?;
    if sequence == 0 {
        return Err(Error::Predecessor);
    }
    let prev = f.option(|f| {
        f.record(4)?;
        Ok(Head {
            sequence: sequence - 1,
            offset: f.uint()?,
            length: f.uint()?,
            sha512: *f.fixed_bytes()?,
            sha3_512: *f.fixed_bytes()?,
        })
    })?;
    let length = f.uint()?;
    let archival = mode == Mode::Archival;
    let count = 1 + u64::from(archival);
    f.record(count)?;
    let sha512 = labeled(&mut f, 1)?;
    let sha3 = if archival {
        Some(labeled(&mut f, 2)?)
    } else {
        None
    };
    f.record(count)?;
    let roles = Roles {
        ml: *labeled(&mut f, 1)?,
        slh: if archival {
            Some(*labeled(&mut f, 2)?)
        } else {
            None
        },
    };
    f.finish()?;
    if roles.slh == Some(roles.ml) {
        return Err(Error::Policy);
    }
    Ok(Decoded {
        mode,
        archive,
        purpose,
        sequence,
        prev,
        length,
        sha512,
        sha3,
        roles,
    })
}

fn put_rows(out: &mut impl Write, first: &[u8; 64], second: Option<&[u8; 64]>) -> io::Result<()> {
    head::write_head(out, head::ARRAY, 1 + u64::from(second.is_some()))?;
    for (i, bytes) in std::iter::once(first).chain(second).enumerate() {
        head::write_head(out, head::ARRAY, 2)?;
        head::write_head(out, head::UNSIGNED, i as u64 + 1)?;
        head::write_bytes(out, bytes)?;
    }
    Ok(())
}

impl Prefix {
    /// Form the exact content for both CMS signers from one verified prefix.
    pub fn statement(&self, roles: Roles) -> Result<Vec<u8>, Error<std::convert::Infallible>> {
        self.encode_statement(roles)
    }

    fn encode_statement<E>(&self, roles: Roles) -> Result<Vec<u8>, Error<E>> {
        let archive = self.mode == Mode::Archival;
        if roles.slh.is_some() != archive || roles.slh == Some(roles.ml) {
            return Err(Error::Policy);
        }
        let previous = if archive {
            self.previous.as_ref()
        } else {
            None
        };
        let sequence = previous.map_or(Ok(1), |p| {
            p.sequence.checked_add(1).ok_or(Error::Predecessor)
        })?;
        let mut out = super::writer::Buffer::default();
        head::write_head(&mut out, head::ARRAY, 10)?;
        head::write_text(&mut out, "gts2 certification")?;
        head::write_head(&mut out, head::UNSIGNED, 1)?;
        head::write_head(&mut out, head::UNSIGNED, self.mode as u64)?;
        head::write_bytes(&mut out, &self.policy_archive)?;
        head::write_text(&mut out, &self.purpose)?;
        head::write_head(&mut out, head::UNSIGNED, sequence)?;
        if let Some(prev) = previous {
            out.write_all(&[0x82, 2, 0x84])?;
            head::write_head(&mut out, head::UNSIGNED, prev.offset)?;
            head::write_head(&mut out, head::UNSIGNED, prev.length)?;
            head::write_bytes(&mut out, &prev.sha512)?;
            head::write_bytes(&mut out, &prev.sha3_512)?;
        } else {
            out.write_all(&[0x81, 1])?;
        }
        head::write_head(&mut out, head::UNSIGNED, self.length)?;
        let (sha2, sha3) = self.digests.values();
        put_rows(&mut out, &sha2, archive.then_some(&sha3))?;
        put_rows(&mut out, &roles.ml, roles.slh.as_ref())?;
        Ok(out.into_inner())
    }
}

fn byte_list(out: &mut impl Write, values: &[&[u8]]) -> io::Result<()> {
    head::write_head(out, head::ARRAY, values.len() as u64)?;
    for v in values {
        head::write_bytes(out, v)?;
    }
    Ok(())
}

/// Message imprint submitted to the RFC 3161 TSA after both signatures exist.
pub fn timestamp_imprint(statement: &[u8], signatures: &[&[u8]], crls: &[&[u8]]) -> [u8; 64] {
    struct HashWriter(Sha512);
    impl Write for HashWriter {
        fn write(&mut self, input: &[u8]) -> io::Result<usize> {
            self.0.update(input);
            Ok(input.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut w = HashWriter(Sha512::new());
    let encode = |w: &mut HashWriter| -> io::Result<()> {
        w.write_all(&[0x84])?;
        head::write_text(w, "gts2 certification time")?;
        head::write_bytes(w, statement)?;
        byte_list(w, signatures)?;
        byte_list(w, crls)
    };
    encode(&mut w).expect("a hash writer accepts every input byte");
    w.0.finalize()
}

/// Signed material prepared by the caller's signers and timestamp authority.
#[derive(Debug)]
pub struct SignedEvidence<'a> {
    /// One complete detached CMS per role in role order.
    pub signatures: &'a [&'a [u8]],
    /// DER RFC 3161 token, required in archival mode.
    pub stamp: Option<&'a [u8]>,
    /// Historical CRLs retained for offline checking.
    pub crls: &'a [&'a [u8]],
}

#[derive(Clone, Copy, Debug, Default)]
struct Usage {
    items: u64,
    links: u64,
    crls: u64,
    largest_evidence: u64,
    crypto_operations: u64,
}

struct Carrier {
    start: u64,
    prefix: Digests,
    payload: std::ops::Range<usize>,
    expected: Vec<u8>,
    frame_end: usize,
}

fn extract_list<'a, E>(
    fields: &mut Fields<'a>,
    count: u64,
    budget: u64,
) -> Result<Vec<&'a [u8]>, Error<E>> {
    if count > budget {
        return Err(Error::Capacity);
    }
    let mut values = Vec::new();
    for _ in 0..count {
        let value = fields.bytes()?;
        if value.is_empty() {
            return Err(Error::Carrier);
        }
        values.try_reserve(1).map_err(io::Error::other)?;
        values.push(value);
    }
    Ok(values)
}

fn verification_work(archival: bool, crls: u64, renewal: bool) -> u64 {
    // Each signer and TSA needs its path, leaf, signature and status checks.
    (if archival { 3 } else { 1 }) * (4 + crls) + if renewal { 3 * (1 + crls) } else { 0 }
}

struct Accepted {
    sequence: u64,
    evidence: Verified,
    external_bytes: u64,
}

fn validate_payload<P: Evidence>(
    payload: &[u8],
    (prefix, start): (&Digests, u64),
    previous: (Option<&Head>, Option<&Verified>),
    policy: Policy<'_>,
    limits: &mut Limits,
    provider: &P,
    checks: &mut Checks,
) -> Result<Option<Accepted>, Error<TrustError>> {
    let mut f = Fields::new(payload);
    f.record(4)?;
    let statement = f.bytes()?;
    let s = decode_statement(statement)?;
    let selected =
        s.archive == &policy.archive && s.purpose == policy.purpose && s.mode == policy.mode;
    if selected {
        *checks = Checks::default();
    }
    let archival = s.mode == Mode::Archival;
    let count = 1 + u64::from(archival);
    f.record(count)?;
    let signatures = extract_list(&mut f, count, count)?;
    let token = f.option(Fields::bytes)?;
    if token.is_some() != archival || token.is_some_and(<[u8]>::is_empty) {
        return Err(Error::Policy);
    }
    let count = f.array()?;
    let crls = extract_list(&mut f, count, limits.crls.min(16))?;
    limits.crls -= count;
    f.finish()?;
    if !archival && !crls.is_empty() {
        return Err(Error::Policy);
    }
    if !selected {
        return Ok(None);
    }
    let (sha2, sha3) = prefix.values();
    let matches = |ok| if ok { Check::Valid } else { Check::Invalid };
    checks.hashes[0] = matches(s.sha512 == &sha2);
    if let Some(expected) = s.sha3 {
        checks.hashes[1] = matches(expected == &sha3);
    }
    if s.length != start {
        return Err(Error::Extent);
    }
    if checks.hashes[0] == Check::Invalid {
        return Err(Error::Digest(DigestAlgorithm::Sha512));
    }
    if checks.hashes[1] == Check::Invalid {
        return Err(Error::Digest(DigestAlgorithm::Sha3_512));
    }
    let predecessor = if archival { previous.0 } else { None };
    if s.prev.as_ref() != predecessor
        || s.sequence
            != predecessor
                .map_or(Some(1), |h| h.sequence.checked_add(1))
                .ok_or(Error::Predecessor)?
    {
        return Err(Error::Predecessor);
    }
    let aligned = if archival {
        &[][..]
    } else {
        provider.aligned_crls()
    };
    let count = if archival { crls.len() } else { aligned.len() };
    let mut external_bytes = 0;
    let n = u64::try_from(count).map_err(|_| Error::Capacity)?;
    if !archival {
        if n > limits.crls.min(16) {
            return Err(Error::Capacity);
        }
        limits.crls -= n;
        external_bytes = aligned
            .iter()
            .try_fold(0_u64, |sum, raw| sum.checked_add(raw.len() as u64))
            .ok_or(Error::Capacity)?;
        if external_bytes > limits.evidence_bytes.min(1 << 20) {
            return Err(Error::Capacity);
        }
    }
    let work = verification_work(archival, n, predecessor.is_some());
    limits.crypto_operations = limits
        .crypto_operations
        .checked_sub(work)
        .ok_or(Error::Capacity)?;
    #[cfg(all(test, not(target_arch = "wasm32")))]
    qualification::EVIDENCE_OPERATIONS.set(qualification::EVIDENCE_OPERATIONS.get() + work);
    let mut external = Vec::new();
    let status = if archival {
        crls.as_slice()
    } else {
        external
            .try_reserve_exact(count)
            .map_err(io::Error::other)?;
        external.extend(aligned.iter().map(Vec::as_slice));
        &external
    };
    for der in signatures.iter().chain(status).copied().chain(token) {
        cms::bounded(der)?;
    }
    let mut used = if archival {
        previous
            .1
            .map_or_else(Infrastructure::new, |v| v.infrastructure.clone())
    } else {
        Infrastructure::new()
    };
    let mut tsa_pin = None;
    let mut tsa_key = None;
    let mut when = GenerationTime {
        seconds: policy.verification_time,
        leap_second: false,
        fraction: Vec::new(),
    };
    if let Some(token) = token {
        let imprint = timestamp_imprint(statement, &signatures, &crls);
        let info = cms::timestamp(token, &imprint)?;
        let stamp = GenerationTime {
            seconds: info.seconds,
            leap_second: info.leap_second,
            fraction: super::fields::copy_bytes(info.fraction).map_err(io::Error::other)?,
        };
        if stamp > when {
            return Err(Error::Evidence(TrustError::new(
                TrustKind::Untrusted,
                "timestamp postdates verification time",
            )));
        }
        let credential = provider
            .timestamp(TimestampEvidence {
                scope: policy,
                token,
                certificate: info.certificate,
                imprint: &imprint,
                policy_oid: info.policy,
                time: &stamp,
                sequence: s.sequence,
                crls: status,
                digest_oid: info.digest_oid,
                signature_oid: info.signature_oid,
            })
            .map_err(Error::Evidence)?;
        if credential.certificate.len().max(credential.issuer.len()) > 1 << 20 {
            return Err(Error::Capacity);
        }
        cms::bounded(credential.certificate)?;
        cms::bounded(credential.issuer)?;
        cms::timestamp_identity(token, credential.certificate, credential.issuer)?;
        tsa_key = Some(cms::tsa_key(credential.certificate, info.name).ok_or(Error::Timestamp)?);
        tsa_pin = Some(Sha512::digest(credential.certificate));
        used.extend(credential.infrastructure);
        if previous
            .1
            .and_then(|v| v.timestamp.as_ref())
            .is_some_and(|prior| &stamp < prior)
        {
            return Err(Error::Timestamp);
        }
        when = stamp;
    }
    let mut digests = Vec::new();
    digests
        .try_reserve_exact(signatures.len())
        .map_err(io::Error::other)?;
    digests.push((DigestAlgorithm::Sha512, sha2));
    if archival {
        digests.push((DigestAlgorithm::Sha3_512, sha3));
    }
    let mut signers = Vec::new();
    signers
        .try_reserve_exact(signatures.len())
        .map_err(io::Error::other)?;
    let suite = if archival {
        CmsSuite::MlDsa87Shake256
    } else {
        CmsSuite::MlDsa87Sha512
    };
    let mut failed = None;
    for (i, (cms, (suite, certificate))) in signatures
        .iter()
        .zip(
            std::iter::once((suite, &s.roles.ml)).chain(
                s.roles
                    .slh
                    .as_ref()
                    .map(|pin| (CmsSuite::SlhDsaSha2_256s, pin)),
            ),
        )
        .enumerate()
    {
        let verify = || -> Result<Infrastructure, Error<TrustError>> {
            let credential = provider
                .signer(SignerEvidence {
                    policy,
                    sequence: s.sequence,
                    suite,
                    certificate,
                    statement,
                    cms,
                    time: &when,
                    crls: status,
                })
                .map_err(Error::Evidence)?;
            if credential.certificate.len() > 1 << 20 {
                return Err(Error::Capacity);
            }
            cms::bounded(credential.certificate)?;
            let key = cms::verify(suite, cms, credential.certificate, certificate, statement)?;
            if tsa_key.is_some_and(|tsa| tsa == key) {
                return Err(Error::Policy);
            }
            Ok(credential.infrastructure)
        };
        match verify() {
            Ok(algorithms) => {
                checks.signers[i] = Check::Valid;
                used.extend(algorithms);
                signers.push(Signer {
                    suite,
                    certificate: *certificate,
                });
            }
            Err(e) => {
                if e.status() == Status::Refused {
                    return Err(e);
                }
                if e.status() == Status::Invalid {
                    checks.signers[i] = Check::Invalid;
                    failed = Some(e);
                } else if failed.is_none() {
                    failed = Some(e);
                }
            }
        }
    }
    if let Some(e) = failed {
        return Err(e);
    }
    if let Some(prior) = previous.1.filter(|_| archival) {
        used.extend(
            provider
                .predecessor(policy, prior, status, &when)
                .map_err(|e| {
                    if e.kind == TrustKind::Revoked {
                        Error::Retrospective(e)
                    } else {
                        Error::Evidence(e)
                    }
                })?,
        );
    }
    Ok(Some(Accepted {
        sequence: s.sequence,
        external_bytes,
        evidence: Verified {
            digests,
            signers,
            timestamp: archival.then_some(when),
            tsa: tsa_pin,
            infrastructure: used,
        },
    }))
}

fn opener_registry(item: Item<'_>) -> Option<Result<u64, WireError>> {
    let header = match item.classify(super::snapshot::transport::REGISTRY) {
        Ok(ItemKind::Header) => Header::decode(item),
        Ok(ItemKind::Resync) => Header::decode_resync(item),
        _ => return None,
    };
    Some(header.map(|header| header.registry_version().get()))
}

const CERTIFICATION_FIELDS: &[u8] = &[0x8b, 2, 20, 0xf4, 0xf4, 0x80];

/// Read just the first three heads even for a malformed envelope. Accepting a
/// subsequent renewal cannot erase an identifiable invalid certification.
fn names_certification(mut bytes: &[u8]) -> bool {
    if let Some(tail) = bytes.strip_prefix(&[0x9f]) {
        bytes = tail;
    } else if head::read_argument(&mut bytes, head::ARRAY).is_none_or(|n| n < 2) {
        return false;
    }
    head::read_argument(&mut bytes, head::UNSIGNED) == Some(2)
        && head::read_argument(&mut bytes, head::UNSIGNED) == Some(20)
}

/// One bounded forward-only observation. Each complete item's bytes enter the
/// running prefix digest exactly once; snapshots preserve the digest state at
/// a prospective certification opener.
pub struct Stream<'a, P: Evidence> {
    policy: Policy<'a>,
    provider: &'a P,
    limits: Limits,
    initial: Limits,
    failure: Option<Error<TrustError>>,
    checkpoint: Option<Head>,
    checkpoint_seen: bool,
    checks: Checks,
    largest_item: usize,
    largest_evidence: u64,
    length: u64,
    items: u64,
    item: Vec<u8>,
    framer: BoundedStructuralFramer,
    prefix: Digests,
    opener: Option<(u64, Digests)>,
    pending: Option<Carrier>,
    after_commit: bool,
    opener_failure: Option<Error<TrustError>>,
    verified: Option<Head>,
    evidence: Option<Verified>,
}

purrdf_hash::debug_non_exhaustive!(['a, P: Evidence] Stream<'a, P> {length, items, verified, failure});

impl<'a, P: Evidence> Stream<'a, P> {
    /// Begin a verification under an externally selected policy.
    pub fn new(
        policy: Policy<'a>,
        limits: Limits,
        provider: &'a P,
    ) -> Result<Self, Error<TrustError>> {
        if policy.purpose.is_empty() || policy.purpose.len() > 255 {
            return Err(Error::Policy);
        }
        Ok(Self {
            policy,
            provider,
            initial: limits,
            limits,
            failure: None,
            checkpoint: None,
            checkpoint_seen: false,
            checks: Checks::default(),
            largest_item: 0,
            largest_evidence: 0,
            length: 0,
            items: 0,
            item: Vec::new(),
            framer: BoundedStructuralFramer::new(0, 1024),
            prefix: Digests::new(),
            opener: None,
            pending: None,
            after_commit: false,
            opener_failure: None,
            verified: None,
            evidence: None,
        })
    }

    /// Set an independently supplied minimum archival history before processing any input.
    pub fn with_checkpoint(mut self, checkpoint: Head) -> Result<Self, Error<TrustError>> {
        if self.length != 0 || self.failure.is_some() {
            return Err(Error::Policy);
        }
        self.checkpoint = Some(checkpoint);
        Ok(self)
    }

    /// Observe further bytes and preserve the first fatal failure for reporting.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), Error<TrustError>> {
        self.observe(bytes);
        match &self.failure {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    fn observe(&mut self, bytes: &[u8]) {
        if self.failure.is_some() {
            return;
        }
        if let Err(error) = self.consume(bytes) {
            if matches!(&error, Error::Retrospective(_)) {
                self.verified = None;
                self.evidence = None;
                self.checkpoint_seen = false;
            }
            self.failure = Some(error);
        }
    }

    fn consume(&mut self, mut bytes: &[u8]) -> Result<(), Error<TrustError>> {
        // Process the admitted prefix even when this caller supplies a larger chunk.
        // A whole reader and a fragmented reader retain the same authenticated head.
        let room = usize::try_from(self.limits.bytes - self.length).unwrap_or(usize::MAX);
        let excess = bytes.len() > room;
        bytes = &bytes[..room.min(bytes.len())];
        while !bytes.is_empty() {
            if self.item.is_empty() {
                self.items = self
                    .items
                    .checked_add(1)
                    .filter(|&n| n <= self.limits.items)
                    .ok_or(Error::Capacity)?;
            }
            // Three CBOR heads occupy at most 27 bytes. Read this prefix before
            // retaining either an ordinary item or a certification payload.
            let item_limit = if self.item.len() < 27 {
                self.limits.item_bytes.min(27)
            } else if names_certification(&self.item) {
                if !self.item.starts_with(CERTIFICATION_FIELDS)
                    || self.opener.as_ref().is_none_or(|(offset, _)| *offset == 0)
                {
                    return Err(Error::Carrier);
                }
                let size = head::read_argument(
                    &mut &self.item[CERTIFICATION_FIELDS.len()..],
                    head::UNSIGNED,
                )
                .ok_or(Error::Carrier)?;
                if self.limits.links == 0 || size > self.limits.evidence_bytes.min(1 << 20) {
                    return Err(Error::Capacity);
                }
                self.limits
                    .item_bytes
                    .min(77 + 2 * head::head_len(size) + size as usize)
            } else {
                self.limits.item_bytes
            };
            let room = item_limit.saturating_sub(self.item.len());
            if room == 0 {
                return Err(Error::Capacity);
            }
            let chunk = &bytes[..room.min(bytes.len())];
            let advance = self.framer.advance(chunk).map_err(|e| {
                self.length = self.framer.offset();
                match e.kind() {
                    DecodeErrorKind::Depth { .. } | DecodeErrorKind::TooLong => {
                        Error::StructureCapacity(e)
                    }
                    _ => Error::Structure(e),
                }
            })?;
            let (taken, done) = match advance {
                StructuralAdvance::Complete(n) => (n, true),
                _ => (chunk.len(), false),
            };
            let required = self.item.len() + taken;
            if self.item.capacity() < required {
                let target = required
                    .max(self.item.capacity().saturating_mul(2))
                    .min(item_limit);
                self.item
                    .try_reserve_exact(target - self.item.len())
                    .map_err(io::Error::other)?;
            }
            self.item.extend_from_slice(&chunk[..taken]);
            self.length += taken as u64;
            bytes = &bytes[taken..];
            if done {
                let mut item = std::mem::take(&mut self.item);
                self.largest_item = self.largest_item.max(item.len());
                self.complete(&item)?;
                self.prefix.update(&item);
                item.clear();
                self.item = item;
                self.framer.reset(self.length);
            }
        }
        if excess { Err(Error::Capacity) } else { Ok(()) }
    }

    fn complete(&mut self, raw: &[u8]) -> Result<(), Error<TrustError>> {
        let start = self.length - raw.len() as u64;
        let item = Item::first(raw)
            .map_err(Error::Structure)?
            .ok_or(Error::Framing)?;
        // Continue checking the original digests and signatures for diagnostics.
        // A later carrier cannot make a noncurrent prefix eligible for certification.
        let registry = opener_registry(item);
        match registry {
            Some(Err(cause)) => {
                self.opener_failure.get_or_insert(Error::Wire(cause));
            }
            Some(Ok(code)) if code != super::REGISTRY_VERSION => {
                self.opener_failure.get_or_insert(Error::Registry(code));
            }
            _ => {}
        }
        let readable = matches!(registry, Some(Ok(_)));
        if start == 0 && !readable {
            return Err(Error::Framing);
        }
        if let Some(c) = self.pending.take() {
            if raw != &c.expected[c.frame_end..] {
                return Err(Error::Carrier);
            }
            if let Some(accepted) = validate_payload(
                &c.expected[c.payload],
                (&c.prefix, c.start),
                (self.verified.as_ref(), self.evidence.as_ref()),
                self.policy,
                &mut self.limits,
                self.provider,
                &mut self.checks,
            )? {
                self.largest_evidence = self.largest_evidence.max(accepted.external_bytes);
                self.evidence = Some(accepted.evidence);
                self.verified = Some(Head {
                    sequence: accepted.sequence,
                    offset: c.start,
                    length: self.length - c.start,
                    sha512: Sha512::digest(&c.expected),
                    sha3_512: Sha3_512::digest(&c.expected),
                });
                if self.policy.mode == Mode::Archival && self.verified == self.checkpoint {
                    self.checkpoint_seen = true;
                }
            }
            self.after_commit = true;
            return Ok(());
        }
        if self.after_commit {
            if !readable {
                return Err(Error::Carrier);
            }
            self.after_commit = false;
        }
        let opener = self.opener.take();
        if raw == HEADER {
            self.opener = Some((start, self.prefix.clone()));
            return Ok(());
        }
        if !names_certification(raw) {
            return Ok(());
        }
        if !raw.starts_with(CERTIFICATION_FIELDS) {
            return Err(Error::Carrier);
        }
        let frame = item
            .frame()
            .map_err(Error::Structure)?
            .ok_or(Error::Carrier)?;
        let (offset, prefix) = opener
            .filter(|(offset, _)| *offset > 0)
            .ok_or(Error::Carrier)?;
        self.limits.links = self.limits.links.checked_sub(1).ok_or(Error::Capacity)?;
        let mut field = Fields::new(frame.field(FrameField::Payload));
        let payload = field.bytes()?;
        field.finish()?;
        if payload.len() as u64 > self.limits.evidence_bytes.min(1 << 20) {
            return Err(Error::Capacity);
        }
        self.largest_evidence = self.largest_evidence.max(payload.len() as u64);
        let expected = super::writer::certification_segment(payload)?;
        let frame_end = HEADER.len().checked_add(raw.len()).ok_or(Error::Capacity)?;
        if expected.get(HEADER.len()..frame_end) != Some(raw) {
            return Err(Error::Carrier);
        }
        let end = HEADER.len()
            + frame.start(FrameField::Payload)
            + frame.field(FrameField::Payload).len();
        let payload = end - payload.len()..end;
        self.pending = Some(Carrier {
            start: offset,
            prefix,
            payload,
            expected,
            frame_end,
        });
        Ok(())
    }

    /// Retain the previously established head after an invalid or torn successor.
    pub fn verified_head(&self) -> Option<&Head> {
        self.verified.as_ref()
    }

    /// Borrow the established evidence, including a torn suffix or the first fatal error.
    pub fn report(&self) -> Result<Report<&Verified>, Error<TrustError>> {
        Ok(self.describe(self.evidence.as_ref()))
    }

    fn describe<V>(&self, evidence: Option<V>) -> Report<V> {
        let suffix = if self.failure.is_none() && (!self.item.is_empty() || self.pending.is_some())
        {
            Suffix::Torn
        } else if self
            .verified
            .as_ref()
            .is_some_and(|h| h.offset.checked_add(h.length) == Some(self.length))
        {
            Suffix::Certified
        } else {
            Suffix::Uncertified
        };
        let checkpoint = match &self.checkpoint {
            None => CheckpointRelation::NotSupplied,
            pin if pin == &self.verified => CheckpointRelation::Exact,
            _ if self.checkpoint_seen => CheckpointRelation::Ancestor,
            _ => CheckpointRelation::Unseen,
        };
        let carrier_status = match (&self.failure, suffix, checkpoint) {
            (Some(error), _, _) => error.status(),
            (_, Suffix::Torn, _) => Status::Torn,
            (_, _, CheckpointRelation::Unseen) => Status::CheckpointMismatch,
            (_, _, _) if self.verified.is_none() => Status::Absent,
            (_, Suffix::Certified, _) => Status::Certified,
            (_, Suffix::Uncertified, _) => Status::UncertifiedSuffix,
        };
        let status = if carrier_status == Status::Certified && self.opener_failure.is_some() {
            Status::Invalid
        } else {
            carrier_status
        };
        Report {
            carrier_status,
            status,
            checkpoint,
            requested_checkpoint: self.checkpoint.clone(),
            checks: self.checks,
            failure: self.failure.clone().or_else(|| {
                self.opener_failure
                    .clone()
                    .filter(|_| status == Status::Invalid)
            }),
            head: self.verified.clone(),
            evidence,
            length: self.length,
            suffix,
        }
    }

    /// Move the latest evidence and retained diagnostic into an owned report.
    pub fn into_report(mut self) -> Report {
        let evidence = self.evidence.take();
        self.describe(evidence)
    }

    /// Finish a registry 3 input at a complete item boundary for preparing a new link.
    ///
    /// # Errors
    /// Returns the first fatal observation error, a registry mismatch, incomplete
    /// framing, a missing checkpoint or an allocation failure.
    pub fn into_prefix(self) -> Result<Prefix, Error<TrustError>> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if let Some(error) = self.opener_failure {
            return Err(error);
        }
        let r = self.describe::<()>(None);
        if r.suffix == Suffix::Torn
            || r.checkpoint == CheckpointRelation::Unseen
            || self.length == 0
        {
            return Err(Error::Framing);
        }
        let mut purpose = String::new();
        purpose
            .try_reserve_exact(self.policy.purpose.len())
            .map_err(io::Error::other)?;
        purpose.push_str(self.policy.purpose);
        Ok(Prefix {
            policy_archive: self.policy.archive,
            verification_time: self.policy.verification_time,
            consumed: Usage {
                items: self.items,
                links: self.initial.links - self.limits.links,
                crls: self.initial.crls - self.limits.crls,
                largest_evidence: self.largest_evidence,
                crypto_operations: self.initial.crypto_operations - self.limits.crypto_operations,
            },
            purpose,
            mode: self.policy.mode,
            length: self.length,
            digests: self.prefix,
            previous: r.head,
            previous_evidence: self.evidence,
            largest_item: self.largest_item,
        })
    }
}

/// Verify an immutable whole file with the same mechanism as a forward read.
pub fn verify<P: Evidence>(
    bytes: &[u8],
    policy: Policy<'_>,
    limits: Limits,
    provider: &P,
) -> Result<Report, Error<TrustError>> {
    let mut stream = Stream::new(policy, limits, provider)?;
    stream.feed(bytes)?;
    Ok(stream.into_report())
}

/// Observe a whole file and return the first failure together with its retained
/// evidence and checkpoint relation. Both whole and streamed readers use the same walk.
pub fn inspect<P: Evidence>(
    bytes: &[u8],
    policy: Policy<'_>,
    limits: Limits,
    provider: &P,
    checkpoint: Option<Head>,
) -> Result<Report, Error<TrustError>> {
    let mut stream = Stream::new(policy, limits, provider)?;
    stream.checkpoint = checkpoint;
    stream.observe(bytes);
    Ok(stream.into_report())
}

impl Prefix {
    /// Construct the complete segment off-sink. Recheck the supplied CMS,
    /// timestamp and statement under the selected policy before returning bytes.
    pub fn certify<P: Evidence>(
        &self,
        roles: Roles,
        evidence: &SignedEvidence<'_>,
        limits: Limits,
        provider: &P,
    ) -> Result<Vec<u8>, Error<TrustError>> {
        let mut limits = limits;
        limits.links = limits
            .links
            .checked_sub(self.consumed.links)
            .ok_or(Error::Capacity)?;
        limits.crls = limits
            .crls
            .checked_sub(self.consumed.crls)
            .ok_or(Error::Capacity)?;
        if self.consumed.largest_evidence > limits.evidence_bytes {
            return Err(Error::Capacity);
        }
        limits.crypto_operations = limits
            .crypto_operations
            .checked_sub(self.consumed.crypto_operations)
            .ok_or(Error::Capacity)?;
        if limits.links == 0
            || self
                .consumed
                .items
                .checked_add(3)
                .is_none_or(|n| n > limits.items)
            || evidence.crls.len() as u64 > limits.crls.min(16)
        {
            return Err(Error::Capacity);
        }
        let count = 1 + usize::from(self.mode == Mode::Archival);
        if evidence.signatures.len() != count
            || evidence.stamp.is_some() != (self.mode == Mode::Archival)
        {
            return Err(Error::Policy);
        }
        let archival = self.mode == Mode::Archival;
        if !archival && !evidence.crls.is_empty() {
            return Err(Error::Policy);
        }
        // Aligned status is acquired once during validation and charged before use.
        let crls = evidence.crls.len() as u64;
        if crls > limits.crls.min(16)
            || limits.crypto_operations
                < verification_work(archival, crls, archival && self.previous.is_some())
        {
            return Err(Error::Capacity);
        }
        let s = self.encode_statement(roles)?;
        let mut size = 1
            + head::head_len(evidence.signatures.len() as u64)
            + 2
            + head::head_len(evidence.crls.len() as u64);
        for bytes in std::iter::once(s.as_slice())
            .chain(evidence.signatures.iter().chain(evidence.crls).copied())
            .chain(evidence.stamp)
        {
            size = size
                .checked_add(head::head_len(bytes.len() as u64))
                .and_then(|n| n.checked_add(bytes.len()))
                .ok_or(Error::Capacity)?;
        }
        if size > 1 << 20 || size as u64 > limits.evidence_bytes {
            return Err(Error::Capacity);
        }
        // The only variable-length carrier fields are decoded_length and the payload bstr.
        let empty = super::writer::certification_segment(&[])?;
        let frame = Item::first(&empty[HEADER.len()..])
            .map_err(|_| Error::Framing)?
            .ok_or(Error::Framing)?;
        let extra = size + 2 * (head::head_len(size as u64) - 1);
        let commit_size = empty.len() - HEADER.len() - frame.bytes().len();
        if limits.item_bytes
            < self
                .largest_item
                .max(commit_size)
                .max(frame.bytes().len() + extra)
            || self
                .length
                .checked_add((empty.len() + extra) as u64)
                .is_none_or(|n| n > limits.bytes)
        {
            return Err(Error::Capacity);
        }
        let mut payload = Vec::new();
        payload.try_reserve_exact(size).map_err(io::Error::other)?;
        head::write_head(&mut payload, head::ARRAY, 4)?;
        head::write_bytes(&mut payload, &s)?;
        byte_list(&mut payload, evidence.signatures)?;
        if let Some(stamp) = evidence.stamp {
            payload.write_all(&[0x82, 2])?;
            head::write_bytes(&mut payload, stamp)?;
        } else {
            payload.write_all(&[0x81, 1])?;
        }
        byte_list(&mut payload, evidence.crls)?;
        if payload.len() > 1 << 20 || payload.len() as u64 > limits.evidence_bytes {
            return Err(Error::Capacity);
        }
        let bytes = super::writer::certification_segment(&payload)?;
        if self
            .length
            .checked_add(bytes.len() as u64)
            .is_none_or(|n| n > limits.bytes)
        {
            return Err(Error::Capacity);
        }
        validate_payload(
            &payload,
            (&self.digests, self.length),
            (self.previous.as_ref(), self.previous_evidence.as_ref()),
            Policy {
                mode: self.mode,
                archive: self.policy_archive,
                purpose: &self.purpose,
                verification_time: self.verification_time,
            },
            &mut limits,
            provider,
            &mut Checks::default(),
        )?;
        Ok(bytes)
    }
}
