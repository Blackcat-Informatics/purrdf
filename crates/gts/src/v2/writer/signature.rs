// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::fmt;
use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::{
    Buffer, Digest, FrameType, SegmentWriteError, SegmentWriter, write_commit_content,
    write_frame_body,
};
use crate::cose::{SigningKeyRef, composite};
use crate::mldsa65;
use crate::v2::signature::{COMPOSITE, SignatureRecord, key_identifier, signature_message};
use crate::v2::snapshot::{
    MAX_AUTHORITY_FRAME, SnapshotAssertion, SnapshotError, SnapshotLocation,
};
use crate::v2::{HeldKey, SignatureInputs, SignatureStatus};

/// Randomness for composite authorship. Pass a caller-owned random source to
/// a signing API for hedged ML-DSA. Select deterministic output explicitly.
pub enum CompositeSigning<'a> {
    /// Hedge each signature with the host source configured on its signing key.
    KeyRandomness,
    /// Obtain a fresh 32-byte randomizer for each signature.
    Hedged(&'a mut dyn crate::writer::RandomnessProvider),
    /// FIPS 204 deterministic signing for reproducible vectors.
    Deterministic,
}
purrdf_hash::debug_non_exhaustive!(['a] CompositeSigning<'a> {});
impl<'a, P: crate::writer::RandomnessProvider> From<&'a mut P> for CompositeSigning<'a> {
    fn from(rng: &'a mut P) -> Self {
        Self::Hedged(rng)
    }
}

/// Failure preparing a signature list before a commit is appended.
#[derive(Debug)]
#[non_exhaustive]
pub enum SignatureWriteError {
    /// The supplied key has no GTS v2 signature algorithm.
    UnsupportedKey,
    /// The host could not supply a fresh randomizer.
    Randomness(crate::writer::RandomnessError),
    /// The same algorithm and public key were supplied twice.
    DuplicateKey {
        /// GTS registry algorithm code.
        algorithm: u64,
        /// Identity of the duplicated key.
        key_id: Digest,
    },
    /// The frame or signature bytes could not be staged.
    Preparation(io::Error),
    /// The native signing operation failed.
    Signing(composite::Error),
    /// The native self-verification operation could not complete.
    Verification(mldsa65::Error),
    /// The new signature failed the wire verification policy.
    Rejected(SignatureStatus),
}

impl fmt::Display for SignatureWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Randomness(error) => {
                write!(f, "could not obtain composite signing randomness ({error})")
            }
            Self::UnsupportedKey => {
                f.write_str("GTS v2 signing requires an ML-DSA-65 and Ed25519 composite key")
            }
            Self::DuplicateKey { algorithm, key_id } => write!(
                f,
                "duplicate GTS signature key {} for algorithm {algorithm}",
                purrdf_hash::hex::encode(key_id)
            ),
            Self::Preparation(error) => {
                write!(f, "could not prepare the signed GTS frame ({error})")
            }
            Self::Signing(error) => write!(f, "could not sign the GTS frame ({error})"),
            Self::Verification(error) => {
                write!(f, "could not verify the GTS frame signature ({error})")
            }
            Self::Rejected(status) => {
                write!(f, "GTS frame signature self-check returned {status:?}")
            }
        }
    }
}

purrdf_lex::error_source!(SignatureWriteError {
    Randomness,
    Preparation,
    Signing,
    Verification
});

impl thin_rust_error::StructuredError for SignatureWriteError {
    thin_rust_error::error_visit! {
        Randomness(cause) => "gts-v2-randomness" {"cause" => Cause(cause)},
        UnsupportedKey => "gts-v2-signature-unsupported-key" {},
        DuplicateKey { algorithm, key_id } => "gts-v2-duplicate-signing-key" {
            "algorithm" => Unsigned(u128::from(*algorithm)), "key_id" => Bytes(key_id),
        },
        Preparation(cause) => "gts-v2-signature-preparation" { "cause" => Cause(cause) },
        Signing(cause) => "gts-v2-signing-operation" { "cause" => Cause(cause) },
        Verification(cause) => "gts-v2-signature-check-operation" { "cause" => Cause(cause) },
        Rejected(status) => "gts-v2-signature-self-check" { "status" => Record(status) },
    }
}

thin_rust_error::variant_from!(SignatureWriteError {
    Preparation(io::Error), Signing(composite::Error), Verification(mldsa65::Error),
});
thin_rust_error::variant_from!(SegmentWriteError { Signature(SignatureWriteError) });

impl<W: Write> SegmentWriter<W> {
    // P12 statements sign their ordinary, complete blob directly. Stage
    // the frame and self-check its signature before appending any bytes.
    pub(in crate::v2) fn attest_blob(
        &mut self,
        bytes: &[u8],
        key: &composite::SigningKey,
        mode: CompositeSigning<'_>,
    ) -> Result<super::ValueName, SegmentWriteError> {
        let name = super::ValueName::of(bytes);
        let previous = self.append_head()?;
        let mut body = Buffer::default();
        let identifier = write_frame_body(&mut body, &previous, FrameType::Blob, bytes, |out| {
            super::write_blob_content(out, &name.digest, None)
        })?;
        let records = prepare_signatures(
            &[SigningKeyRef::Composite(key)],
            &self.opener,
            &identifier,
            mode,
        )?;
        self.append_with(FrameType::Blob, |out, _| {
            out.write_all(&body.0)?;
            out.write_all(&records.0)?;
            Ok(identifier)
        })?;
        self.retain_blob(name, true, None)?;
        Ok(name)
    }

    /// Append a commit with individually self-verified composite signatures.
    ///
    /// Supply dedicated component keys for composite signers. The signature
    /// records are written in deterministic order. An empty signer list
    /// writes an unsigned commit.
    /// # Errors
    /// A preparation failure leaves the current head and sink intact. A
    /// failed sink write prevents further appends.
    pub fn add_signed_commit(
        &mut self,
        signers: &[SigningKeyRef<'_>],
    ) -> Result<Digest, SegmentWriteError> {
        self.add_signed_commit_with_mode(signers, CompositeSigning::KeyRandomness)
    }

    /// Sign with the supplied ML-DSA mode. The caller can supply a fresh
    /// randomizer per signature or explicitly request deterministic signing.
    ///
    /// # Errors
    /// Propagates the same preparation and output failures as [`Self::add_signed_commit`],
    /// including failure of the supplied randomizer.
    pub fn add_signed_commit_with_mode<'a>(
        &mut self,
        signers: &[SigningKeyRef<'_>],
        mode: impl Into<CompositeSigning<'a>>,
    ) -> Result<Digest, SegmentWriteError> {
        if signers.is_empty() {
            return self.add_commit();
        }

        let predecessor = self.append_head()?;
        let commit = SignedCommit::prepare(
            &self.opener,
            &predecessor,
            &self.range,
            signers,
            mode.into(),
        )?;
        self.append_with(FrameType::Commit, |sink, _| {
            sink.write_all(commit.body())?;
            sink.write_all(commit.signatures())?;
            Ok(commit.identifier)
        })
    }
}

pub(super) struct SignedCommit {
    pub(super) identifier: Digest,
    body: [u8; 121],
    body_length: usize,
    signatures: Buffer,
}

impl SignedCommit {
    pub(super) fn prepare(
        opener: &Digest,
        predecessor: &Digest,
        range: &crate::v2::Range,
        signers: &[SigningKeyRef<'_>],
        mode: CompositeSigning<'_>,
    ) -> Result<Self, SegmentWriteError> {
        let count = range.count().get() - 1;
        let root = range.root();
        // Even the longest count occupies nine bytes. With fixed digests and
        // an empty payload, the frame body ends within 121 bytes.
        let mut body = [0; 121];
        let mut tail = body.as_mut_slice();
        let identifier = write_frame_body(&mut tail, predecessor, FrameType::Commit, &[], |out| {
            write_commit_content(out, count, &root)
        })
        .map_err(SignatureWriteError::Preparation)?;
        let remaining = tail.len();
        let signatures = prepare_signatures(signers, opener, &identifier, mode)?;
        Ok(Self {
            body_length: body.len() - remaining,
            body,
            identifier,
            signatures,
        })
    }

    pub(super) fn body(&self) -> &[u8] {
        &self.body[..self.body_length]
    }

    pub(super) fn signatures(&self) -> &[u8] {
        &self.signatures.0
    }
}

struct Signer<'a> {
    key_id: Digest,
    key: &'a composite::SigningKey,
}

impl<'a> Signer<'a> {
    fn from_key(key: SigningKeyRef<'a>) -> Result<Self, SignatureWriteError> {
        let SigningKeyRef::Composite(key) = key else {
            return Err(SignatureWriteError::UnsupportedKey);
        };
        Ok(Self {
            key_id: key_identifier(COMPOSITE, &key.verifying_key().to_bytes()),
            key,
        })
    }

    fn sign(
        &self,
        header: &Digest,
        frame: &Digest,
        output: &mut Buffer,
        mode: &mut CompositeSigning<'_>,
    ) -> Result<(), SignatureWriteError> {
        let message = signature_message(COMPOSITE, &self.key_id, header, frame);
        let mut rnd = purrdf_hash::SecretArray::new([0; 32]);
        match mode {
            CompositeSigning::KeyRandomness => self.key.fill_randomizer(&mut rnd),
            CompositeSigning::Hedged(rng) => rng.fill_randomizer(&mut rnd),
            CompositeSigning::Deterministic => Ok(()),
        }
        .map_err(SignatureWriteError::Randomness)?;
        let sig = self.key.sign_hedged(&message, &rnd)?;
        self.verify_record(
            header,
            frame,
            &self.key.verifying_key().to_bytes(),
            &sig.to_bytes(),
            output,
        )
    }

    fn verify_record(
        &self,
        header: &Digest,
        frame: &Digest,
        public_key: &[u8],
        value: &[u8],
        output: &mut Buffer,
    ) -> Result<(), SignatureWriteError> {
        let held = HeldKey {
            key_id: self.key_id,
            algorithm: COMPOSITE,
            public_key,
        };
        let record = SignatureRecord {
            algorithm: COMPOSITE,
            key_id: &self.key_id,
            value,
        };
        let status = SignatureInputs::verify_held(&[held], &record, header, frame)?;
        if status != SignatureStatus::Valid {
            return Err(SignatureWriteError::Rejected(status));
        }
        head::write_head(output, head::ARRAY, 3)?;
        head::write_head(output, head::UNSIGNED, COMPOSITE)?;
        head::write_bytes(output, &self.key_id)?;
        head::write_bytes(output, value)?;
        Ok(())
    }
}

/// Signed plain authority frame, ready for either kind of segment.
pub(in crate::v2) struct PreparedAuthority {
    pub(in crate::v2) bytes: Buffer,
    pub(in crate::v2) decoded: u64,
    pub(in crate::v2) digest: Digest,
    pub(in crate::v2) identifier: Digest,
}

pub(in crate::v2) fn prepare_snapshot_authority(
    assertion: SnapshotAssertion<'_>,
    key: SigningKeyRef<'_>,
    header: &Digest,
    predecessor: &Digest,
    max_decoded: u64,
    mut mode: CompositeSigning<'_>,
) -> Result<PreparedAuthority, SnapshotError> {
    use crate::v2::snapshot::SnapshotRole;

    let signer = Signer::from_key(key).map_err(SegmentWriteError::from)?;
    let mut payload = Buffer::default();
    payload.write_all(&[0x82, SnapshotRole::Authority as u8])?;
    match assertion {
        SnapshotAssertion::Derivation(d) => d.write_statement(&signer.key_id, &mut payload)?,
        SnapshotAssertion::Checkpoint(c) => c.write_statement(&signer.key_id, &mut payload)?,
    }
    let decoded = payload.0.len() as u64;
    if decoded > max_decoded {
        return Err(SnapshotError::Capacity);
    }
    let mut frame = Buffer::default();
    let (digest, identifier) = super::snapshot_frame_body(&mut frame, predecessor, &payload.0)?;
    frame.write_all(&[0x81])?;
    signer
        .sign(header, &identifier, &mut frame, &mut mode)
        .map_err(SegmentWriteError::from)?;
    if frame.len() > MAX_AUTHORITY_FRAME {
        return Err(SnapshotError::Extent);
    }
    Ok(PreparedAuthority {
        bytes: frame,
        decoded,
        digest,
        identifier,
    })
}

impl<W: Write> SegmentWriter<W> {
    /// Embed a plain P10 assertion signed for this opener and the current head.
    /// The returned frame location uses the origin of [`Self::position`].
    /// The frame participates in ordinary parity and commit cadence. Use
    /// [`Self::add_commit`] to commit a pending range explicitly.
    ///
    /// # Errors
    /// Returns a signing, extent, allocation or segment write error. A writer
    /// whose closing index cannot cover a snapshot refuses the frame.
    /// A failed sink write prevents further appends.
    pub fn add_snapshot_assertion<'a>(
        &mut self,
        assertion: SnapshotAssertion<'_>,
        key: SigningKeyRef<'_>,
        mode: impl Into<CompositeSigning<'a>>,
    ) -> Result<SnapshotLocation, SnapshotError> {
        let predecessor = self.append_head()?;
        let frame = prepare_snapshot_authority(
            assertion,
            key,
            &self.opener,
            &predecessor,
            MAX_AUTHORITY_FRAME as u64,
            mode.into(),
        )?;
        let location = SnapshotLocation {
            digest: frame.digest,
            start: self.position(),
            encoded: frame.bytes.len() as u64,
            decoded: frame.decoded,
        };
        location
            .start
            .checked_add(location.encoded)
            .ok_or(SnapshotError::Extent)?;
        self.append_with(FrameType::Snapshot, |sink, _| {
            sink.write_all(&frame.bytes.0)?;
            Ok(frame.identifier)
        })?;
        Ok(location)
    }
}

// P6-52. The algorithm and the width of each identifier are fixed,
// so a composite list is ordered by the identifier bytes alone.
pub(in crate::v2) fn order_composite<T>(
    signers: &mut [T],
    key: impl Fn(&T) -> Digest,
) -> Result<(), SignatureWriteError> {
    signers.sort_unstable_by_key(&key);
    for pair in signers.windows(2) {
        if key(&pair[0]) == key(&pair[1]) {
            return Err(SignatureWriteError::DuplicateKey {
                algorithm: COMPOSITE,
                key_id: key(&pair[0]),
            });
        }
    }
    Ok(())
}

fn prepare_signatures(
    keys: &[SigningKeyRef<'_>],
    header: &Digest,
    frame: &Digest,
    mut mode: CompositeSigning<'_>,
) -> Result<Buffer, SignatureWriteError> {
    let mut signers = Vec::new();
    signers
        .try_reserve_exact(keys.len())
        .map_err(io::Error::other)?;
    for &key in keys {
        signers.push(Signer::from_key(key)?);
    }
    order_composite(&mut signers, |signer| signer.key_id)?;
    let mut output = Buffer::default();
    head::write_head(&mut output, head::ARRAY, keys.len() as u64)?;
    for signer in &signers {
        signer.sign(header, frame, &mut output, &mut mode)?;
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use crate::cose::composite::SigningKey;
    use purrdf_testkit::error_capture::Capture;

    use crate::v2::{Item, ReadCapacity, ReadGraph, read_with_signature_inputs};

    use super::{
        Buffer, HeldKey, SegmentWriter, SignatureInputs, SignatureStatus, Signer, SigningKeyRef,
        head,
    };

    #[test]
    fn a_failed_self_check_exposes_its_native_status_before_writing() {
        let key = SigningKey::from_bytes(&[7; 64]).unwrap();
        let signer = Signer::from_key(SigningKeyRef::Composite(&key)).unwrap();
        let header = [1; 32];
        let frame = [2; 32];
        let mut bytes = Buffer::default();
        let error = signer
            .verify_record(
                &header,
                &frame,
                &key.verifying_key().to_bytes(),
                &[0; 63],
                &mut bytes,
            )
            .unwrap_err();
        let status = Capture::read(&error).child("status");
        assert_eq!(status.code, "gts-v2-signature-invalid");
        assert_eq!(status.child("reason").code, "gts-v2-signature-value-length");
        assert_eq!(bytes.0, [] as [u8; 0]);
        signer
            .sign(
                &header,
                &frame,
                &mut bytes,
                &mut super::CompositeSigning::Deterministic,
            )
            .unwrap();
        assert_ne!(bytes.0, [] as [u8; 0]);
    }

    #[test]
    fn an_unidentified_item_preserves_non_commit_signature_coverage() {
        let key = SigningKey::from_bytes(&[9; 64]).unwrap();
        let signer = Signer::from_key(SigningKeyRef::Composite(&key)).unwrap();
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"first", None).unwrap();
        let second = writer.sink.len();
        writer.add_blob(b"second", None).unwrap();
        let mut signatures = Buffer::default();
        head::write_head(&mut signatures, head::ARRAY, 1).unwrap();
        signer
            .sign(
                &writer.opener,
                writer.head().unwrap(),
                &mut signatures,
                &mut super::CompositeSigning::Deterministic,
            )
            .unwrap();
        let mut bytes = writer.into_inner();
        assert_eq!(bytes.pop(), Some(0x80));
        bytes.extend_from_slice(&signatures.0);

        let mut remaining =
            include_bytes!("../../../tests/fixtures/v2/P7/end-frame-no-effective-identifier.bin")
                .as_slice();
        let malformed = loop {
            let item = Item::first(remaining).unwrap().unwrap();
            if remaining.len() == item.bytes().len() {
                break item.bytes();
            }
            remaining = &remaining[item.bytes().len()..];
        };
        let with_malformed = [&bytes[..second], malformed, &bytes[second..]].concat();
        let public = key.verifying_key().to_bytes();
        let inputs = SignatureInputs::new(
            vec![signer.key_id],
            vec![HeldKey {
                algorithm: super::COMPOSITE,
                key_id: signer.key_id,
                public_key: &public,
            }],
        );
        for input in [bytes.as_slice(), with_malformed.as_slice()] {
            let ReadGraph::Second(graph) =
                read_with_signature_inputs(input, ReadCapacity::default(), &inputs).unwrap()
            else {
                panic!("expected a generation 2 dataset");
            };
            let signature = graph.signatures[0].checks[0];
            assert_eq!(signature.status, SignatureStatus::Valid);
            assert!(signature.authenticated);
            assert_eq!((signature.coverage_first, signature.coverage_end), (0, 2));
            assert_eq!(graph.segment_authentication[0].authenticated_frames, 2);
        }
    }
}
