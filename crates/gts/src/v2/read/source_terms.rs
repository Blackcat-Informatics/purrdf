// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Admission for external source-probe operands.

use std::borrow::Cow;
use std::str::{Utf8Error, from_utf8};

use purrdf_lex::allocation::{CapacityError, CapacitySpace};

use crate::reader::GtsReadLimits;
use crate::v2::{FoldError, LiteralDirection, RdfFold, StatementPattern, Term, TermId};

/// An append-only arena of exact GTS terms for source probes.
///
/// Numeric handles name terms in this arena. A definition can use only
/// preceding handles, and equal terms share a handle. Each accepted definition
/// charges one term and its supplied text and label bytes, including repeats.
#[derive(Debug)]
pub struct SourceQueryTerms {
    fold: RdfFold,
    limits: GtsReadLimits,
    terms: usize,
    bytes: usize,
}

impl SourceQueryTerms {
    /// Create an empty arena. The term limit counts definitions and the total
    /// decoded-byte limit caps supplied text and label bytes.
    #[must_use]
    pub fn new(limits: GtsReadLimits) -> Self {
        Self {
            fold: RdfFold::default(),
            limits,
            terms: 0,
            bytes: 0,
        }
    }

    /// Borrow the exact terms for the duration of a native source query.
    #[must_use]
    pub const fn fold(&self) -> &RdfFold {
        &self.fold
    }

    /// Resolve a numeric handle in this arena.
    ///
    /// # Errors
    /// Returns the unbound numeric handle if the arena has no such term.
    pub fn handle(&self, number: u64) -> Result<TermId, SourceTermsError> {
        let id = usize::try_from(number).ok().map(TermId::from_index);
        id.filter(|&id| self.fold.term(id).is_some())
            .ok_or(SourceTermsError::Unbound(number))
    }

    /// Resolve the optional component, annotation predicate and object handles.
    ///
    /// # Errors
    /// Returns the first unbound numeric handle.
    pub fn statement_pattern(
        &self,
        components: [Option<u64>; 3],
        annotation: [Option<u64>; 2],
    ) -> Result<StatementPattern, SourceTermsError> {
        let resolve = |number: Option<u64>| number.map(|number| self.handle(number)).transpose();
        let [subject, predicate, object] = components.map(resolve);
        let [annotation_predicate, annotation_object] = annotation.map(resolve);
        Ok(StatementPattern {
            components: [subject?, predicate?, object?],
            annotation_predicate: annotation_predicate?,
            annotation_object: annotation_object?,
        })
    }

    /// Check that one additional term fits and return its remaining byte allowance.
    ///
    /// # Errors
    /// Returns the term capacity refusal before a host copies a definition.
    pub fn remaining_bytes(&self) -> Result<usize, CapacityError> {
        CapacityError::check(
            CapacitySpace::LocalTerms,
            self.terms as u128 + 1,
            self.limits.terms as u128,
        )?;
        Ok(self.limits.total_decoded_bytes - self.bytes)
    }

    /// Check the full logical byte charge before copying a definition.
    ///
    /// # Errors
    /// Returns the term-count or text capacity refusal.
    pub fn check_size(&self, bytes: u128) -> Result<(), CapacityError> {
        let remaining = self.remaining_bytes()? as u128;
        if bytes > remaining {
            return Err(CapacityError::new(
                CapacitySpace::LocalTermBytes,
                (self.bytes as u128).saturating_add(bytes),
                self.limits.total_decoded_bytes as u128,
            ));
        }
        Ok(())
    }

    /// Validate a datatype handle before copying its literal's lexical form.
    ///
    /// # Errors
    /// Returns an unbound handle or a datatype position refusal.
    pub fn datatype(&self, number: u64) -> Result<TermId, SourceTermsError> {
        let datatype = self.handle(number)?;
        if !matches!(self.fold.term(datatype), Some(Term::Iri(_))) {
            return Err(FoldError::PositionConstraint(datatype).into());
        }
        Ok(datatype)
    }

    /// Admit an exact UTF-8 IRI.
    ///
    /// # Errors
    /// Returns a capacity, UTF-8 or native fold refusal.
    pub fn add_iri(&mut self, text: &[u8]) -> Result<u64, SourceTermsError> {
        self.insert(text.len() as u128, || {
            Ok(Term::Iri(Cow::Borrowed(from_utf8(text)?)))
        })
    }

    /// Admit an opaque blank label in the supplied file-relative segment.
    ///
    /// # Errors
    /// Returns a capacity or native fold refusal.
    pub fn add_blank(&mut self, segment: u64, label: &[u8]) -> Result<u64, SourceTermsError> {
        self.insert(label.len() as u128, || {
            Ok(Term::Blank {
                segment,
                label: Cow::Borrowed(label),
            })
        })
    }

    /// Admit an exact UTF-8 typed literal with an earlier datatype IRI.
    ///
    /// # Errors
    /// Returns a capacity, handle, UTF-8 or native fold refusal.
    pub fn add_typed(&mut self, lexical: &[u8], datatype: u64) -> Result<u64, SourceTermsError> {
        let datatype = self.datatype(datatype)?;
        self.insert(lexical.len() as u128, || {
            Ok(Term::Typed {
                lexical: Cow::Borrowed(from_utf8(lexical)?),
                datatype,
            })
        })
    }

    /// Admit a UTF-8 language literal with its original spelling and direction.
    ///
    /// # Errors
    /// Returns a capacity, UTF-8 or native fold refusal.
    pub fn add_language(
        &mut self,
        lexical: &[u8],
        language: &[u8],
        direction: Option<LiteralDirection>,
    ) -> Result<u64, SourceTermsError> {
        self.insert(lexical.len() as u128 + language.len() as u128, || {
            Ok(Term::Language {
                lexical: Cow::Borrowed(from_utf8(lexical)?),
                language: Cow::Borrowed(from_utf8(language)?),
                direction,
            })
        })
    }

    /// Admit a triple term whose three components are earlier arena handles.
    ///
    /// # Errors
    /// Returns a capacity, handle or native RDF position refusal.
    pub fn add_triple(&mut self, components: [u64; 3]) -> Result<u64, SourceTermsError> {
        let [s, p, o] = components.map(|id| self.handle(id));
        self.insert(0, || Ok(Term::Triple([s?, p?, o?])))
    }

    fn insert<'a>(
        &mut self,
        bytes: u128,
        term: impl FnOnce() -> Result<Term<'a>, SourceTermsError>,
    ) -> Result<u64, SourceTermsError> {
        self.check_size(bytes)?;
        let id = self.fold.intern_term(term()?)?;
        self.terms += 1;
        // check_size establishes that this sum is at most the usize byte limit.
        self.bytes += bytes as usize;
        Ok(id.index() as u64)
    }
}

/// Refusal while supplying external GTS source-query terms.
#[derive(Debug)]
#[non_exhaustive]
pub enum SourceTermsError {
    /// The arena does not contain this numeric handle.
    Unbound(u64),
    /// A text field is invalid UTF-8.
    Utf8(Utf8Error),
    /// Term admission exceeded the arena's allowance.
    Capacity(CapacityError),
    /// The native RDF fold refused the definition.
    Fold(FoldError),
}

thin_rust_error::variant_from!(SourceTermsError {
    Utf8(Utf8Error), Capacity(CapacityError), Fold(FoldError)
});

impl core::fmt::Display for SourceTermsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unbound(handle) => {
                write!(f, "source query arena has no term with handle {handle}")
            }
            Self::Utf8(cause) => cause.fmt(f),
            Self::Capacity(cause) => cause.fmt(f),
            Self::Fold(cause) => cause.fmt(f),
        }
    }
}

impl std::error::Error for SourceTermsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unbound(_) => None,
            Self::Utf8(cause) => Some(cause),
            Self::Capacity(cause) => Some(cause),
            Self::Fold(cause) => Some(cause),
        }
    }
}

impl thin_rust_error::StructuredError for SourceTermsError {
    thin_rust_error::error_visit! {
        Unbound(handle) => "gts-source-term-unbound" { "handle" => Unsigned(u128::from(*handle)) },
        Utf8(cause) => "gts-source-term-utf8" { "cause"=>Cause(cause), "offset" => ByteCount(cause.valid_up_to() as u128) },
        Capacity(cause) => "gts-source-term-capacity" { "cause" => Cause(cause) },
        Fold(cause) => "gts-source-term-fold" { "cause" => Cause(cause) },
    }
}
