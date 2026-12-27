// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The original reason a token stream violates the SPARQL grammar.
//!
//! A reason keeps the token, the expected production, the name or the counts the
//! parser refused, independently of how the message presents them. Text that is the
//! grammar's own wording, or a message a caller supplied, stays text
//! ([`SyntaxReason::Grammar`], [`SyntaxReason::Message`]).

use core::fmt;

use purrdf_lex::allocation::{Admission, Memory, StorageError};
use purrdf_lex::text_out::Quoted;
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError};

use crate::lexer::Token;

macro_rules! owned_tokens {
    (
        text: [$($text:ident),* $(,)?],
        bare: [$($bare:ident),* $(,)?] $(,)?
    ) => {
        /// A lexical token, owned: the kind the lexer produced and the spelling it
        /// carried, without the borrow of the query string.
        #[derive(Clone, PartialEq, Eq)]
        #[non_exhaustive]
        pub enum OwnedToken {
            $(
                #[doc = concat!("The `", stringify!($text), "` token and its spelling.")]
                $text(String),
            )*
            /// A prefixed name: the prefix and the local part.
            PrefixedName(String, String),
            $(
                #[doc = concat!("The `", stringify!($bare), "` token.")]
                $bare,
            )*
        }

        impl OwnedToken {
            /// Own `token` through the parser's admission.
            ///
            /// # Errors
            /// Returns the original storage refusal.
            pub(crate) fn capture<S: Admission + ?Sized>(
                token: &Token<'_>,
                memory: &mut Memory<'_, S>,
            ) -> Result<Self, StorageError> {
                Ok(match token {
                    $(Token::$text(text) => Self::$text(memory.string(text)?),)*
                    Token::PrefixedName(prefix, local) => {
                        Self::PrefixedName(memory.string(prefix)?, memory.string(local)?)
                    }
                    $(Token::$bare => Self::$bare,)*
                })
            }

            /// The token kind's name.
            #[must_use]
            pub const fn kind(&self) -> &'static str {
                match self {
                    $(Self::$text(_) => stringify!($text),)*
                    Self::PrefixedName(..) => "PrefixedName",
                    $(Self::$bare => stringify!($bare),)*
                }
            }

            fn owned_text_bytes(&self) -> usize {
                match self {
                    $(Self::$text(text) => text.capacity(),)*
                    Self::PrefixedName(prefix, local) => prefix.capacity() + local.capacity(),
                    $(Self::$bare => 0,)*
                }
            }
        }

        impl fmt::Debug for OwnedToken {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(Self::$text(text) => f
                        .debug_tuple(stringify!($text))
                        .field(&Quoted(text))
                        .finish(),)*
                    Self::PrefixedName(prefix, local) => f
                        .debug_tuple("PrefixedName")
                        .field(&Quoted(prefix))
                        .field(&Quoted(local))
                        .finish(),
                    $(Self::$bare => f.write_str(stringify!($bare)),)*
                }
            }
        }

        impl StructuredError for OwnedToken {
            fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
                visitor.variant("sparql-syntax-token");
                visitor.value(Some("kind"), ErrorValue::Code(self.kind()));
                match self {
                    $(Self::$text(text) => visitor.value(Some("text"), ErrorValue::Text(text)),)*
                    Self::PrefixedName(prefix, local) => {
                        visitor.value(Some("prefix"), ErrorValue::Text(prefix));
                        visitor.value(Some("local"), ErrorValue::Text(local));
                    }
                    $(Self::$bare => {})*
                }
            }
        }
    };
}

owned_tokens! {
    text: [
        Iri, Variable, BlankNodeLabel, StringLit, LongStringLit, Integer, Decimal, Double,
        LangTag, Word,
    ],
    bare: [
        Anon, LBrace, RBrace, LParen, RParen, LBracket, RBracket, Dot, Semicolon, Comma, Slash,
        Pipe, AnnotationOpen, AnnotationClose, Caret, Star, Plus, Minus, Bang, Question, Eq,
        NotEq, Lt, LtEq, Gt, GtEq, And, Or, HatHat, TripleOpen, TripleClose, Tilde,
    ],
}

/// What the grammar required at the refused position.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Expectation {
    /// One specific token.
    Token(OwnedToken),
    /// One specific keyword.
    Keyword(String),
    /// A production, named by the grammar's own wording.
    Description(&'static str),
}

impl fmt::Display for Expectation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Token(token) => write!(f, "{token:?}"),
            Self::Keyword(keyword) => write!(f, "keyword {keyword}"),
            Self::Description(description) => f.write_str(description),
        }
    }
}

impl StructuredError for Expectation {
    thin_rust_error::error_visit! {
        Token(token) => "sparql-expected-token" { "token" => Cause(token) },
        Keyword(keyword) => "sparql-expected-keyword" { "keyword" => Text(keyword) },
        Description(description) => "sparql-expected-production" { "description" => Text(description) },
    }
}

/// The region within which a blank node label may occur once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LabelScope {
    /// A label is scoped to one update operation.
    UpdateOperation,
    /// A label is scoped to one basic graph pattern.
    BasicGraphPattern,
}

impl StructuredError for LabelScope {
    thin_rust_error::error_visit! {
        UpdateOperation => "sparql-label-scope-update-operation" {},
        BasicGraphPattern => "sparql-label-scope-basic-graph-pattern" {},
    }
}

/// The construct whose target variable was already in scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScopeTarget {
    /// The target of a `BIND`.
    Bind,
    /// A target of an `UNFOLD`.
    Unfold,
    /// The target of a `GROUP BY` condition.
    GroupBy,
    /// The target of a `SELECT` expression.
    SelectExpression,
}

impl StructuredError for ScopeTarget {
    thin_rust_error::error_visit! {
        Bind => "sparql-scope-target-bind" {},
        Unfold => "sparql-scope-target-unfold" {},
        GroupBy => "sparql-scope-target-group-by" {},
        SelectExpression => "sparql-scope-target-select-expression" {},
    }
}

/// The solution modifier whose keyword pair has no condition after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModifierClause {
    /// `GROUP BY`, which requires at least one `GroupCondition`.
    GroupBy,
    /// `ORDER BY`, which requires at least one `OrderCondition`.
    OrderBy,
}

impl ModifierClause {
    /// The clause's keywords as written in the grammar.
    #[must_use]
    pub const fn keywords(self) -> &'static str {
        match self {
            Self::GroupBy => "GROUP BY",
            Self::OrderBy => "ORDER BY",
        }
    }

    /// The grammar production that must follow the keywords.
    #[must_use]
    pub const fn condition(self) -> &'static str {
        match self {
            Self::GroupBy => "GroupCondition",
            Self::OrderBy => "OrderCondition",
        }
    }
}

impl StructuredError for ModifierClause {
    thin_rust_error::error_visit! {
        GroupBy => "sparql-modifier-clause-group-by" {},
        OrderBy => "sparql-modifier-clause-order-by" {},
    }
}

/// Why the token stream violates the grammar.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyntaxReason {
    /// A message supplied by a caller constructing its own parse error, or the
    /// rendered wording of a refusal that has no further structure.
    Message(String),
    /// The grammar's own wording for a production it refuses; the text is the contract.
    Grammar(&'static str),
    /// A token or production was required and another token, or the end of input, was found.
    Expected {
        /// What the grammar required.
        expected: Expectation,
        /// The token found, absent at the end of input.
        found: Option<OwnedToken>,
    },
    /// Input continues after a complete query or update.
    TrailingToken {
        /// The first token after the complete form.
        found: Option<OwnedToken>,
    },
    /// A `PREFIX` declaration names a prefixed name with a local part instead of a
    /// bare namespace.
    PrefixDeclarationNotBare {
        /// The prefix as written.
        prefix: String,
        /// The local part that must be absent.
        local: String,
    },
    /// A `GROUP BY` or `ORDER BY` has no condition after its keywords.
    EmptyModifierClause {
        /// The clause that is empty.
        clause: ModifierClause,
    },
    /// A call names an IRI under a configured extension namespace that no
    /// extension function has.
    UnknownExtensionFunction {
        /// The function IRI as written.
        iri: String,
    },
    /// `*` stands for an empty argument list in an aggregate other than `COUNT`.
    StarOutsideCount {
        /// The aggregate name as written.
        function: String,
    },
    /// Both targets of an `UNFOLD` are one variable.
    RepeatedUnfoldTarget {
        /// The variable name.
        variable: String,
    },
    /// A language-tagged literal names a base direction other than `ltr` or `rtl`.
    InvalidBaseDirection {
        /// The direction text after `--`.
        direction: String,
        /// The whole tag after `@`.
        tag: String,
    },
    /// A language tag is refused by the language-tag grammar; the original
    /// refusal is kept.
    InvalidLanguageTag {
        /// The whole tag after `@`.
        tag: String,
        /// The language-tag grammar's refusal.
        cause: purrdf_iri::langtag::LanguageTagError,
    },
    /// An IRI in an assembled algebra is not a well-formed IRI; the original
    /// validator refusal is kept.
    Iri(crate::IriTermReason),
    /// A `FILTER` or `HAVING` is not followed by a constraint.
    ConstraintExpected {
        /// The keyword that requires the constraint.
        construct: &'static str,
        /// The token found, absent at the end of input.
        found: Option<OwnedToken>,
    },
    /// A prefixed name uses a prefix no `PREFIX` declares.
    UndeclaredPrefix {
        /// The prefix as written.
        prefix: String,
    },
    /// A blank node label occurs in two regions that each scope it.
    ReusedBlankLabel {
        /// The label, without its `_:` introducer.
        label: String,
        /// The region that scopes the label.
        scope: LabelScope,
    },
    /// A `VALUES` clause lists one variable twice.
    DuplicateValuesVariable {
        /// The repeated variable name.
        variable: String,
    },
    /// A `VALUES` row has a different number of cells than the clause has variables.
    ValuesRowWidth {
        /// The cells in the row.
        cells: usize,
        /// The variables the clause declares.
        variables: usize,
    },
    /// An integer token does not fit the position's integer type.
    BadInteger {
        /// The integer's lexical form.
        lexical: String,
    },
    /// A path repetition bound does not fit an unsigned 32-bit integer.
    PathBoundNotU32 {
        /// The bound's lexical form.
        lexical: String,
    },
    /// A path repetition range's lower bound exceeds its upper bound.
    PathRangeOrder {
        /// The lower bound.
        lower: u32,
        /// The upper bound.
        upper: u32,
    },
    /// A solution-modifier list repeats `LIMIT` or `OFFSET`.
    RepeatedBoundClause {
        /// The keyword that repeated.
        keyword: String,
    },
    /// A call has an argument count its function does not admit.
    ArgumentCount {
        /// The function name as written.
        name: String,
        /// The fewest arguments admitted.
        min: usize,
        /// The most arguments admitted, absent when unbounded.
        max: Option<usize>,
        /// The arguments supplied.
        found: usize,
    },
    /// The target of a `BIND`, `UNFOLD`, `GROUP BY` or `SELECT` expression is already in scope.
    TargetInScope {
        /// The construct that introduces the target.
        target: ScopeTarget,
        /// The target variable name.
        variable: String,
    },
    /// A variable introduced by one construct is already in scope where another construct reads it.
    ScopeClash {
        /// The kind of introduction, in the grammar's wording.
        introduced: String,
        /// The variable name.
        variable: String,
        /// The construct whose body conflicts.
        construct: &'static str,
        /// The scope the variable is already in, in the grammar's wording.
        clause: &'static str,
    },
    /// A hidden match witness is observed by a construct that may only observe
    /// distinguished variables. Keeps the original scope refusal.
    Scope(crate::scope::ScopeError),
    /// A `SELECT` of an aggregate query projects a variable that is neither a key nor aggregated.
    UngroupedProjection {
        /// The projected variable name.
        variable: String,
    },
    /// A `SELECT` expression of an aggregate query reads a variable that is neither a key nor aggregated.
    UngroupedExpressionRead {
        /// The variable the expression defines.
        target: String,
        /// The variable it reads.
        read: String,
    },
}

impl From<String> for SyntaxReason {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for SyntaxReason {
    fn from(message: &str) -> Self {
        Self::Message(message.to_owned())
    }
}

impl SyntaxReason {
    /// Original owned text of the reason; native reasons that carry none report zero.
    pub(crate) fn owned_text_bytes(&self) -> usize {
        fn token(found: Option<&OwnedToken>) -> usize {
            found.map_or(0, OwnedToken::owned_text_bytes)
        }
        match self {
            Self::Message(text) => text.capacity(),
            Self::Grammar(_) | Self::ValuesRowWidth { .. } | Self::PathRangeOrder { .. } => 0,
            Self::ScopeClash {
                introduced,
                variable,
                ..
            } => introduced.capacity() + variable.capacity(),
            Self::Expected { expected, found } => {
                token(found.as_ref())
                    + match expected {
                        Expectation::Token(owned) => owned.owned_text_bytes(),
                        Expectation::Keyword(keyword) => keyword.capacity(),
                        Expectation::Description(_) => 0,
                    }
            }
            Self::TrailingToken { found } | Self::ConstraintExpected { found, .. } => {
                token(found.as_ref())
            }
            Self::EmptyModifierClause { .. } => 0,
            Self::PrefixDeclarationNotBare {
                prefix: first,
                local: second,
            }
            | Self::InvalidBaseDirection {
                direction: first,
                tag: second,
            } => first.capacity() + second.capacity(),
            Self::InvalidLanguageTag { tag: text, .. }
            | Self::UnknownExtensionFunction { iri: text }
            | Self::StarOutsideCount { function: text }
            | Self::RepeatedUnfoldTarget { variable: text } => text.capacity(),
            Self::Iri(reason) => reason
                .validation_error()
                .map_or(0, purrdf_iri::IriError::owned_text_bytes),
            Self::UndeclaredPrefix { prefix: text }
            | Self::DuplicateValuesVariable { variable: text }
            | Self::BadInteger { lexical: text }
            | Self::PathBoundNotU32 { lexical: text }
            | Self::RepeatedBoundClause { keyword: text }
            | Self::UngroupedProjection { variable: text }
            | Self::ReusedBlankLabel { label: text, .. }
            | Self::ArgumentCount { name: text, .. }
            | Self::TargetInScope { variable: text, .. } => text.capacity(),
            Self::UngroupedExpressionRead { target, read } => target.capacity() + read.capacity(),
            // The observer's shared name retains its existing allocation owner.
            Self::Scope(_) => 0,
        }
    }
}

impl fmt::Display for SyntaxReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(text) => f.write_str(text),
            Self::Grammar(text) => f.write_str(text),
            Self::Expected { expected, found } => {
                write!(f, "expected {expected}, found {found:?}")
            }
            Self::TrailingToken { found } => write!(f, "unexpected trailing token {found:?}"),
            Self::ConstraintExpected { construct, found } => write!(
                f,
                "{construct} expects a Constraint (a bracketed expression, a built-in call or a function call), found {found:?}"
            ),
            Self::PrefixDeclarationNotBare { prefix, local } => write!(
                f,
                "PREFIX declaration must be a bare namespace, found {prefix}:{local}"
            ),
            Self::EmptyModifierClause { clause } => write!(
                f,
                "{} needs at least one {}",
                clause.keywords(),
                clause.condition()
            ),
            Self::UnknownExtensionFunction { iri } => {
                write!(f, "unknown extension function <{iri}>")
            }
            Self::StarOutsideCount { function } => write!(
                f,
                "`*` is only valid inside COUNT(...); {function} does not accept an empty exprlist"
            ),
            Self::RepeatedUnfoldTarget { variable } => write!(
                f,
                "UNFOLD binds ?{variable} twice; its two targets must be distinct variables"
            ),
            Self::InvalidBaseDirection { direction, tag } => write!(
                f,
                "invalid base direction `--{direction}` in `@{tag}`: must be exactly `ltr` or `rtl` (lower case)"
            ),
            Self::InvalidLanguageTag { tag, cause } => write!(
                f,
                "invalid language tag `@{tag}`: {cause} [{}]",
                cause.diagnostic_code()
            ),
            Self::Iri(reason) => fmt::Display::fmt(reason, f),
            Self::UndeclaredPrefix { prefix } => write!(f, "undeclared prefix {prefix:?}"),
            Self::ReusedBlankLabel {
                label,
                scope: LabelScope::UpdateOperation,
            } => write!(
                f,
                "blank node label _:{label} is reused across update operations"
            ),
            Self::ReusedBlankLabel {
                label,
                scope: LabelScope::BasicGraphPattern,
            } => write!(
                f,
                "blank node label _:{label} is used in two different basic graph patterns; a blank node label is scoped to the one basic graph pattern it appears in"
            ),
            Self::DuplicateValuesVariable { variable } => {
                write!(f, "duplicate variable ?{variable} in VALUES clause")
            }
            Self::ValuesRowWidth { cells, variables } => {
                write!(
                    f,
                    "VALUES row has {cells} cells for {variables} variable(s)"
                )
            }
            Self::BadInteger { lexical } => write!(f, "bad integer {lexical:?}"),
            Self::PathBoundNotU32 { lexical } => {
                write!(f, "path range bound {lexical:?} is not a valid u32")
            }
            Self::PathRangeOrder { lower, upper } => {
                write!(
                    f,
                    "path range lower bound {lower} exceeds upper bound {upper}"
                )
            }
            Self::RepeatedBoundClause { keyword } => write!(
                f,
                "repeated {keyword} clause: LimitOffsetClauses allows at most one LIMIT and at most one OFFSET, in either order"
            ),
            Self::ArgumentCount {
                name,
                min,
                max,
                found,
            } => {
                write!(f, "{name} takes ")?;
                match max {
                    Some(max) if max == min => write!(f, "exactly {min}")?,
                    Some(max) => write!(f, "{min} to {max}")?,
                    None => write!(f, "at least {min}")?,
                }
                write!(f, " argument(s), got {found}")
            }
            Self::TargetInScope { target, variable } => match target {
                ScopeTarget::Bind => write!(
                    f,
                    "BIND target ?{variable} is already in scope in the group graph pattern"
                ),
                ScopeTarget::Unfold => write!(
                    f,
                    "UNFOLD target ?{variable} is already in scope in the group graph pattern"
                ),
                ScopeTarget::GroupBy => write!(
                    f,
                    "GROUP BY target ?{variable} is already in scope in the WHERE clause or an earlier GROUP BY condition"
                ),
                ScopeTarget::SelectExpression => {
                    write!(
                        f,
                        "SELECT expression target ?{variable} is already in scope"
                    )
                }
            },
            Self::ScopeClash {
                introduced,
                variable,
                construct,
                clause,
            } => write!(
                f,
                "{introduced} ?{variable} inside {construct} is already in scope on {clause}"
            ),
            Self::Scope(error) => fmt::Display::fmt(error, f),
            Self::UngroupedProjection { variable } => write!(
                f,
                "SELECT projects ?{variable}, which is neither a GROUP BY key nor confined to an aggregate"
            ),
            Self::UngroupedExpressionRead { target, read } => write!(
                f,
                "SELECT expression for ?{target} reads ?{read}, which is neither a GROUP BY key nor confined to an aggregate"
            ),
        }
    }
}

impl std::error::Error for SyntaxReason {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Scope(error) => Some(error),
            Self::InvalidLanguageTag { cause, .. } => Some(cause),
            Self::Iri(reason) => Some(reason),
            _ => None,
        }
    }
}

fn found_value(found: Option<&OwnedToken>) -> ErrorValue<'_> {
    found.map_or(ErrorValue::Absent, |token| ErrorValue::Cause(token))
}

impl StructuredError for SyntaxReason {
    thin_rust_error::error_visit! {
        Message(message) => "sparql-syntax-message" { "message" => Message(message) },
        Grammar(text) => "sparql-syntax-grammar" { "text" => Text(text) },
        Expected { expected, found } => "sparql-syntax-expected" {
            "expected" => Cause(expected), "found" => Value(found_value(found.as_ref())),
        },
        TrailingToken { found } => "sparql-syntax-trailing-token" { "found" => Value(found_value(found.as_ref())) },
        ConstraintExpected { construct, found } => "sparql-syntax-constraint-expected" {
            "construct" => Text(construct), "found" => Value(found_value(found.as_ref())),
        },
        PrefixDeclarationNotBare { prefix, local } => "sparql-syntax-prefix-declaration-not-bare" {
            "prefix" => Text(prefix), "local" => Text(local),
        },
        EmptyModifierClause { clause } => "sparql-syntax-empty-modifier-clause" { "clause" => Record(clause) },
        UnknownExtensionFunction { iri } => "sparql-syntax-unknown-extension-function" { "iri" => Identifier(iri) },
        StarOutsideCount { function } => "sparql-syntax-star-outside-count" { "function" => Text(function) },
        RepeatedUnfoldTarget { variable } => "sparql-syntax-repeated-unfold-target" { "variable" => Text(variable) },
        InvalidBaseDirection { direction, tag } => "sparql-syntax-invalid-base-direction" {
            "direction" => Text(direction), "tag" => Text(tag),
        },
        InvalidLanguageTag { tag, cause } => "sparql-syntax-invalid-language-tag" {
            "tag" => Text(tag), "cause" => Cause(cause),
        },
        Iri(reason) => "sparql-syntax-iri" { "reason" => Cause(reason) },
        UndeclaredPrefix { prefix } => "sparql-syntax-undeclared-prefix" { "prefix" => Text(prefix) },
        ReusedBlankLabel { label, scope } => "sparql-syntax-reused-blank-label" {
            "label" => Text(label), "scope" => Record(scope),
        },
        DuplicateValuesVariable { variable } => "sparql-syntax-duplicate-values-variable" {
            "variable" => Text(variable),
        },
        ValuesRowWidth { cells, variables } => "sparql-syntax-values-row-width" {
            "cells" => Unsigned(*cells as u128), "variables" => Unsigned(*variables as u128),
        },
        BadInteger { lexical } => "sparql-syntax-bad-integer" { "lexical" => Text(lexical) },
        PathBoundNotU32 { lexical } => "sparql-syntax-path-bound" { "lexical" => Text(lexical) },
        PathRangeOrder { lower, upper } => "sparql-syntax-path-range-order" {
            "lower" => Unsigned(u128::from(*lower)), "upper" => Unsigned(u128::from(*upper)),
        },
        RepeatedBoundClause { keyword } => "sparql-syntax-repeated-bound-clause" { "keyword" => Text(keyword) },
        ArgumentCount { name, min, max, found } => "sparql-syntax-argument-count" {
            "name" => Text(name), "min" => Unsigned(*min as u128),
            "max" => Value(max.map_or(ErrorValue::Absent, |max| ErrorValue::Unsigned(max as u128))),
            "found" => Unsigned(*found as u128),
        },
        TargetInScope { target, variable } => "sparql-syntax-target-in-scope" {
            "target" => Record(target), "variable" => Text(variable),
        },
        ScopeClash { introduced, variable, construct, clause } => "sparql-syntax-scope-clash" {
            "introduced" => Text(introduced), "variable" => Text(variable),
            "construct" => Text(construct), "clause" => Text(clause),
        },
        Scope(error) => "sparql-syntax-scope" { "cause" => Cause(error) },
        UngroupedProjection { variable } => "sparql-syntax-ungrouped-projection" { "variable" => Text(variable) },
        UngroupedExpressionRead { target, read } => "sparql-syntax-ungrouped-expression-read" {
            "target" => Text(target), "read" => Text(read),
        },
    }
}
