// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::{RdfDiagnostic, RdfLocation};

/// Source grammar accepted by the RDF parser. Both profiles produce the
/// same native RDF 1.2 dataset representation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SyntaxProfile {
    /// Accept the full native grammar.
    #[default]
    Rdf12,
    /// Refuse RDF 1.2 productions before expansion or statement folding.
    Rdf11,
}

/// Grammar construct outside the RDF 1.1 source profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RdfProduction {
    /// An explicit RDF syntax version announcement.
    VersionDirective,
    /// A triple in term position.
    TripleTerm,
    /// A reified triple expression.
    ReifiedTriple,
    /// An explicit reifier.
    Reifier,
    /// An annotation block or property.
    Annotation,
    /// A base direction on a literal or in its lexical scope.
    BaseDirection,
    /// A single-quoted or long string where the line grammar requires a
    /// short double-quoted literal.
    LineLiteral,
}

impl RdfProduction {
    /// Stable machine-readable production name.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::VersionDirective => "version-directive",
            Self::TripleTerm => "triple-term",
            Self::ReifiedTriple => "reified-triple",
            Self::Reifier => "reifier",
            Self::Annotation => "annotation",
            Self::BaseDirection => "base-direction",
            Self::LineLiteral => "line-literal-quote",
        }
    }

    pub(super) fn in_source(self, source: &str, offset: usize) -> RdfDiagnostic {
        let mut cursor = purrdf_iri::PositionCursor::new(source);
        match cursor.advance(offset, &mut purrdf_lex::control::Unmetered) {
            Ok(position) => self.at(position.line, position.column).into(),
            Err(purrdf_lex::control::ControlledError::Native(cause)) => {
                RdfDiagnostic::from_native_cause("native-codec-position", cause)
            }
            Err(purrdf_lex::control::ControlledError::Control(never)) => match never {},
        }
    }

    pub(super) const fn at(self, line: u64, column: u32) -> SyntaxRefusal {
        SyntaxRefusal {
            production: self,
            line,
            column,
        }
    }
}

/// A source construct refused by the RDF 1.1 grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntaxRefusal {
    /// Refused production.
    pub production: RdfProduction,
    /// One-based source line, or zero in an external compiled context.
    pub line: u64,
    /// One-based source column, or zero in an external compiled context.
    pub column: u32,
}

impl std::fmt::Display for SyntaxRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.production == RdfProduction::LineLiteral {
            return write!(
                f,
                "expected a short double-quoted literal at line {}, column {}",
                self.line, self.column
            );
        }
        write!(
            f,
            "{} requires RDF 1.2 at line {}, column {}",
            self.production.code(),
            self.line,
            self.column
        )
    }
}
impl std::error::Error for SyntaxRefusal {}
impl thin_rust_error::StructuredError for SyntaxRefusal {
    thin_rust_error::error_visit! {
        @record self { production, line, column } => "rdf-11-syntax" {
            "production" => Code(self.production.code()),
            "line" => Unsigned(u128::from(self.line)),
            "column" => Unsigned(u128::from(self.column)),
        }
    }
}

impl From<SyntaxRefusal> for RdfDiagnostic {
    fn from(error: SyntaxRefusal) -> Self {
        Self::from_native_cause("rdf-11-syntax", error).with_location(RdfLocation {
            line: Some(error.line),
            column: Some(error.column),
            ..RdfLocation::default()
        })
    }
}
