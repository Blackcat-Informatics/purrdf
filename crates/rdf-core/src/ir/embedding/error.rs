// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Structured failures for PURREMB encoding, validation, and attachment.

use core::fmt;
use std::sync::Arc;

/// Original native failure while opening or certifying an exact pack attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EmbeddingSourceError {
    /// The native pack reader or builder refused the attachment.
    Pack(crate::PackError),
    /// Importing or freezing the source RDF surface failed natively.
    Dataset(crate::DatasetMaterializationError),
    /// Independent canonicalization refused the source dataset.
    Canonical(crate::CanonError),
}

thin_rust_error::variant_from!(EmbeddingSourceError {
    Pack(crate::PackError),
    Dataset(crate::DatasetMaterializationError),
    Canonical(crate::CanonError),
});

impl thin_rust_error::StructuredError for EmbeddingSourceError {
    thin_rust_error::error_visit! {
        Pack(cause) => "purremb-source-pack" { "cause" => Cause(cause) },
        Dataset(cause) => "purremb-source-dataset" { "cause" => Cause(cause) },
        Canonical(cause) => "purremb-source-canonical" { "cause" => Cause(cause) },
    }
}

impl fmt::Display for EmbeddingSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pack(cause) => cause.fmt(f),
            Self::Dataset(cause) => cause.fmt(f),
            Self::Canonical(cause) => cause.fmt(f),
        }
    }
}

impl std::error::Error for EmbeddingSourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Pack(cause) => Some(cause),
            Self::Dataset(cause) => Some(cause),
            Self::Canonical(cause) => Some(cause),
        }
    }
}

/// A digest or typed identity that failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DigestKind {
    /// Plain per-section SHA-256.
    Section,
    /// Whole-artifact integrity root.
    ArtifactRoot,
    /// Exact source artifact SHA-256.
    SourceExact,
    /// Independently certified RDF digest.
    CertifiedRdf,
    /// Canonical contract or typed identity.
    Contract,
    /// Target identity.
    Target,
    /// Target-set identity.
    TargetSet,
    /// Stored matrix identity.
    Matrix,
    /// Effective Matryoshka projection identity.
    Projection,
    /// External-artifact binding identity.
    ExternalBinding,
    /// Derived-index identity or payload.
    Index,
}

impl thin_rust_error::StructuredError for DigestKind {
    thin_rust_error::error_visit! {
        Section => "purremb-digest-section" {},
        ArtifactRoot => "purremb-digest-artifact-root" {},
        SourceExact => "purremb-digest-source-exact" {},
        CertifiedRdf => "purremb-digest-certified-rdf" {},
        Contract => "purremb-digest-contract" {},
        Target => "purremb-digest-target" {},
        TargetSet => "purremb-digest-target-set" {},
        Matrix => "purremb-digest-matrix" {},
        Projection => "purremb-digest-projection" {},
        ExternalBinding => "purremb-digest-external-binding" {},
        Index => "purremb-digest-index" {},
    }
}

impl DigestKind {
    /// Refuse unless the recomputed digest `actual` is the recorded `expected`: every
    /// digest and typed identity PURREMB carries — written or read — is verified
    /// through this one comparison, so a mismatch always names its kind and both
    /// values.
    pub fn verify(self, expected: &[u8; 32], actual: &[u8; 32]) -> Result<(), EmbeddingError> {
        if expected != actual {
            return Err(EmbeddingError::DigestMismatch {
                kind: self,
                expected: *expected,
                actual: *actual,
            });
        }
        Ok(())
    }
}

/// A fail-closed PURREMB format, identity, or verification error.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EmbeddingError {
    /// The input is shorter than the declared fixed structure or span.
    Truncated,
    /// The file magic is not `PURREMB1`.
    BadMagic,
    /// The trailer magic is not `PURREND1`.
    BadTrailerMagic,
    /// The format version is not supported.
    UnsupportedVersion(u32),
    /// A fixed-size field contains an unsupported code.
    UnsupportedCode {
        /// Field being interpreted.
        field: &'static str,
        /// Unsupported numeric value.
        value: u32,
    },
    /// A declared count exceeds the v1 bound.
    CountLimit {
        /// Counted structure.
        field: &'static str,
        /// Claimed count.
        value: u64,
    },
    /// Checked integer arithmetic or host conversion failed.
    ArithmeticOverflow(&'static str),
    /// A byte span is out of bounds or otherwise invalid.
    InvalidSpan {
        /// Structure containing the span.
        context: &'static str,
        /// Start offset.
        offset: u64,
        /// Span length.
        length: u64,
    },
    /// A required alignment is not satisfied.
    Misaligned {
        /// Structure containing the offset.
        context: &'static str,
        /// Observed offset.
        offset: u64,
        /// Required power-of-two alignment.
        alignment: u64,
    },
    /// Canonical padding contains a nonzero byte or has a nonminimal extent.
    InvalidPadding {
        /// Offset of the first invalid padding byte or gap.
        offset: u64,
    },
    /// Records that must be strictly increasing are unordered or duplicated.
    NonCanonicalOrder(&'static str),
    /// A required record or field is absent.
    Missing(&'static str),
    /// A record or field occurs more than once.
    Duplicate(&'static str),
    /// Reserved bytes or unknown flag bits are nonzero.
    ReservedNonzero(&'static str),
    /// A canonical TLV block is malformed.
    MalformedTlv(&'static str),
    /// UTF-8 bytes are malformed or violate a field-specific rule.
    InvalidUtf8(&'static str),
    /// A typed ID, content digest, or integrity digest does not match.
    DigestMismatch {
        /// Digest domain that failed.
        kind: DigestKind,
        /// Expected bytes carried by the artifact.
        expected: [u8; 32],
        /// Independently computed bytes.
        actual: [u8; 32],
    },
    /// An exact source artifact has a different byte length.
    SourceLengthMismatch {
        /// Length recorded by PURREMB.
        expected: u64,
        /// Supplied source length.
        actual: u64,
    },
    /// An exact external artifact has a different byte length.
    ExternalLengthMismatch {
        /// Length recorded by the binding.
        expected: u64,
        /// Supplied artifact length.
        actual: u64,
    },
    /// The attached exact source bytes are not a structurally valid pack.
    InvalidSourcePack(Arc<EmbeddingSourceError>),
    /// A certified external binding does not contain a structurally valid pack.
    InvalidExternalPack(Arc<EmbeddingSourceError>),
    /// A cross-reference names no compatible record.
    MissingReference(&'static str),
    /// Two vector spaces are not semantically comparable.
    IncompatibleVectorSpaces,
    /// A requested Matryoshka prefix is not declared or stored.
    UnavailablePrefix(u32),
    /// A scalar is NaN or infinite.
    NonFiniteScalar {
        /// Matrix row.
        row: u64,
        /// Matrix column.
        column: u32,
    },
    /// Deterministic L2 normalization encountered an invalid zero norm.
    ZeroNorm {
        /// Matrix row.
        row: u64,
        /// Effective prefix dimension.
        dimension: u32,
    },
    /// The calling thread's floating-point environment cannot compute a deterministic
    /// L2 normalization: it flushes subnormals or rounds other than to nearest, ties to
    /// even, so the normalized values, and the projection digest folded from them, would
    /// not be the ones PURREMB §13.2 defines. Raised only where a normalized projection
    /// is computed; an artifact with none is read and verified on any thread.
    FloatEnvironment(crate::distance::FloatEnvironmentError),
    /// A document or chunk content digest, length, or scalar boundary failed.
    ContentMismatch(&'static str),
    /// A source-local ordinal resolves to another canonical target.
    OrdinalMismatch {
        /// Target kind carrying the ordinal.
        target_kind: u32,
        /// Source-local ordinal.
        ordinal: u64,
    },
    /// A resident validation certificate was applied to another byte slice.
    CertificateMismatch,
    /// The file is structurally inconsistent.
    Malformed(&'static str),
    /// Original literal-component refusal, including native language grammar.
    LiteralComponents(crate::LiteralComponentError),
}

impl thin_rust_error::StructuredError for EmbeddingError {
    thin_rust_error::error_visit! {
        Truncated => "purremb-truncated" {},
        BadMagic => "purremb-bad-magic" {},
        BadTrailerMagic => "purremb-bad-trailer-magic" {},
        UnsupportedVersion(version) => "purremb-unsupported-version" {
            "version" => Unsigned(u128::from(*version)),
        },
        UnsupportedCode { field, value } => "purremb-unsupported-code" {
            "field" => Text(field), "value" => Unsigned(u128::from(*value)),
        },
        CountLimit { field, value } => "purremb-count-limit" {
            "field" => Text(field), "value" => Unsigned(u128::from(*value)),
        },
        ArithmeticOverflow(context) => "purremb-arithmetic-overflow" { "context" => Text(context) },
        InvalidSpan { context, offset, length } => "purremb-invalid-span" {
            "context" => Text(context), "offset" => Unsigned(u128::from(*offset)),
            "length" => ByteCount(u128::from(*length)),
        },
        Misaligned { context, offset, alignment } => "purremb-misaligned" {
            "context" => Text(context), "offset" => Unsigned(u128::from(*offset)),
            "alignment" => ByteCount(u128::from(*alignment)),
        },
        InvalidPadding { offset } => "purremb-invalid-padding" { "offset" => Unsigned(u128::from(*offset)) },
        NonCanonicalOrder(context) => "purremb-non-canonical-order" { "context" => Text(context) },
        Missing(field) => "purremb-missing" { "field" => Text(field) },
        Duplicate(field) => "purremb-duplicate" { "field" => Text(field) },
        ReservedNonzero(field) => "purremb-reserved-nonzero" { "field" => Text(field) },
        MalformedTlv(context) => "purremb-malformed-tlv" { "context" => Text(context) },
        InvalidUtf8(context) => "purremb-invalid-utf8" { "context" => Text(context) },
        DigestMismatch { kind, expected, actual } => "purremb-digest-mismatch" {
            "kind" => Record(kind), "expected" => Bytes(expected), "actual" => Bytes(actual),
        },
        SourceLengthMismatch { expected, actual } => "purremb-source-length-mismatch" {
            "expected" => ByteCount(u128::from(*expected)), "actual" => ByteCount(u128::from(*actual)),
        },
        ExternalLengthMismatch { expected, actual } => "purremb-external-length-mismatch" {
            "expected" => ByteCount(u128::from(*expected)), "actual" => ByteCount(u128::from(*actual)),
        },
        InvalidSourcePack(cause) => "purremb-invalid-source-pack" { "cause" => Cause(&**cause) },
        InvalidExternalPack(cause) => "purremb-invalid-external-pack" { "cause" => Cause(&**cause) },
        MissingReference(context) => "purremb-missing-reference" { "context" => Text(context) },
        IncompatibleVectorSpaces => "purremb-incompatible-vector-spaces" {},
        UnavailablePrefix(dimension) => "purremb-unavailable-prefix" { "dimension" => Unsigned(u128::from(*dimension)) },
        NonFiniteScalar { row, column } => "purremb-non-finite-scalar" {
            "row" => Unsigned(u128::from(*row)), "column" => Unsigned(u128::from(*column)),
        },
        ZeroNorm { row, dimension } => "purremb-zero-norm" {
            "row" => Unsigned(u128::from(*row)), "dimension" => Unsigned(u128::from(*dimension)),
        },
        FloatEnvironment(error) => "purremb-float-environment" { "cause" => Cause(error) },
        ContentMismatch(context) => "purremb-content-mismatch" { "context" => Text(context) },
        OrdinalMismatch { target_kind, ordinal } => "purremb-ordinal-mismatch" {
            "target_kind" => Unsigned(u128::from(*target_kind)), "ordinal" => Unsigned(u128::from(*ordinal)),
        },
        CertificateMismatch => "purremb-certificate-mismatch" {},
        Malformed(context) => "purremb-malformed" { "context" => Text(context) },
        LiteralComponents(cause) => "purremb-malformed" { "context" => Text(cause.message()), "cause" => Cause(cause) },
    }
}

impl fmt::Display for EmbeddingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated PURREMB artifact"),
            Self::BadMagic => f.write_str("invalid PURREMB file magic"),
            Self::BadTrailerMagic => f.write_str("invalid PURREMB trailer magic"),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported PURREMB version {version}")
            }
            Self::UnsupportedCode { field, value } => {
                write!(f, "unsupported {field} code {value}")
            }
            Self::CountLimit { field, value } => {
                write!(f, "{field} count {value} exceeds the v1 limit")
            }
            Self::ArithmeticOverflow(context) => {
                write!(f, "integer arithmetic overflow in {context}")
            }
            Self::InvalidSpan {
                context,
                offset,
                length,
            } => write!(f, "invalid {context} span at {offset} with length {length}"),
            Self::Misaligned {
                context,
                offset,
                alignment,
            } => write!(f, "{context} offset {offset} is not aligned to {alignment}"),
            Self::InvalidPadding { offset } => {
                write!(f, "noncanonical padding at byte {offset}")
            }
            Self::NonCanonicalOrder(context) => {
                write!(f, "noncanonical or duplicate {context} ordering")
            }
            Self::Missing(field) => write!(f, "missing required {field}"),
            Self::Duplicate(field) => write!(f, "duplicate {field}"),
            Self::ReservedNonzero(field) => write!(f, "nonzero reserved {field}"),
            Self::MalformedTlv(context) => write!(f, "malformed TLV block: {context}"),
            Self::InvalidUtf8(context) => write!(f, "invalid UTF-8 in {context}"),
            Self::DigestMismatch { kind, .. } => write!(f, "{kind:?} digest mismatch"),
            Self::SourceLengthMismatch { expected, actual } => write!(
                f,
                "source length mismatch: expected {expected} bytes, received {actual}"
            ),
            Self::ExternalLengthMismatch { expected, actual } => write!(
                f,
                "external artifact length mismatch: expected {expected} bytes, received {actual}"
            ),
            Self::InvalidSourcePack(reason) => {
                write!(f, "invalid attached source pack: {reason}")
            }
            Self::InvalidExternalPack(reason) => {
                write!(f, "invalid certified external pack: {reason}")
            }
            Self::MissingReference(context) => write!(f, "missing {context} reference"),
            Self::IncompatibleVectorSpaces => f.write_str("incompatible vector spaces"),
            Self::UnavailablePrefix(dimension) => {
                write!(f, "Matryoshka prefix dimension {dimension} is unavailable")
            }
            Self::NonFiniteScalar { row, column } => {
                write!(f, "non-finite matrix scalar at row {row}, column {column}")
            }
            Self::ZeroNorm { row, dimension } => {
                write!(f, "zero norm at row {row} for prefix dimension {dimension}")
            }
            Self::FloatEnvironment(error) => write!(
                f,
                "the floating-point environment cannot compute a deterministic L2 \
                 normalization: {error}"
            ),
            Self::ContentMismatch(context) => write!(f, "content mismatch: {context}"),
            Self::OrdinalMismatch {
                target_kind,
                ordinal,
            } => write!(
                f,
                "source ordinal {ordinal} disagrees with target kind {target_kind}"
            ),
            Self::CertificateMismatch => {
                f.write_str("resident certificate does not match this byte slice")
            }
            Self::Malformed(context) => write!(f, "malformed PURREMB artifact: {context}"),
            Self::LiteralComponents(cause) => write!(f, "malformed PURREMB artifact: {cause}"),
        }
    }
}

impl std::error::Error for EmbeddingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::FloatEnvironment(error) => Some(error),
            Self::LiteralComponents(cause) => Some(cause),
            Self::InvalidSourcePack(cause) | Self::InvalidExternalPack(cause) => {
                Some(cause.as_ref())
            }
            _ => None,
        }
    }
}

impl EmbeddingError {
    /// Retain the original native pack opening or RDF certification refusal.
    pub fn source_pack(cause: impl Into<EmbeddingSourceError>) -> Self {
        Self::InvalidSourcePack(Arc::new(cause.into()))
    }

    /// Retain the original native refusal from an external pack attachment.
    pub fn external_pack(cause: crate::PackError) -> Self {
        Self::InvalidExternalPack(Arc::new(cause.into()))
    }
}

thin_rust_error::variant_from!(EmbeddingError {
    FloatEnvironment(crate::distance::FloatEnvironmentError),
});

/// A PURREMB streaming-write failure.
#[derive(Debug)]
#[non_exhaustive]
pub enum EmbeddingWriteError {
    /// Canonical input or numerical validation failed.
    Format(EmbeddingError),
    /// The output writer failed.
    Io(std::io::Error),
}

impl fmt::Display for EmbeddingWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Format(error) => error.fmt(f),
            Self::Io(error) => write!(f, "PURREMB output I/O failed: {error}"),
        }
    }
}

impl std::error::Error for EmbeddingWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Format(error) => Some(error),
            Self::Io(error) => Some(error),
        }
    }
}

thin_rust_error::variant_from!(EmbeddingWriteError {
    Format(EmbeddingError),
    Io(std::io::Error),
});

impl thin_rust_error::StructuredError for EmbeddingWriteError {
    thin_rust_error::error_visit! {
        Format(cause) => "embedding-write-format" { "cause" => Cause(cause) },
        Io(cause) => "embedding-write-io" { "cause" => Cause(cause) },
    }
}

#[cfg(test)]
mod tests {
    use super::{DigestKind, EmbeddingError};

    #[test]
    fn verify_accepts_the_recorded_digest_and_names_a_mismatch() {
        let recorded = [7_u8; 32];
        assert_eq!(DigestKind::Section.verify(&recorded, &recorded), Ok(()));
        let mut recomputed = recorded;
        recomputed[31] ^= 1;
        assert_eq!(
            DigestKind::Target.verify(&recorded, &recomputed),
            Err(EmbeddingError::DigestMismatch {
                kind: DigestKind::Target,
                expected: recorded,
                actual: recomputed,
            })
        );
    }
}
