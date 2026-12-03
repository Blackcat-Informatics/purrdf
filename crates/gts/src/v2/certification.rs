// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact-byte GTS certification. The caller selects the archive, trust policy and
//! expected latest head. Content bytes and predecessor references are checked by
//! the engine. PKI validation and signing use the host's explicit evidence provider.

use purrdf_hash::{sha2::Sha512, sha3::Sha3_512};
use purrdf_lex::cbor::{StructuralAdvance, StructuralFramer, head};
use std::io::{self, Write};

mod cms;
mod slh;

use super::fields::Fields;
use super::snapshot::transport::HEADER;
use super::{FrameField, Header, Item, MalformedReason, WireError};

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
    /// Maximum sum of encoded certification payloads, including CMS and CRLs.
    pub evidence_bytes: u64,
    /// Maximum total number of presented revocation lists.
    pub crls: u64,
    /// Maximum aggregate CMS and timestamp validations.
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
    /// Complete subsequent bytes have no accepted certification.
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
    /// Whole UTC seconds relative to the Unix epoch.
    pub seconds: i64,
    /// Canonical ASCII decimal fraction without a point or trailing zeroes.
    pub fraction: Vec<u8>,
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
}

/// Evidence available after observing the selected bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// Last accepted link for the selected archive and purpose.
    pub head: Option<Head>,
    /// Per-algorithm evidence for this head.
    pub evidence: Option<Verified>,
    /// The extent of the input.
    pub length: u64,
    /// Relation of the remaining bytes to the last accepted link.
    pub suffix: Suffix,
}

impl Report {
    /// Check both the externally pinned head and the complete observed extent.
    pub fn matches_checkpoint(&self, expected: &Head) -> bool {
        self.suffix == Suffix::Certified && self.head.as_ref() == Some(expected)
    }
}

/// Error returned by framing, integrity, trust or resource checks.
#[derive(Debug)]
pub enum Error<E> {
    /// The host's cryptographic or historical validation failed.
    Evidence(E),
    /// The certified identity, CMS encoding, digest or signature did not match the required role.
    Signer(CmsSuite),
    /// Malformed timestamp token, generation time or message imprint.
    Timestamp,
    /// A revision, signing policy or critical timestamp extension is unsupported.
    Unsupported,
    /// Invalid ASN.1 DER evidence.
    Der,
    /// Input is outside the caller's resource limits.
    Capacity,
    /// Allocation or serialization failed.
    Io(io::Error),
    /// A certification field violates its CBOR grammar.
    Wire(WireError),
    /// The top-level CBOR stream is malformed or is not GTS v2.
    Framing,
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
            Self::Evidence(cause) => write!(f, "certification trust validation failed ({cause})"),
            Self::Signer(suite) => write!(f, "invalid detached CMS signature for {suite:?}"),
            Self::Unsupported => f.write_str(
                "unsupported certification revision, signing policy or timestamp extension",
            ),
            Self::Timestamp => {
                f.write_str("invalid timestamp token, generation time or evidence imprint")
            }
            Self::Der => f.write_str("invalid ASN.1 DER evidence"),
            Self::Capacity => f.write_str("certification work exceeds the selected limits"),
            Self::Io(cause) => write!(f, "certification processing failed ({cause})"),
            Self::Wire(cause) => write!(f, "invalid certification CBOR ({cause})"),
            Self::Framing => f.write_str("invalid GTS certification stream framing"),
            Self::Carrier => f.write_str("invalid certification carrier"),
            Self::Policy => f.write_str("invalid certification policy or role assignment"),
            Self::Predecessor => f.write_str("certification predecessor or sequence mismatch"),
            Self::Digest(which) => write!(f, "certified {which:?} digest mismatch"),
            Self::Extent => f.write_str("certified prefix length mismatch"),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for Error<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Evidence(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Wire(e) => Some(e),
            _ => None,
        }
    }
}

impl<E> From<WireError> for Error<E> {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

impl<E> From<io::Error> for Error<E> {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// An implementation uses its own trust anchors, historical policy and key
/// grants. Presented certificates and CRLs are untrusted until validated.
pub trait Evidence {
    /// Native provider error retained on refusal.
    type Error;
    /// Validate a DER RFC 3161 TimeStampToken, its TSA authority, policy and
    /// SHA-512 message imprint at the supplied generation time. Return the
    /// exact verified TSA certificate to check key separation and TSA name.
    fn timestamp(&self, evidence: TimestampEvidence<'_>) -> Result<&[u8], Self::Error>;
    /// Resolve the independently authorized DER end-entity certificate for this
    /// scope and role. Verify its trust path, lifetime and revocation at the
    /// evidenced time. The engine verifies the pin, CMS and signature with
    /// this certificate before accepting the link.
    fn signer(&self, input: SignerEvidence<'_>) -> Result<&[u8], Self::Error>;
}

/// Timestamp data whose authority the host must establish.
#[derive(Debug)]
pub struct TimestampEvidence<'a> {
    /// Detached caller-selected grant scope.
    pub scope: Policy<'a>,
    /// Exact DER RFC 3161 token.
    pub token: &'a [u8],
    /// SHA-512 imprint already matched to the signed evidence record.
    pub imprint: &'a [u8; 64],
    /// Expected policy must match these DER OBJECT IDENTIFIER contents.
    pub policy_oid: &'a [u8],
    /// Claimed generation time in Unix seconds, authenticated by the provider.
    pub time: i64,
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
    /// Timestamp token's authenticated time. Aligned signing uses caller policy time.
    pub time: Option<i64>,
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
    previous_time: Option<GenerationTime>,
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

fn put_rows(out: &mut Vec<u8>, first: &[u8; 64], second: Option<&[u8; 64]>) -> io::Result<()> {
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
        let mut out = Vec::new();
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
        Ok(out)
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
    evidence_bytes: u64,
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

fn validate_payload<P: Evidence>(
    payload: &[u8],
    prefix: &Digests,
    start: u64,
    previous: (Option<&Head>, Option<&GenerationTime>),
    policy: Policy<'_>,
    limits: &mut Limits,
    provider: &P,
) -> Result<Option<(u64, Verified)>, Error<P::Error>> {
    let mut f = Fields::new(payload);
    f.record(4)?;
    let statement = f.bytes()?;
    let s = decode_statement(statement)?;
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
    if s.archive != &policy.archive || s.purpose != policy.purpose || s.mode != policy.mode {
        return Ok(None);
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
    let (sha2, sha3) = prefix.values();
    if s.length != start {
        return Err(Error::Extent);
    }
    if s.sha512 != &sha2 {
        return Err(Error::Digest(DigestAlgorithm::Sha512));
    }
    if s.sha3.is_some_and(|expected| expected != &sha3) {
        return Err(Error::Digest(DigestAlgorithm::Sha3_512));
    }
    let mut digests = vec![(DigestAlgorithm::Sha512, sha2)];
    if archival {
        digests.push((DigestAlgorithm::Sha3_512, sha3));
    }
    let mut signers = Vec::with_capacity(signatures.len());
    let work = signatures.len() as u64 + u64::from(token.is_some());
    limits.crypto_operations = limits
        .crypto_operations
        .checked_sub(work)
        .ok_or(Error::Capacity)?;
    for der in signatures.iter().chain(&crls).copied().chain(token) {
        cms::bounded(der)?;
    }
    let ts = if let Some(token) = token {
        let imprint = timestamp_imprint(statement, &signatures, &crls);
        let cms::Timestamp {
            policy: policy_oid,
            seconds: time,
            fraction,
            name,
        } = cms::timestamp(token, &imprint)?;
        if time > policy.verification_time
            || (time == policy.verification_time && !fraction.is_empty())
        {
            return Err(Error::Timestamp);
        }
        let cert = provider
            .timestamp(TimestampEvidence {
                scope: policy,
                token,
                imprint: &imprint,
                policy_oid,
                time,
                crls: &crls,
            })
            .map_err(Error::Evidence)?;
        if cert.len() > 1 << 20 {
            return Err(Error::Capacity);
        }
        cms::bounded(cert)?;
        let key = cms::tsa_key(cert, name).ok_or(Error::Timestamp)?;
        let timestamp = GenerationTime {
            seconds: time,
            fraction: super::fields::copy_bytes(fraction).map_err(io::Error::other)?,
        };
        if previous.1.is_some_and(|prior| &timestamp < prior) {
            return Err(Error::Timestamp);
        }
        Some((timestamp, key))
    } else {
        None
    };
    let time = ts.as_ref().map(|(time, _)| time.seconds);
    let suite = if archival {
        CmsSuite::MlDsa87Shake256
    } else {
        CmsSuite::MlDsa87Sha512
    };
    for (cms, (suite, certificate)) in signatures.iter().zip(
        std::iter::once((suite, &s.roles.ml)).chain(
            s.roles
                .slh
                .as_ref()
                .map(|pin| (CmsSuite::SlhDsaSha2_256s, pin)),
        ),
    ) {
        let cert = provider
            .signer(SignerEvidence {
                policy,
                sequence: s.sequence,
                suite,
                certificate,
                statement,
                cms,
                time,
                crls: &crls,
            })
            .map_err(Error::Evidence)?;
        if cert.len() > 1 << 20 {
            return Err(Error::Capacity);
        }
        cms::bounded(cert)?;
        let key = cms::verify(suite, cms, cert, certificate, statement)?;
        if ts.as_ref().is_some_and(|(_, tsa)| *tsa == key) {
            return Err(Error::Policy);
        }
        signers.push(Signer {
            suite,
            certificate: *certificate,
        });
    }
    Ok(Some((
        s.sequence,
        Verified {
            digests,
            signers,
            timestamp: ts.map(|(t, _)| t),
        },
    )))
}

fn valid_opener(item: Item<'_>) -> bool {
    match item.bytes() {
        [0x87, 1, ..] => Header::decode(item).is_ok(),
        [0x8b, 5, ..] => Header::decode_resync_with_stored(item).is_ok_and(|(header, stored)| {
            header
                .identifier()
                .is_none_or(|computed| computed == stored)
        }),
        _ => false,
    }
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
    retired: bool,
    length: u64,
    items: u64,
    item: Vec<u8>,
    framer: StructuralFramer,
    prefix: Digests,
    opener: Option<(u64, Digests)>,
    pending: Option<Carrier>,
    after_commit: bool,
    verified: Option<Head>,
    evidence: Option<Verified>,
}

purrdf_hash::debug_non_exhaustive!(['a, P: Evidence] Stream<'a, P> {length, items, verified, retired});

impl<'a, P: Evidence> Stream<'a, P> {
    /// Begin a verification under an externally selected policy.
    pub fn new(
        policy: Policy<'a>,
        limits: Limits,
        provider: &'a P,
    ) -> Result<Self, Error<P::Error>> {
        if policy.purpose.is_empty() || policy.purpose.len() > 255 {
            return Err(Error::Policy);
        }
        Ok(Self {
            policy,
            provider,
            initial: limits,
            limits,
            retired: false,
            length: 0,
            items: 0,
            item: Vec::new(),
            framer: StructuralFramer::new(0),
            prefix: Digests::new(),
            opener: None,
            pending: None,
            after_commit: false,
            verified: None,
            evidence: None,
        })
    }

    /// Observe the next bytes. A failure permanently invalidates this session.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), Error<P::Error>> {
        if self.retired {
            return Err(Error::Framing);
        }
        let result = self.consume(bytes);
        if result.is_err() {
            self.retired = true;
        }
        result
    }

    fn consume(&mut self, mut bytes: &[u8]) -> Result<(), Error<P::Error>> {
        if self
            .length
            .checked_add(bytes.len() as u64)
            .is_none_or(|n| n > self.limits.bytes)
        {
            return Err(Error::Capacity);
        }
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
            let advance = self.framer.advance(chunk).map_err(|_| Error::Framing)?;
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
                self.complete(&item)?;
                self.prefix.update(&item);
                item.clear();
                self.item = item;
                self.framer.reset(self.length);
            }
        }
        Ok(())
    }

    fn complete(&mut self, raw: &[u8]) -> Result<(), Error<P::Error>> {
        let start = self.length - raw.len() as u64;
        let item = Item::first(raw)
            .map_err(|_| Error::Framing)?
            .ok_or(Error::Framing)?;
        if start == 0 && !valid_opener(item) {
            return Err(Error::Framing);
        }
        if let Some(c) = self.pending.take() {
            if raw != &c.expected[c.frame_end..] {
                return Err(Error::Carrier);
            }
            if let Some((sequence, evidence)) = validate_payload(
                &c.expected[c.payload],
                &c.prefix,
                c.start,
                (
                    self.verified.as_ref(),
                    self.evidence.as_ref().and_then(|e| e.timestamp.as_ref()),
                ),
                self.policy,
                &mut self.limits,
                self.provider,
            )? {
                self.evidence = Some(evidence);
                self.verified = Some(Head {
                    sequence,
                    offset: c.start,
                    length: self.length - c.start,
                    sha512: Sha512::digest(&c.expected),
                    sha3_512: Sha3_512::digest(&c.expected),
                });
            }
            self.after_commit = true;
            return Ok(());
        }
        if self.after_commit {
            if !valid_opener(item) {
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
            .map_err(|_| Error::Framing)?
            .ok_or(Error::Carrier)?;
        let (offset, prefix) = opener
            .filter(|(offset, _)| *offset > 0)
            .ok_or(Error::Carrier)?;
        self.limits.links = self.limits.links.checked_sub(1).ok_or(Error::Capacity)?;
        let mut field = Fields::new(frame.field(FrameField::Payload));
        let payload = field.bytes()?;
        field.finish()?;
        self.limits.evidence_bytes = self
            .limits
            .evidence_bytes
            .checked_sub(payload.len() as u64)
            .ok_or(Error::Capacity)?;
        if payload.len() > 1 << 20 {
            return Err(Error::Capacity);
        }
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

    /// Produce a result even for an incomplete final link. A fatal error from
    /// an earlier feed is preserved as refusal to use this session.
    pub fn report(&self) -> Result<Report, Error<P::Error>> {
        if self.retired {
            return Err(Error::Framing);
        }
        let suffix = if !self.item.is_empty() || self.pending.is_some() {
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
        Ok(Report {
            head: self.verified.clone(),
            evidence: self.evidence.clone(),
            length: self.length,
            suffix,
        })
    }

    /// Finish an input at a complete item boundary for preparing a new link.
    pub fn into_prefix(self) -> Result<Prefix, Error<P::Error>> {
        let r = self.report()?;
        if r.suffix == Suffix::Torn || self.length == 0 {
            return Err(Error::Framing);
        }
        Ok(Prefix {
            policy_archive: self.policy.archive,
            verification_time: self.policy.verification_time,
            consumed: Usage {
                items: self.items,
                links: self.initial.links - self.limits.links,
                crls: self.initial.crls - self.limits.crls,
                evidence_bytes: self.initial.evidence_bytes - self.limits.evidence_bytes,
                crypto_operations: self.initial.crypto_operations - self.limits.crypto_operations,
            },
            purpose: self.policy.purpose.to_owned(),
            mode: self.policy.mode,
            length: self.length,
            digests: self.prefix,
            previous: r.head,
            previous_time: r.evidence.and_then(|e| e.timestamp),
        })
    }
}

/// Verify an immutable whole file with the same mechanism as a forward read.
pub fn verify<P: Evidence>(
    bytes: &[u8],
    policy: Policy<'_>,
    limits: Limits,
    provider: &P,
) -> Result<Report, Error<P::Error>> {
    let mut stream = Stream::new(policy, limits, provider)?;
    stream.feed(bytes)?;
    stream.report()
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
    ) -> Result<Vec<u8>, Error<P::Error>> {
        let mut limits = limits;
        limits.links = limits
            .links
            .checked_sub(self.consumed.links)
            .ok_or(Error::Capacity)?;
        limits.crls = limits
            .crls
            .checked_sub(self.consumed.crls)
            .ok_or(Error::Capacity)?;
        limits.evidence_bytes = limits
            .evidence_bytes
            .checked_sub(self.consumed.evidence_bytes)
            .ok_or(Error::Capacity)?;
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
        if limits.crypto_operations < count as u64 + u64::from(evidence.stamp.is_some()) {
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
        if limits.item_bytes < commit_size.max(frame.bytes().len() + extra)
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
            &self.digests,
            self.length,
            (self.previous.as_ref(), self.previous_time.as_ref()),
            Policy {
                mode: self.mode,
                archive: self.policy_archive,
                purpose: &self.purpose,
                verification_time: self.verification_time,
            },
            &mut limits,
            provider,
        )?;
        Ok(bytes)
    }
}
