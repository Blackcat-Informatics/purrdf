// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_core::{
    IriError, RdfDiagnostic,
    cover::{EmitError, ReconstructError},
};

/// The exact transfer rule and the decoder's native evidence.
#[derive(Debug)]
#[non_exhaustive]
pub enum TransferFailure {
    /// A NUL occurred in a line-oriented body.
    Null,
    /// A byte falls outside the seven-bit range.
    HighByte(u8),
    /// A line feed has no preceding carriage return.
    BareLf,
    /// A carriage return has no following line feed.
    BareCr,
    /// The physical line exceeds the transfer syntax limit.
    LongLine(usize),
    /// A base64 group or its padding is invalid.
    Base64(purrdf_xsd::binary::BinaryReadError),
    /// Unsupported token in its original case, or the entire unfolded field
    /// value when the declaration is malformed.
    Unknown(Vec<u8>),
    /// Transfer declarations conflict.
    Ambiguous,
    /// Too few bytes follow the quoted-printable escape marker.
    Truncated(usize),
    /// The two octets do not form UTF-8.
    Utf8(std::str::Utf8Error),
    /// The two octets do not encode a hexadecimal byte.
    Hex(purrdf_hash::hex::HexError),
    /// An unescaped byte is outside the quoted-printable alphabet.
    Unescaped(u8),
    /// Storage refused the original transfer token.
    Storage(purrdf_lex::allocation::StorageError),
}

impl TransferFailure {
    pub(crate) const fn reason(&self) -> &'static str {
        match self {
            Self::Null => "NUL in line-oriented transfer body",
            Self::HighByte(_) => "non-7bit byte under 7bit declaration",
            Self::BareLf => "bare LF in line-oriented transfer body",
            Self::BareCr => "bare CR in line-oriented transfer body",
            Self::LongLine(_) => "line exceeds RFC2045's 998-octet transfer syntax",
            Self::Base64(_) => "malformed base64 groups or padding",
            Self::Unknown(_) => "unsupported declared transfer encoding",
            Self::Ambiguous => "conflicting transfer encoding declarations",
            Self::Truncated(_) => "truncated quoted-printable escape",
            Self::Utf8(_) => "non-ASCII quoted-printable escape",
            Self::Hex(_) => "invalid quoted-printable hexadecimal escape",
            Self::Unescaped(_) => "illegal unencoded quoted-printable byte or bare line ending",
            Self::Storage(_) => "transfer token storage refused",
        }
    }
}

impl std::fmt::Display for TransferFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::Storage(cause) = self {
            cause.fmt(f)
        } else {
            f.write_str(self.reason())
        }
    }
}
thin_rust_error::error_sources!(TransferFailure, patterns Self::Utf8(cause)=>cause, Self::Hex(cause)=>cause, Self::Storage(cause)=>cause,);

impl thin_rust_error::StructuredError for TransferFailure {
    thin_rust_error::error_visit! {
        Null=>"mime-transfer-nul"{},
        HighByte(byte)=>"mime-transfer-high-byte"{"byte"=>Unsigned(u128::from(*byte))},
        BareLf=>"mime-transfer-bare-lf"{},
        BareCr=>"mime-transfer-bare-cr"{},
        LongLine(actual)=>"mime-transfer-long-line"{"actual"=>ByteCount(*actual as u128),"limit"=>ByteCount(998)},
        Base64(cause)=>"mime-transfer-base64"{"cause"=>Cause(cause)},
        Unknown(token)=>"mime-transfer-unknown"{"token"=>Bytes(token)},
        Ambiguous=>"mime-transfer-ambiguous"{},
        Truncated(remaining)=>"mime-transfer-truncated"{"remaining"=>ByteCount(*remaining as u128)},
        Utf8(cause)=>"mime-transfer-utf8"{"cause"=>Cause(cause)},
        Hex(cause)=>"mime-transfer-hex"{"cause"=>Cause(cause)},
        Unescaped(byte)=>"mime-transfer-unescaped"{"byte"=>Unsigned(u128::from(*byte))},
        Storage(cause)=>"mime-transfer-storage"{"cause"=>Cause(cause)},
    }
}

/// A declared-resource, profile, cover, RDF or deterministic decoding refusal.
/// Malformed message structure is ordinarily represented as a typed occurrence.
#[derive(Debug)]
#[non_exhaustive]
pub enum MimeError {
    /// Logical capacity or physical storage refused RDF construction.
    Storage(purrdf_lex::allocation::StorageError),
    /// Invalid absolute source or vocabulary IRI.
    Iri(IriError),
    /// Invalid explicitly selected profile.
    EmptyProfile,
    /// The original namespace lacks the required separator.
    Namespace(String),
    /// The original local name is outside the vocabulary.
    UnknownTerm(String),
    /// The caller's declared maximum was exceeded.
    Limit {
        /// Resource whose observed use exceeded the explicit maximum.
        resource: &'static str,
        /// Original caller-declared maximum.
        limit: u64,
        /// Observed use in the same units.
        actual: u64,
    },
    /// A projection was requested under a different profile.
    ProfileMismatch {
        /// Expected profile identity.
        expected: purrdf_core::ContentDigest,
        /// Original document identity for the selected profile.
        actual: purrdf_core::ContentDigest,
    },
    /// An encoded profile identifier differs from the selected profile.
    DeclaredProfile {
        /// Expected profile identity.
        expected: purrdf_core::ContentDigest,
        /// Original RDF lexical form.
        declared: String,
    },
    /// The shared emitter refused the producer's partition.
    Emit(EmitError),
    /// The one cover decoder refused the asserted bytes.
    Cover(ReconstructError),
    /// The IR refused a term or statement.
    Rdf(RdfDiagnostic),
    /// Selected RDF document has inconsistent, missing or invented metadata.
    Metadata {
        /// Selected document or occurrence IRI.
        subject: String,
        /// Metadata field or closed representation invariant that failed.
        field: &'static str,
    },
    /// The requested part occurrence does not exist.
    UnknownPart(usize),
    /// Exact transfer decoding is undefined or malformed; no partial payload escapes.
    Transfer {
        /// Original part occurrence index.
        part: usize,
        /// Absolute source byte where decoding failed.
        at: usize,
        /// Original transfer failure.
        cause: TransferFailure,
    },
}

impl thin_rust_error::StructuredError for MimeError {
    thin_rust_error::error_visit! {
        Storage(cause) => "mime-storage" { "cause" => Cause(cause) },
        Iri(cause) => "mime-iri" { "cause" => Cause(cause) },
        EmptyProfile => "mime-profile-empty" {},
        Namespace(base) => "mime-profile-namespace" {"base"=>Identifier(base)},
        UnknownTerm(local) => "mime-profile-term" {"local"=>Text(local)},
        Limit { resource, limit,actual } => "mime-limit" {"actual"=>Unsigned(u128::from(*actual)), "resource" => Code(resource), "limit" => Unsigned(u128::from(*limit)) },
        ProfileMismatch {expected,actual} => "mime-profile-mismatch" {"expected"=>Record(expected),"actual"=>Record(actual)},
        DeclaredProfile {expected,declared}=>"mime-profile-declared"{"expected"=>Record(expected),"declared"=>Text(declared)},
        Emit(cause) => "mime-emit" { "cause" => Cause(cause) },
        Cover(cause) => "mime-cover" { "cause" => Cause(cause) },
        Rdf(cause) => "mime-rdf" { "cause" => Cause(cause) },
        Metadata { subject, field } => "mime-metadata" { "subject" => Text(subject), "field" => Code(field) },
        UnknownPart(part) => "mime-unknown-part" { "part" => Unsigned(*part as u128) },
        Transfer { part, at, cause } => "mime-transfer" { "part" => Unsigned(*part as u128), "at" => ByteCount(*at as u128), "reason" => Text(cause.reason()),"cause"=>Cause(cause) },
    }
}

impl std::fmt::Display for MimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(error) => write!(f, "MIME storage: {error}"),
            Self::Iri(error) => write!(f, "MIME IRI: {error}"),
            Self::EmptyProfile => f.write_str("MIME profile: profile name is empty"),
            Self::Namespace(_) => f.write_str("MIME profile: vocabulary must end in # or /"),
            Self::UnknownTerm(_) => f.write_str("MIME profile: unknown vocabulary term"),
            Self::Limit {
                resource, limit, ..
            } => {
                write!(f, "MIME {resource} exceeds caller limit {limit}")
            }
            Self::ProfileMismatch { .. } | Self::DeclaredProfile { .. } => {
                f.write_str("MIME profile identity differs")
            }
            Self::Emit(error) => write!(f, "MIME emission: {error}"),
            Self::Cover(error) => write!(f, "MIME cover: {error}"),
            Self::Rdf(error) => write!(f, "MIME RDF: {error}"),
            Self::Metadata { subject, field } => write!(f, "MIME node {subject}: invalid {field}"),
            Self::UnknownPart(part) => write!(f, "MIME part {part} does not exist"),
            Self::Transfer { part, at, cause } => {
                write!(f, "MIME part {part}, byte {at}: {cause}")
            }
        }
    }
}

impl std::error::Error for MimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transfer { cause, .. } => Some(cause),
            Self::Storage(error) => Some(error),
            Self::Iri(error) => Some(error),
            Self::Emit(error) => Some(error),
            Self::Cover(error) => Some(error),
            Self::Rdf(error) => Some(error),
            _ => None,
        }
    }
}

thin_rust_error::variant_from!(MimeError {
    Storage(purrdf_lex::allocation::StorageError), Iri(IriError), Emit(EmitError), Cover(ReconstructError), Rdf(RdfDiagnostic)
});

pub(crate) fn metadata(subject: &str, field: &'static str) -> MimeError {
    MimeError::Metadata {
        subject: subject.to_owned(),
        field,
    }
}
