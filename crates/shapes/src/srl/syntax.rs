// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The SPARQL 1.2 RL concrete syntax: a recursive-descent parser for the grammar of
//! SPARQL 1.2 RL §7 ("SPARQL-RL Grammar", W3C Working Draft 22 December 2026,
//! <https://www.w3.org/TR/2026/WD-sparql12-rl-20261222/>), producing the rule-set IR.
//!
//! "A SPARQL-RL Document is an RDF string encoded in UTF-8 [RFC3629] and starting with
//! the RuleSet production and conforming to the additional constraints defined in 7.6
//! Grammar." Every production of §7.6 is implemented here, one function per production
//! family, and each function's documentation quotes the productions it reads.
//!
//! # What is shared with SPARQL
//!
//! The terminals (§7.6 [127]–[161]) are SPARQL 1.2's terminals, so the document is
//! tokenized by `purrdf-sparql-algebra`'s lexer; SRL's three multi-character terminal
//! strings the SPARQL lexer splits — `':='`, `'<<('` and `')>>'` — are recognized as
//! two ADJACENT tokens, which is exactly the terminal string. The expressions (§7.6
//! [108]–[126]) are built as `purrdf-sparql-algebra` [`Expression`]s, the algebra SPARQL
//! evaluation already runs, over SRL's own productions: SRL's `BuiltInCall` is a strict
//! subset of SPARQL's ("Some functions are not included in the SRL syntax. There is no
//! COALESCE, nor BOUND. There are no hash functions. There is no RAND"), its
//! `ExprTripleTerm` admits a literal subject SPARQL's does not, and it has no `EXISTS`
//! ("The syntax of NOT limits the inner body to triple patterns and filters, and does not
//! allow nested patterns"), so parsing through SPARQL's expression production would
//! accept what SRL refuses and refuse what SRL accepts. The triple productions differ
//! the same way — SRL's property paths are "only … paths that can be expanded into
//! triple patterns", its `DATA` blocks admit no variable ("Variables are not allowed in a
//! DATA block"), and a body blank node must be local to one adjacent pattern block.
//!
//! # Grammar notes (§7.6)
//!
//! "1. The entry point of the grammar is RuleSet. 2. Keywords are case-insensitive
//! except for 'a' which is case-sensitive. 3. Escape sequences UCHAR and ECHAR are case
//! sensitive. 4. Variables are not allowed in a DATA block. 5. When tokenizing the input
//! and choosing grammar rules, the longest match is chosen. 6. The SPARQL-RL grammar is
//! LL(1) and LALR(1) when the rules with uppercased names are used as terminals."
//!
//! # Abbreviations
//!
//! Collections, blank-node property lists, reified triples, reifiers, annotation blocks
//! and property paths are expanded into triple patterns (templates, data triples) here,
//! as Turtle and SPARQL expand them: a collection into its `rdf:first`/`rdf:rest` chain
//! ending in `rdf:nil`, a reified triple `<< s p o ~ r >>` into `r rdf:reifies <<( s p o
//! )>>` (the reifier `r` fresh when omitted), an annotation block into triples about the
//! reifier the block follows (a fresh one when none precedes it), a path sequence
//! `s p1/p2 o` into `s p1 _:x . _:x p2 o` and an inverse `^p` into the swapped triple. A
//! fresh node is a blank node with a label no author label in the document starts with.
//! In a rule body a blank node "behave[s] like variables"; in a rule head it is fresh per
//! solution; in a data block it is a blank node of the data.

use ::purrdf_rdf::RdfTextDirection;
use purrdf_core::FastMap;
use purrdf_iri::{BaseIri, BaseOrigin, BaseScope, LineIndex, langtag};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_sparql_algebra::ParseError;
use purrdf_sparql_algebra::lexer::{Spanned, Token, tokenize};
use purrdf_sparql_algebra::{Args, ArithmeticOperator, Child, Expression, Function, Variable};

use super::Draft;
use super::ir::{Aggregate, Element, ElementRule, Group, PatternTerm, TriplePattern};
use crate::model::{rdf, xsd};
use crate::term::{Literal, NamedNode, Term, Triple};

/// A grammar constraint at a rule document token.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum GrammarRule {
    /// The first September VERSION follows a rule or data block.
    LateVersion,
    /// A document item starts with a directive, RULE or DATA.
    Document,
    /// BASE requires an IRI reference.
    BaseIri,
    /// PREFIX requires a namespace label.
    PrefixName,
    /// The given prefix label requires an IRI reference.
    PrefixIri(String),
    /// VERSION requires a string label.
    VersionLabel,
    /// SET requires a target variable.
    SetVariable,
    /// A path continues with an unsupported operator.
    PathOperator,
    /// DATA excludes variables.
    DataVariable,
    /// A predicate requires an IRI, a variable or the type abbreviation.
    Predicate,
    /// A path requires a step.
    PathStep,
    /// A path annotation requires a single triple.
    PathAnnotation,
    /// A collection requires a closing parenthesis.
    CollectionEnd,
    /// A reified triple requires term operands.
    ReifiedOperand,
    /// A triple term requires term or triple term operands.
    TripleOperand,
    /// An RDF term is required.
    Term,
    /// A blank node is required.
    Blank,
    /// An IRI is required.
    Iri,
    /// An IRI in a filter requires a function argument list.
    FilterCall,
    /// A filter requires a constraint.
    FilterConstraint,
    /// An expression is required.
    Expression,
    /// An expression triple term requires an IRI, literal or variable.
    ExpressionOperand,
    /// A built-in call is required.
    BuiltIn,
    /// A data predicate requires an IRI or the type abbreviation.
    DataPredicate,
}

impl thin_rust_error::StructuredError for GrammarRule {
    thin_rust_error::error_visit! {
        LateVersion => "srl-grammar-late-version" {},
        Document => "srl-grammar-document" {},
        BaseIri => "srl-grammar-base-iri" {},
        PrefixName => "srl-grammar-prefix-name" {},
        PrefixIri(prefix) => "srl-grammar-prefix-iri" { "prefix" => Text(prefix) },
        VersionLabel => "srl-grammar-version-label" {},
        SetVariable => "srl-grammar-set-variable" {},
        PathOperator => "srl-grammar-path-operator" {},
        DataVariable => "srl-grammar-data-variable" {},
        Predicate => "srl-grammar-predicate" {},
        PathStep => "srl-grammar-path-step" {},
        PathAnnotation => "srl-grammar-path-annotation" {},
        CollectionEnd => "srl-grammar-collection-end" {},
        ReifiedOperand => "srl-grammar-reified-operand" {},
        TripleOperand => "srl-grammar-triple-operand" {},
        Term => "srl-grammar-term" {},
        Blank => "srl-grammar-blank" {},
        Iri => "srl-grammar-iri" {},
        FilterCall => "srl-grammar-filter-call" {},
        FilterConstraint => "srl-grammar-filter-constraint" {},
        Expression => "srl-grammar-expression" {},
        ExpressionOperand => "srl-grammar-expression-operand" {},
        BuiltIn => "srl-grammar-built-in" {},
        DataPredicate => "srl-grammar-data-predicate" {},
    }
}

#[derive(Clone, Copy)]
struct Found<'a>(Option<&'a str>);

impl std::fmt::Display for Found<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(token) => write!(f, "`{token}`"),
            None => f.write_str("the end of the document"),
        }
    }
}

impl GrammarRule {
    fn describe(&self, f: &mut std::fmt::Formatter<'_>, token: Found<'_>) -> std::fmt::Result {
        match self {
            Self::LateVersion => write!(
                f,
                "the first VERSION directive follows a RULE or DATA block; SPARQL 1.2 RL section 7.1 says \"The version announcement SHOULD be made early in the document\", read as a must: announce the version before the first rule or data block"
            ),
            Self::Document => write!(
                f,
                "expected RULE, DATA, BASE, PREFIX, VERSION or IMPORTS, found {token}"
            ),
            Self::BaseIri => write!(f, "expected an IRIREF after BASE, found {token}"),
            Self::PrefixName => write!(
                f,
                "expected a PNAME_NS (`prefix:`) after PREFIX, found {token}"
            ),
            Self::PrefixIri(prefix) => write!(
                f,
                "expected an IRIREF after PREFIX {prefix}:, found {token}"
            ),
            Self::VersionLabel => write!(
                f,
                "expected a STRING_LITERAL1 or STRING_LITERAL2 version label after VERSION, found {token}"
            ),
            Self::SetVariable => write!(f, "expected a variable after `SET (`, found {token}"),
            Self::PathOperator => write!(
                f,
                "{token} after a property path: SPARQL 1.2 RL paths are sequences and inverses only (\"Property path syntax only covers paths that can be expanded into triple patterns. It does not allow the arbitrary length operators * and +\")"
            ),
            Self::DataVariable => write!(f, "variables are not allowed in a DATA block"),
            Self::Predicate => write!(
                f,
                "expected a predicate (an IRI, a variable or `a`), found {token}"
            ),
            Self::DataPredicate => write!(f, "expected a predicate (an IRI or `a`), found {token}"),
            Self::PathStep => write!(
                f,
                "expected a property path step (an IRI, `a`, `^` or `(`), found {token}; SPARQL 1.2 RL paths are sequences and inverses only (\"It does not allow the arbitrary length operators * and +\")"
            ),
            Self::PathAnnotation => write!(
                f,
                "a reifier or annotation block names ONE triple, and a property path of more than one step is not one triple"
            ),
            Self::CollectionEnd => write!(f, "unterminated collection"),
            Self::ReifiedOperand => write!(
                f,
                "a reified triple's subject and object are terms, found {token}"
            ),
            Self::TripleOperand => write!(
                f,
                "a triple term's subject and object are terms or triple terms, found {token}"
            ),
            Self::Term => write!(f, "expected an RDF term, found {token}"),
            Self::Blank => write!(f, "expected a blank node, found {token}"),
            Self::Iri => write!(f, "expected an IRI, found {token}"),
            Self::FilterCall => write!(
                f,
                "a FILTER constraint that is an IRI must be a function call `iri(…)`, found {token}"
            ),
            Self::FilterConstraint => write!(
                f,
                "expected a FILTER constraint (a bracketted expression, a built-in call or a function call), found {token}"
            ),
            Self::Expression => write!(f, "expected an expression, found {token}"),
            Self::ExpressionOperand => write!(
                f,
                "expected an IRI, a literal or a variable in a triple term, found {token}"
            ),
            Self::BuiltIn => write!(f, "expected a built-in call, found {token}"),
        }
    }
}

/// The original failure at a SPARQL rule syntax position.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyntaxRefusal {
    /// An expected production and the actual token, absent at end of input.
    Expected {
        /// The required terminal or production.
        expected: &'static str,
        /// Original token spelling.
        found: Option<String>,
    },
    /// The violated rule and the current token, absent at end of input.
    Grammar {
        /// Grammar condition.
        rule: GrammarRule,
        /// Original token spelling.
        found: Option<String>,
    },
    /// A prefixed name has no active namespace declaration.
    UndeclaredPrefix {
        /// Prefix label without the separator.
        prefix: String,
        /// Local name in the same token.
        local: String,
    },
    /// A call names a function outside the grammar.
    UnknownFunction {
        /// Authored spelling of the function.
        name: String,
        /// Applicable language restriction.
        reason: &'static str,
    },
    /// A built-in call violates its argument production.
    Arity {
        /// Authored spelling of the function.
        name: String,
        /// Inclusive lower bound.
        min: usize,
        /// Inclusive upper bound.
        max: usize,
        /// Count when a complete list was read. A NIL-only production
        /// refuses immediately at the first nonempty token.
        actual: Option<usize>,
    },
    /// The shared SPARQL tokenizer refused an input token.
    Lexer(Box<ParseError>),
    /// A literal has an invalid language tag.
    Language {
        /// Entire token after the at sign, including any direction.
        tag: String,
        /// Native language tag profile violation.
        cause: langtag::LanguageTagError,
    },
    /// A directional literal uses an unknown direction.
    Direction {
        /// Language before the separator.
        language: String,
        /// Direction after the separator.
        direction: String,
    },
    /// The caller supplied an unusable base IRI.
    Base {
        /// Caller input.
        iri: String,
        /// Original base validation failure.
        cause: Box<purrdf_iri::IriError>,
    },
    /// A BASE directive could not rebind the active base.
    Directive {
        /// Directive operand.
        iri: String,
        /// Original rebinding failure.
        cause: Box<purrdf_iri::IriError>,
    },
    /// An IRI reference failed to resolve.
    Reference {
        /// Reference as parsed.
        iri: String,
        /// Original resolution failure.
        cause: Box<purrdf_iri::IriError>,
    },
    /// A prefixed name expanded to an invalid IRI.
    Expansion {
        /// Prefix label.
        prefix: String,
        /// Local name.
        local: String,
        /// Expanded IRI.
        iri: String,
        /// Original validation failure.
        cause: Box<purrdf_iri::IriError>,
    },
}

impl std::fmt::Display for SyntaxRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Grammar { rule, found } => rule.describe(f, Found(found.as_deref())),
            Self::UndeclaredPrefix { prefix, .. } => write!(f, "undeclared prefix `{prefix}:`"),
            Self::UnknownFunction { name, reason } => {
                write!(f, "`{name}` is not a SPARQL 1.2 RL built-in call{reason}")
            }
            Self::Arity {
                name,
                min,
                max,
                actual,
            } => match actual {
                None => write!(f, "`{name}` takes no arguments: expected `()`"),
                Some(0) => write!(f, "`{name}` takes arguments: found `()`"),
                Some(count) => {
                    write!(f, "`{name}` takes {min}")?;
                    if min != max {
                        write!(f, " to {max}")?;
                    }
                    write!(
                        f,
                        " argument{}, found {count}",
                        if *max == 1 { "" } else { "s" }
                    )
                }
            },
            Self::Expected { expected, found } => write!(
                f,
                "expected `{expected}`, found {}",
                Found(found.as_deref())
            ),
            Self::Lexer(error) => error.fmt(f),
            Self::Language { tag, cause } => write!(f, "`@{tag}`: invalid language tag: {cause}"),
            Self::Direction {
                language,
                direction,
            } => write!(
                f,
                "`@{language}--{direction}`: the base direction `--{direction}` is neither `ltr` nor `rtl` (RDF 1.2 \
                 base directions are exactly these two, in lower case)"
            ),
            Self::Base { iri, cause } => write!(f, "the base IRI <{iri}> is unusable: {cause}"),
            Self::Directive { iri, cause } => write!(f, "BASE <{iri}>: {cause}"),
            Self::Reference { iri, cause } => write!(f, "<{iri}>: {cause}"),
            Self::Expansion {
                prefix,
                local,
                iri,
                cause,
            } => write!(
                f,
                "`{prefix}:{local}` expands to <{iri}>, which is not an IRI: {cause}"
            ),
        }
    }
}

thin_rust_error::error_sources!(SyntaxRefusal, patterns
    Self::Lexer(cause) => cause.as_ref(),
    Self::Language { cause, .. } => cause,
    Self::Base { cause, .. } | Self::Directive { cause, .. } | Self::Reference { cause, .. } | Self::Expansion { cause, .. } => cause.as_ref(),
);

impl thin_rust_error::StructuredError for SyntaxRefusal {
    thin_rust_error::error_visit! {
        Grammar { rule, found } => "srl-grammar" {
            "rule" => Record(rule),
            "found" => Value(found.as_deref().map_or(thin_rust_error::ErrorValue::Absent, thin_rust_error::ErrorValue::Text)),
        },
        UndeclaredPrefix { prefix, local } => "srl-undeclared-prefix" {
            "prefix" => Text(prefix), "local" => Text(local),
        },
        UnknownFunction { name, reason } => "srl-unknown-function" {
            "name" => Text(name), "reason" => Text(reason),
        },
        Arity { name, min, max, actual } => "srl-function-arity" {
            "name" => Text(name), "min" => Unsigned(*min as u128), "max" => Unsigned(*max as u128),
            "actual" => Value(actual.map_or(thin_rust_error::ErrorValue::Absent, |count| thin_rust_error::ErrorValue::Unsigned(count as u128))),
        },
        Expected { expected, found } => "srl-expected" {
            "expected" => Text(expected),
            "found" => Value(found.as_deref().map_or(thin_rust_error::ErrorValue::Absent, thin_rust_error::ErrorValue::Text)),
        },
        Lexer(cause) => "srl-lexer" { "cause" => Cause(cause.as_ref()) },
        Language { tag, cause } => "srl-language" { "tag" => Text(tag), "cause" => Cause(cause) },
        Direction { language, direction } => "srl-direction" {
            "language" => Text(language), "direction" => Text(direction),
        },
        Base { iri, cause } => "srl-base" { "iri" => Identifier(iri), "cause" => Cause(cause.as_ref()) },
        Directive { iri, cause } => "srl-base-directive" { "iri" => Identifier(iri), "cause" => Cause(cause.as_ref()) },
        Reference { iri, cause } => "srl-iri-reference" { "iri" => Identifier(iri), "cause" => Cause(cause.as_ref()) },
        Expansion { prefix, local, iri, cause } => "srl-iri-expansion" {
            "prefix" => Text(prefix), "local" => Text(local), "iri" => Identifier(iri), "cause" => Cause(cause.as_ref()),
        },
    }
}

/// A syntax error and its byte offset, or the original storage failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SyntaxError {
    Refused { offset: usize, cause: SyntaxRefusal },
    Storage(StorageError),
}

impl SyntaxError {
    fn retain(
        offset: usize,
        build: impl FnOnce(&mut Memory<'_, Resident>) -> Result<SyntaxRefusal, StorageError>,
    ) -> Self {
        build(&mut Memory::new(&mut Resident))
            .map_or_else(Self::Storage, |cause| Self::Refused { offset, cause })
    }
}

/// A parse result.
type Parse<T> = Result<T, SyntaxError>;

/// One parsed `Rule`.
#[derive(Debug, Clone)]
pub(crate) struct ParsedRule {
    /// `'RULE' iri?`: the rule's IRI, when written.
    pub(crate) iri: Option<NamedNode>,
    /// The rule.
    pub(crate) rule: ElementRule,
    /// The byte offset of the `RULE` keyword.
    pub(crate) offset: usize,
}

/// A parsed document.
#[derive(Debug, Clone, Default)]
pub(crate) struct Parsed {
    /// The rules, in document order.
    pub(crate) rules: Vec<ParsedRule>,
    /// The triples of every data block, in document order.
    pub(crate) data: Vec<[Term; 3]>,
    /// The `IMPORTS` IRIs, in document order.
    pub(crate) imports: Vec<NamedNode>,
    /// The `VERSION` labels, in document order.
    pub(crate) versions: Vec<String>,
}

/// Parse a SPARQL 1.2 RL document. `base` is the base IRI from outside the document
/// (§7.4: the encapsulating entity's or the retrieval URI's), if any.
pub(crate) fn parse(text: &str, base: Option<&str>, draft: Draft) -> Parse<Parsed> {
    let tokens = tokenize(text).map_err(|error| match error {
        ParseError::Storage(cause) => SyntaxError::Storage(cause),
        other => SyntaxError::retain(lex_offset(&other), |memory| {
            memory.boxed(other).map(SyntaxRefusal::Lexer)
        }),
    })?;
    let base = match base {
        None => BaseScope::empty(),
        Some(iri) => BaseScope::rooted(
            BaseIri::parse(iri).map_err(|error| {
                SyntaxError::retain(0, |memory| {
                    Ok(SyntaxRefusal::Base {
                        iri: memory.string(iri)?,
                        cause: memory.boxed(error)?,
                    })
                })
            })?,
            BaseOrigin::Caller,
        ),
    };
    let mut anon_prefix = String::from("srl-anon-");
    while tokens.iter().any(
        |t| matches!(&t.token, Token::BlankNodeLabel(label) if label.starts_with(anon_prefix.as_str())),
    ) {
        anon_prefix.insert(0, 'x');
    }
    let mut parser = SrlParser {
        draft,
        src: text,
        tokens,
        pos: 0,
        base,
        prefixes: FastMap::default(),
        anon_prefix,
        anon: 0,
    };
    parser.rule_set()
}

/// The byte offset a lexer error names.
fn lex_offset(error: &ParseError) -> usize {
    match error {
        ParseError::Lex { at, .. } | ParseError::Syntax { at, .. } => *at,
        _ => 0,
    }
}

/// Where a triple production is: its variables, verbs and blank nodes differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// A `DATA` block: no variables, `VerbData ::= iri | 'a'`.
    Data,
    /// A rule head: `Verb ::= VarOrIri | 'a'`.
    Head,
    /// A rule body: `( VerbPath | Var )`.
    Body,
}

/// A verb: a term (an IRI or a variable) or a property path.
#[derive(Debug, Clone)]
enum Verb {
    /// An IRI or a variable.
    Term(PatternTerm),
    /// A path of more than one step, or an inverse.
    Path(SrlPath),
}

/// `Path ::= PathSequence`, `PathSequence ::= PathEltOrInverse ( '/' PathEltOrInverse )*`,
/// `PathEltOrInverse ::= PathElt | '^' PathElt`, `PathElt ::= ( iri | 'a' | '(' Path ')' )`.
#[derive(Debug, Clone)]
enum SrlPath {
    /// One IRI step.
    Iri(NamedNode),
    /// `^` step.
    Inverse(Box<Self>),
    /// A sequence of two or more steps.
    Sequence(Vec<Self>),
}

/// The parser state.
struct SrlParser<'t> {
    draft: Draft,
    /// The document.
    src: &'t str,
    /// Its tokens.
    tokens: Vec<Spanned<'t>>,
    /// The cursor.
    pos: usize,
    /// The base IRIs in scope.
    base: BaseScope,
    /// The declared prefixes.
    prefixes: FastMap<String, String>,
    /// The label prefix of fresh blank nodes.
    anon_prefix: String,
    /// Fresh blank nodes minted so far.
    anon: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Body {
    Rule,
    Negation,
    Group,
}

impl<'t> SrlParser<'t> {
    // ── cursor ────────────────────────────────────────────────────────────────────

    fn peek(&self) -> Option<&Token<'t>> {
        self.tokens.get(self.pos).map(|t| &t.token)
    }

    fn peek_at(&self, ahead: usize) -> Option<&Token<'t>> {
        self.tokens.get(self.pos + ahead).map(|t| &t.token)
    }

    /// The byte offset of the current token (the end of the document at its end).
    fn offset(&self) -> usize {
        self.tokens
            .get(self.pos)
            .map_or(self.src.len(), |t| t.start)
    }

    /// Whether the tokens at `self.pos + ahead` and the one after it touch.
    fn adjacent(&self, ahead: usize) -> bool {
        match (
            self.tokens.get(self.pos + ahead),
            self.tokens.get(self.pos + ahead + 1),
        ) {
            (Some(a), Some(b)) => a.end == b.start,
            _ => false,
        }
    }

    fn at(&self, token: &Token<'_>) -> bool {
        self.peek() == Some(token)
    }

    fn eat(&mut self, token: &Token<'_>) -> bool {
        if self.at(token) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn found(&self, memory: &mut Memory<'_, Resident>) -> Result<Option<String>, StorageError> {
        self.tokens
            .get(self.pos)
            .map(|token| memory.string(&self.src[token.start..token.end]))
            .transpose()
    }

    fn grammar<T>(&self, rule: GrammarRule) -> Parse<T> {
        Err(SyntaxError::retain(self.offset(), |memory| {
            Ok(SyntaxRefusal::Grammar {
                rule,
                found: self.found(memory)?,
            })
        }))
    }

    fn expected<T>(&self, expected: &'static str) -> Parse<T> {
        Err(SyntaxError::retain(self.offset(), |memory| {
            Ok(SyntaxRefusal::Expected {
                expected,
                found: self.found(memory)?,
            })
        }))
    }

    fn expect(&mut self, token: &Token<'_>, spelled: &'static str) -> Parse<()> {
        if self.eat(token) {
            Ok(())
        } else {
            self.expected(spelled)
        }
    }

    fn at_kw(&self, keyword: &str) -> bool {
        matches!(self.peek(), Some(Token::Word(w)) if w.eq_ignore_ascii_case(keyword))
    }

    fn eat_kw(&mut self, keyword: &str) -> bool {
        if self.at_kw(keyword) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, keyword: &'static str) -> Parse<()> {
        if self.eat_kw(keyword) {
            Ok(())
        } else {
            self.expected(keyword)
        }
    }

    /// `'a'`, case-sensitively (grammar note 2).
    fn at_a(&self) -> bool {
        matches!(self.peek(), Some(Token::Word("a")))
    }

    /// `NIL ::= '(' WS* ')'`.
    fn at_nil(&self) -> bool {
        self.at(&Token::LParen) && matches!(self.peek_at(1), Some(Token::RParen))
    }

    /// `'<<('`: the two tokens `<<` `(`, touching.
    fn at_triple_term_open(&self) -> bool {
        self.at(&Token::TripleOpen)
            && matches!(self.peek_at(1), Some(Token::LParen))
            && self.adjacent(0)
    }

    /// `'<<'` opening a reified triple (not the `'<<('` of a triple term).
    fn at_reified_open(&self) -> bool {
        self.at(&Token::TripleOpen) && !self.at_triple_term_open()
    }

    fn expect_triple_term_open(&mut self) -> Parse<()> {
        if self.at_triple_term_open() {
            self.pos += 2;
            Ok(())
        } else {
            self.expected("<<(")
        }
    }

    /// `')>>'`: the two tokens `)` `>>`, touching.
    fn expect_triple_term_close(&mut self) -> Parse<()> {
        if self.at(&Token::RParen)
            && matches!(self.peek_at(1), Some(Token::TripleClose))
            && self.adjacent(0)
        {
            self.pos += 2;
            Ok(())
        } else {
            self.expected(")>>")
        }
    }

    /// `':='`: the lexer reads it as the empty prefixed name `:` touching `=`.
    fn expect_assign_op(&mut self) -> Parse<()> {
        let colon = matches!(self.peek(), Some(Token::PrefixedName("", local)) if local.is_empty())
            && self.tokens[self.pos].end - self.tokens[self.pos].start == 1;
        if colon && matches!(self.peek_at(1), Some(Token::Eq)) && self.adjacent(0) {
            self.pos += 2;
            Ok(())
        } else {
            self.expected(":=")
        }
    }

    fn fresh(&mut self) -> PatternTerm {
        self.anon += 1;
        PatternTerm::BlankNode(format!("{}{}", self.anon_prefix, self.anon))
    }

    // ── [1]–[12] rule set, prologue, rule, data ────────────────────────────────────

    /// `[1] RuleSet ::= RuleOrDataBlock`,
    /// `[2] RuleOrDataBlock ::= Prologue ( RuleOrData+ ( Prologue1 RuleOrData* )* )?`,
    /// `[3] RuleOrData ::= Rule | Data`, `[4] Prologue ::= Prologue1*`.
    ///
    /// Declarations can precede any number of rule and data blocks.
    ///
    /// §7.1 treats VERSION as a hint for what follows it. The September
    /// profile keeps its early first announcement requirement.
    fn rule_set(&mut self) -> Parse<Parsed> {
        let mut out = Parsed::default();
        let mut seen_block = false;
        loop {
            if self.at_rule_or_data() {
                self.rule_or_data(&mut out)?;
                seen_block = true;
            } else if self.draft == Draft::September2026
                && seen_block
                && out.versions.is_empty()
                && self.at_kw("VERSION")
            {
                return self.grammar(GrammarRule::LateVersion);
            } else if !self.prologue1(&mut out)? {
                break;
            }
        }
        if self.pos < self.tokens.len() {
            return self.grammar(GrammarRule::Document);
        }
        Ok(out)
    }

    fn at_rule_or_data(&self) -> bool {
        self.at_kw("RULE") || self.at_kw("DATA")
    }

    fn rule_or_data(&mut self, out: &mut Parsed) -> Parse<()> {
        if self.at_kw("RULE") {
            let rule = self.rule()?;
            out.rules.push(rule);
            Ok(())
        } else {
            self.data(out)
        }
    }

    /// `[5] Prologue1 ::= BaseDecl | PrefixDecl | VersionDecl | ImportsDecl`,
    /// `[6] BaseDecl ::= 'BASE' IRIREF`, `[7] PrefixDecl ::= 'PREFIX' PNAME_NS IRIREF`,
    /// `[8] VersionDecl ::= 'VERSION' VersionSpecifier`,
    /// `[9] VersionSpecifier ::= STRING_LITERAL1 | STRING_LITERAL2`,
    /// `[10] ImportsDecl ::= 'IMPORTS' iri`. Returns whether one was read.
    ///
    /// §7.4: "Each BASE directive sets a new In-Scope Base URI, relative to the previous
    /// one." §7.1: "Multiple VERSION directives may appear in a SPARQL-RL Document"; the
    /// only version label the specification defines is `"1.2"`, and a label is recorded
    /// as written.
    fn prologue1(&mut self, out: &mut Parsed) -> Parse<bool> {
        let at = self.offset();
        if self.eat_kw("BASE") {
            let Some(Token::Iri(directive)) = self.peek().cloned() else {
                return self.grammar(GrammarRule::BaseIri);
            };
            let position = LineIndex::new(self.src).locate(self.src, at);
            self.base
                .rebind(
                    &directive,
                    BaseOrigin::Directive {
                        line: position.line,
                        column: position.column,
                    },
                )
                .map_err(|error| {
                    SyntaxError::retain(self.offset(), |memory| {
                        Ok(SyntaxRefusal::Directive {
                            iri: memory.string(&directive)?,
                            cause: memory.boxed(error)?,
                        })
                    })
                })?;
            self.pos += 1;
            Ok(true)
        } else if self.eat_kw("PREFIX") {
            let prefix = match self.peek() {
                Some(Token::PrefixedName(prefix, local)) if local.is_empty() => {
                    (*prefix).to_owned()
                }
                _ => {
                    return self.grammar(GrammarRule::PrefixName);
                }
            };
            self.pos += 1;
            let Some(Token::Iri(iri)) = self.peek().cloned() else {
                return self.grammar(GrammarRule::PrefixIri(prefix));
            };
            let resolved = self.resolve(&iri)?;
            self.pos += 1;
            self.prefixes.insert(prefix, resolved);
            Ok(true)
        } else if self.eat_kw("VERSION") {
            match self.peek() {
                Some(Token::StringLit(label)) => {
                    out.versions.push(label.to_string());
                    self.pos += 1;
                    Ok(true)
                }
                _ => self.grammar(GrammarRule::VersionLabel),
            }
        } else if self.eat_kw("IMPORTS") {
            let iri = self.iri()?;
            out.imports.push(iri);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn ground_qualifier(&mut self) -> bool {
        self.eat_kw(match self.draft {
            Draft::December2026 => "GROUND",
            Draft::September2026 => "DATA",
        })
    }

    /// `[11] Rule ::= 'RULE' iri? HeadTemplate 'WHERE' 'GROUND'? BodyPattern`.
    fn rule(&mut self) -> Parse<ParsedRule> {
        let offset = self.offset();
        self.expect_kw("RULE")?;
        let iri = if matches!(self.peek(), Some(Token::Iri(_) | Token::PrefixedName(..))) {
            Some(self.iri()?)
        } else {
            None
        };
        let head = self.head_template()?;
        self.expect_kw("WHERE")?;
        let data = self.ground_qualifier();
        let body = self.body_pattern()?;
        Ok(ParsedRule {
            iri,
            rule: ElementRule {
                head,
                body,
                data,
                draft: self.draft,
                base_iri: self.base.current().map(|scope| {
                    purrdf_sparql_algebra::NamedNode::new_unchecked(scope.iri().as_str())
                }),
            },
            offset,
        })
    }

    /// `[12] Data ::= 'DATA' '{' DataTriplesBlock? '}'`,
    /// `[30] DataTriplesBlock ::= TriplesSameSubjectData ( '.' DataTriplesBlock? )?`.
    fn data(&mut self, out: &mut Parsed) -> Parse<()> {
        self.expect_kw("DATA")?;
        self.expect(&Token::LBrace, "{")?;
        let mut triples = Vec::new();
        if !self.at(&Token::RBrace) {
            self.triples_block(Place::Data, &mut triples)?;
        }
        self.expect(&Token::RBrace, "}")?;
        for triple in triples {
            out.data.push([
                ground(triple.subject),
                ground(triple.predicate),
                ground(triple.object),
            ]);
        }
        Ok(())
    }

    /// `[13] HeadTemplate ::= '{' HeadTemplateBlock? '}'`,
    /// `[52] HeadTemplateBlock ::= TriplesBlockTemplate`,
    /// `[53] TriplesBlockTemplate ::= TriplesSameSubjectTemplate ( '.' TriplesBlockTemplate? )?`.
    fn head_template(&mut self) -> Parse<Vec<TriplePattern>> {
        self.expect(&Token::LBrace, "{")?;
        let mut head = Vec::new();
        if !self.at(&Token::RBrace) {
            self.triples_block(Place::Head, &mut head)?;
        }
        self.expect(&Token::RBrace, "}")?;
        Ok(head)
    }

    /// `[14] BodyPattern ::= '{' BodyTriplesBlock? ( BodyNotTriples '.'? BodyTriplesBlock? )* '}'`,
    /// `[15] BodyNotTriples ::= Filter | Negation | Assignment | GroupAggregate`.
    fn body_pattern(&mut self) -> Parse<Vec<Element>> {
        self.expect(&Token::LBrace, "{")?;
        let body = self.body_sequence(Body::Rule)?;
        self.expect(&Token::RBrace, "}")?;
        Ok(body)
    }

    /// BodyPattern, NegationPattern or GroupPattern under productions 14–24.
    fn body_sequence(&mut self, body: Body) -> Parse<Vec<Element>> {
        let mut elements = Vec::new();
        let at_not_triples = |p: &Self| {
            p.at_kw("FILTER")
                || (body != Body::Negation && p.at_kw("SET"))
                || (body == Body::Rule
                    && (p.at_kw("NOT") || (p.draft == Draft::December2026 && p.at_kw("GROUP"))))
        };
        if !at_not_triples(self) && !self.at(&Token::RBrace) {
            let mut triples = Vec::new();
            self.triples_block(Place::Body, &mut triples)?;
            elements.extend(triples.into_iter().map(Element::Pattern));
        }
        while at_not_triples(self) {
            elements.push(self.body_not_triples()?);
            self.eat(&Token::Dot);
            if !at_not_triples(self) && !self.at(&Token::RBrace) {
                let mut triples = Vec::new();
                self.triples_block(Place::Body, &mut triples)?;
                elements.extend(triples.into_iter().map(Element::Pattern));
            }
        }
        Ok(elements)
    }

    /// One non-triple element admitted by the enclosing sequence.
    fn body_not_triples(&mut self) -> Parse<Element> {
        if self.eat_kw("FILTER") {
            return Ok(Element::Filter(self.constraint()?));
        }
        if self.eat_kw("NOT") {
            let data = self.ground_qualifier();
            self.expect(&Token::LBrace, "{")?;
            let elements = self.body_sequence(Body::Negation)?;
            self.expect(&Token::RBrace, "}")?;
            return Ok(Element::Negation { elements, data });
        }
        if self.eat_kw("GROUP") {
            return self.group().map(Element::Group);
        }
        self.expect_kw("SET")?;
        self.expect(&Token::LParen, "(")?;
        let Some(Token::Variable(name)) = self.peek().cloned() else {
            return self.grammar(GrammarRule::SetVariable);
        };
        self.pos += 1;
        self.expect_assign_op()?;
        let expression = self.expression()?;
        self.expect(&Token::RParen, ")")?;
        Ok(Element::Assign {
            variable: name.to_owned(),
            expression,
        })
    }

    fn group_variable(&mut self) -> Parse<String> {
        let Some(Token::Variable(name)) = self.peek().cloned() else {
            return self.expected("variable");
        };
        self.pos += 1;
        Ok(name.to_owned())
    }

    /// GroupAggregate, ListVars and AggregationAssignments (§7, 22–27).
    fn group(&mut self) -> Parse<Group> {
        let mut keys = Vec::new();
        if self.eat_kw("BY") {
            loop {
                let key = self.group_variable()?;
                if !keys.contains(&key) {
                    keys.push(key);
                }
                if !matches!(self.peek(), Some(Token::Variable(_))) {
                    break;
                }
            }
        }
        self.expect(&Token::LBrace, "{")?;
        let pattern = self.body_sequence(Body::Group)?;
        self.expect(&Token::RBrace, "}")?;
        let mut assignments = Vec::new();
        if !self.eat(&Token::Anon) {
            self.expect(&Token::LBracket, "[")?;
            if !self.eat(&Token::RBracket) {
                loop {
                    let target = self.group_variable()?;
                    self.expect_assign_op()?;
                    assignments.push((target, self.aggregate()?));
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RBracket, "]")?;
            }
        }
        Ok(Group {
            keys,
            pattern,
            assignments,
        })
    }

    /// AggregationFunction and VarOrStar (§7, 28–29).
    fn aggregate(&mut self) -> Parse<Aggregate> {
        let result = if self.eat_kw("COUNT") {
            self.expect(&Token::LParen, "(")?;
            let distinct = self.eat_kw("DISTINCT");
            let variable = if self.eat(&Token::Star) {
                None
            } else {
                Some(self.group_variable()?)
            };
            Aggregate::Count { distinct, variable }
        } else {
            let build = if self.eat_kw("MIN") {
                Aggregate::Min
            } else if self.eat_kw("MAX") {
                Aggregate::Max
            } else if self.eat_kw("SUM") {
                Aggregate::Sum
            } else {
                return self.expected("COUNT, MIN, MAX or SUM");
            };
            self.expect(&Token::LParen, "(")?;
            build(self.group_variable()?)
        };
        self.expect(&Token::RParen, ")")?;
        Ok(result)
    }

    // ── triples ─────────────────────────────────────────────────────────────────────

    /// `TriplesBlock ::= TriplesSameSubject ( '.' TriplesBlock? )?` in each of its three
    /// spellings ([30], [53], [67]).
    fn triples_block(&mut self, ctx: Place, out: &mut Vec<TriplePattern>) -> Parse<()> {
        loop {
            self.triples_same_subject(ctx, out)?;
            if !self.eat(&Token::Dot) || !self.can_start_triples(ctx) {
                return Ok(());
            }
        }
    }

    /// Whether the current token can start a `TriplesSameSubject`.
    fn can_start_triples(&self, ctx: Place) -> bool {
        match self.peek() {
            Some(Token::Variable(_)) => ctx != Place::Data,
            Some(
                Token::Iri(_)
                | Token::PrefixedName(..)
                | Token::BlankNodeLabel(_)
                | Token::Anon
                | Token::StringLit(_)
                | Token::LongStringLit(_)
                | Token::Integer(_)
                | Token::Decimal(_)
                | Token::Double(_)
                | Token::Plus
                | Token::Minus
                | Token::LParen
                | Token::LBracket
                | Token::TripleOpen,
            ) => true,
            Some(Token::Word(_)) => self.at_word_literal(),
            _ => false,
        }
    }

    /// `[31] TriplesSameSubjectData ::= RDFTermData PropertyListNotEmptyData |
    /// TriplesNodeData PropertyListData | ReifiedTripleBlockData`,
    /// `[54] TriplesSameSubjectTemplate ::= VarOrRDFTerm PropertyListNotEmptyTemplate |
    /// TriplesNodeTemplate PropertyListTemplate | ReifiedTripleBlockTemplate`,
    /// `[69] TriplesSameSubjectPattern ::= VarOrRDFTerm PropertyListNotEmptyPattern |
    /// TriplesNodePattern PropertyListPattern | ReifiedTripleBlockPattern`, with
    /// `[45]`/`[65]`/`[68] ReifiedTripleBlock ::= ReifiedTriple PropertyList`.
    fn triples_same_subject(&mut self, ctx: Place, out: &mut Vec<TriplePattern>) -> Parse<()> {
        if self.at_reified_open()
            || self.at(&Token::LBracket)
            || (self.at(&Token::LParen) && !self.at_nil())
        {
            let subject = if self.at_reified_open() {
                self.reified_triple(ctx, out)?
            } else {
                self.triples_node(ctx, out)?
            };
            if self.can_start_verb(ctx) {
                self.property_list_not_empty(ctx, &subject, out)?;
            }
            return Ok(());
        }
        let subject = self.var_or_term(ctx)?;
        self.property_list_not_empty(ctx, &subject, out)
    }

    /// Whether the current token can start a verb in `ctx`.
    fn can_start_verb(&self, ctx: Place) -> bool {
        if self.at_a() {
            return true;
        }
        match self.peek() {
            Some(Token::Iri(_) | Token::PrefixedName(..)) => true,
            Some(Token::Variable(_)) => ctx != Place::Data,
            Some(Token::Caret | Token::LParen) => ctx == Place::Body,
            _ => false,
        }
    }

    /// `[33] PropertyListNotEmptyData ::= VerbData ObjectListData ( ';' ( VerbData
    /// ObjectListData )? )*`, `[56]` (templates, `Verb`), `[71]
    /// PropertyListNotEmptyPattern ::= ( VerbPath | Var ) ObjectListPattern ( ';' ( (
    /// VerbPath | Var ) ObjectListPattern )? )*`.
    fn property_list_not_empty(
        &mut self,
        ctx: Place,
        subject: &PatternTerm,
        out: &mut Vec<TriplePattern>,
    ) -> Parse<()> {
        loop {
            let verb = self.verb(ctx)?;
            self.object_list(ctx, subject, &verb, out)?;
            if !self.at(&Token::Semicolon) {
                return Ok(());
            }
            while self.eat(&Token::Semicolon) {}
            if !self.can_start_verb(ctx) {
                return Ok(());
            }
        }
    }

    /// `[34] VerbData ::= iri | 'a'`, `[88] Verb ::= VarOrIri | 'a'`, `[89] VerbPath ::=
    /// Path` (the body's `VerbPath | Var`).
    fn verb(&mut self, ctx: Place) -> Parse<Verb> {
        if ctx == Place::Body && !matches!(self.peek(), Some(Token::Variable(_))) {
            let path = self.path()?;
            if matches!(
                self.peek(),
                Some(Token::Star | Token::Question | Token::Pipe)
            ) {
                return self.grammar(GrammarRule::PathOperator);
            }
            return Ok(match path {
                SrlPath::Iri(iri) => Verb::Term(PatternTerm::Term(Term::NamedNode(iri))),
                path => Verb::Path(path),
            });
        }
        Ok(Verb::Term(self.simple_verb(ctx)?))
    }

    /// A verb without paths: `Verb ::= VarOrIri | 'a'` (`VerbData ::= iri | 'a'` in a
    /// data block).
    fn simple_verb(&mut self, ctx: Place) -> Parse<PatternTerm> {
        if self.at_a() {
            self.pos += 1;
            return Ok(iri_term(rdf::TYPE));
        }
        match self.peek() {
            Some(Token::Variable(name)) if ctx != Place::Data => {
                let name = (*name).to_owned();
                self.pos += 1;
                Ok(PatternTerm::Variable(name))
            }
            Some(Token::Variable(_)) => self.grammar(GrammarRule::DataVariable),
            Some(Token::Iri(_) | Token::PrefixedName(..)) => {
                Ok(PatternTerm::Term(Term::NamedNode(self.iri()?)))
            }
            _ => self.grammar(if ctx == Place::Data {
                GrammarRule::DataPredicate
            } else {
                GrammarRule::Predicate
            }),
        }
    }

    /// `[90] Path ::= PathSequence`,
    /// `[91] PathSequence ::= PathEltOrInverse ( '/' PathEltOrInverse )*`.
    fn path(&mut self) -> Parse<SrlPath> {
        let mut steps = vec![self.path_elt_or_inverse()?];
        while self.eat(&Token::Slash) {
            steps.push(self.path_elt_or_inverse()?);
        }
        Ok(if steps.len() == 1 {
            steps.pop().expect("one step")
        } else {
            SrlPath::Sequence(steps)
        })
    }

    /// `[92] PathEltOrInverse ::= PathElt | '^' PathElt`,
    /// `[93] PathElt ::= ( iri | 'a' | '(' Path ')' )`.
    fn path_elt_or_inverse(&mut self) -> Parse<SrlPath> {
        let inverse = self.eat(&Token::Caret);
        let elt = if self.at_a() {
            self.pos += 1;
            SrlPath::Iri(NamedNode::from(rdf::TYPE))
        } else if self.eat(&Token::LParen) {
            let path = self.path()?;
            self.expect(&Token::RParen, ")")?;
            path
        } else if matches!(self.peek(), Some(Token::Iri(_) | Token::PrefixedName(..))) {
            SrlPath::Iri(self.iri()?)
        } else {
            return self.grammar(GrammarRule::PathStep);
        };
        Ok(if inverse {
            SrlPath::Inverse(Box::new(elt))
        } else {
            elt
        })
    }

    /// `[35] ObjectListData ::= ObjectData ( ',' ObjectData )*` (and [57], [72]).
    fn object_list(
        &mut self,
        ctx: Place,
        subject: &PatternTerm,
        verb: &Verb,
        out: &mut Vec<TriplePattern>,
    ) -> Parse<()> {
        self.object(ctx, subject, verb, out)?;
        while self.eat(&Token::Comma) {
            self.object(ctx, subject, verb, out)?;
        }
        Ok(())
    }

    /// `[36] ObjectData ::= GraphNodeData AnnotationData`,
    /// `[58] ObjectTemplate ::= GraphNodeTemplate AnnotationTemplate`,
    /// `[73] ObjectPattern ::= GraphNodePattern AnnotationPattern`.
    fn object(
        &mut self,
        ctx: Place,
        subject: &PatternTerm,
        verb: &Verb,
        out: &mut Vec<TriplePattern>,
    ) -> Parse<()> {
        let object = self.graph_node(ctx, out)?;
        let triple = match verb {
            Verb::Term(predicate) => {
                let triple = TriplePattern::new(subject.clone(), predicate.clone(), object);
                out.push(triple.clone());
                Some(triple)
            }
            Verb::Path(path) => {
                let before = out.len();
                self.expand_path(subject.clone(), path, object, out);
                (out.len() == before + 1).then(|| out[before].clone())
            }
        };
        self.annotation(ctx, triple.as_ref(), out)
    }

    /// Expand `subject path object` into triple patterns.
    fn expand_path(
        &mut self,
        subject: PatternTerm,
        path: &SrlPath,
        object: PatternTerm,
        out: &mut Vec<TriplePattern>,
    ) {
        match path {
            SrlPath::Iri(iri) => out.push(TriplePattern::new(
                subject,
                PatternTerm::Term(Term::NamedNode(iri.clone())),
                object,
            )),
            SrlPath::Inverse(inner) => self.expand_path(object, inner, subject, out),
            SrlPath::Sequence(steps) => {
                let mut from = subject;
                for (index, step) in steps.iter().enumerate() {
                    let to = if index + 1 == steps.len() {
                        object.clone()
                    } else {
                        self.fresh()
                    };
                    self.expand_path(from, step, to.clone(), out);
                    from = to;
                }
            }
        }
    }

    /// `[41] AnnotationData ::= ( ReifierData | AnnotationBlockData )*`,
    /// `[42] AnnotationBlockData ::= '{|' PropertyListNotEmptyData '|}'`,
    /// `[43] ReifierData ::= '~' ReifierIdData?`, `[44] ReifierIdData ::= iri | BlankNode`;
    /// `[63]`/`[64]`/`[78]`/`[79]` and `[80] Reifier ::= '~' ReifierId?`,
    /// `[81] ReifierId ::= Var | iri | BlankNode` in templates and patterns.
    ///
    /// A reifier `r` of the triple `s p o` is the triple `r rdf:reifies <<( s p o )>>`,
    /// `r` fresh when not written; an annotation block holds triples about the reifier
    /// written just before it, or about a fresh reifier when none is.
    fn annotation(
        &mut self,
        ctx: Place,
        triple: Option<&TriplePattern>,
        out: &mut Vec<TriplePattern>,
    ) -> Parse<()> {
        let mut reifier: Option<PatternTerm> = None;
        loop {
            if !self.at(&Token::Tilde) && !self.at(&Token::AnnotationOpen) {
                return Ok(());
            }
            let Some(triple) = triple else {
                return self.grammar(GrammarRule::PathAnnotation);
            };
            if self.eat(&Token::Tilde) {
                let id = if self.can_start_reifier_id(ctx) {
                    self.reifier_id(ctx)?
                } else {
                    self.fresh()
                };
                out.push(reifies(id.clone(), triple));
                reifier = Some(id);
            } else {
                self.pos += 1;
                let id = match reifier.take() {
                    Some(id) => id,
                    None => {
                        let id = self.fresh();
                        out.push(reifies(id.clone(), triple));
                        id
                    }
                };
                self.property_list_not_empty(ctx, &id, out)?;
                self.expect(&Token::AnnotationClose, "|}")?;
            }
        }
    }

    fn can_start_reifier_id(&self, ctx: Place) -> bool {
        match self.peek() {
            Some(Token::Variable(_)) => ctx != Place::Data,
            Some(
                Token::Iri(_) | Token::PrefixedName(..) | Token::BlankNodeLabel(_) | Token::Anon,
            ) => true,
            _ => false,
        }
    }

    /// `ReifierIdData ::= iri | BlankNode`, `ReifierId ::= Var | iri | BlankNode`.
    fn reifier_id(&mut self, ctx: Place) -> Parse<PatternTerm> {
        match self.peek() {
            Some(Token::Variable(_)) if ctx == Place::Data => {
                self.grammar(GrammarRule::DataVariable)
            }
            Some(Token::Variable(name)) => {
                let name = (*name).to_owned();
                self.pos += 1;
                Ok(PatternTerm::Variable(name))
            }
            Some(Token::Iri(_) | Token::PrefixedName(..)) => {
                Ok(PatternTerm::Term(Term::NamedNode(self.iri()?)))
            }
            _ => self.blank_node(),
        }
    }

    /// `[37] GraphNodeData ::= RDFTermData | TriplesNodeData | ReifiedTripleData`,
    /// `[59] GraphNodeTemplate ::= VarOrRDFTerm | TriplesNodeTemplate | ReifiedTriple`,
    /// `[74] GraphNodePattern ::= VarOrRDFTerm | TriplesNodePattern | ReifiedTriple`.
    fn graph_node(&mut self, ctx: Place, out: &mut Vec<TriplePattern>) -> Parse<PatternTerm> {
        if self.at_reified_open() {
            self.reified_triple(ctx, out)
        } else if self.at(&Token::LBracket) || (self.at(&Token::LParen) && !self.at_nil()) {
            self.triples_node(ctx, out)
        } else {
            self.var_or_term(ctx)
        }
    }

    /// `[38] TriplesNodeData ::= CollectionData | BlankNodePropertyListData`,
    /// `[39] BlankNodePropertyListData ::= '[' PropertyListNotEmptyData ']'`,
    /// `[40] CollectionData ::= '(' GraphNodeData+ ')'` (and [60]–[62], [75]–[77]).
    fn triples_node(&mut self, ctx: Place, out: &mut Vec<TriplePattern>) -> Parse<PatternTerm> {
        if self.eat(&Token::LBracket) {
            let node = self.fresh();
            self.property_list_not_empty(ctx, &node, out)?;
            self.expect(&Token::RBracket, "]")?;
            return Ok(node);
        }
        self.expect(&Token::LParen, "(")?;
        let mut items = Vec::new();
        while !self.at(&Token::RParen) {
            if self.pos >= self.tokens.len() {
                return self.grammar(GrammarRule::CollectionEnd);
            }
            items.push(self.graph_node(ctx, out)?);
        }
        self.pos += 1;
        let vocab = purrdf_core::ListVocab {
            first: iri_term(rdf::FIRST),
            rest: iri_term(rdf::REST),
            nil: iri_term(rdf::NIL),
        };
        Ok(purrdf_core::build_rdf_list(
            items,
            &vocab,
            |_| self.fresh(),
            |subject, predicate, object| out.push(TriplePattern::new(subject, predicate, object)),
        ))
    }

    /// `ReifiedTriple ::= '<<' ReifiedTripleSubject Verb ReifiedTripleObject Reifier? '>>'`
    /// ([46], [82]), `ReifiedTripleSubject ::= Var | iri | RDFLiteral | NumericLiteral |
    /// BooleanLiteral | BlankNode | ReifiedTriple | TripleTerm` ([47], [48], [83], [84]).
    /// It denotes its reifier, and states `reifier rdf:reifies <<( s p o )>>`.
    fn reified_triple(&mut self, ctx: Place, out: &mut Vec<TriplePattern>) -> Parse<PatternTerm> {
        self.expect(&Token::TripleOpen, "<<")?;
        let subject = self.reified_component(ctx, out)?;
        let predicate = self.simple_verb(ctx)?;
        let object = self.reified_component(ctx, out)?;
        let id = if self.eat(&Token::Tilde) {
            if self.can_start_reifier_id(ctx) {
                self.reifier_id(ctx)?
            } else {
                self.fresh()
            }
        } else {
            self.fresh()
        };
        self.expect(&Token::TripleClose, ">>")?;
        out.push(reifies(
            id.clone(),
            &TriplePattern::new(subject, predicate, object),
        ));
        Ok(id)
    }

    fn reified_component(
        &mut self,
        ctx: Place,
        out: &mut Vec<TriplePattern>,
    ) -> Parse<PatternTerm> {
        if self.at_reified_open() {
            return self.reified_triple(ctx, out);
        }
        if self.at_nil() || self.at(&Token::LParen) || self.at(&Token::LBracket) {
            return self.grammar(GrammarRule::ReifiedOperand);
        }
        self.var_or_term(ctx)
    }

    /// `TripleTerm ::= '<<(' TripleTermSubject Verb TripleTermObject ')>>'` ([49], [85]),
    /// `TripleTermSubject ::= Var | iri | RDFLiteral | NumericLiteral | BooleanLiteral |
    /// BlankNode | TripleTerm` ([50], [51], [86], [87]).
    fn triple_term(&mut self, ctx: Place) -> Parse<PatternTerm> {
        self.expect_triple_term_open()?;
        let subject = self.triple_term_component(ctx)?;
        let predicate = self.simple_verb(ctx)?;
        let object = self.triple_term_component(ctx)?;
        self.expect_triple_term_close()?;
        Ok(make_triple(subject, predicate, object))
    }

    fn triple_term_component(&mut self, ctx: Place) -> Parse<PatternTerm> {
        if self.at_nil()
            || self.at(&Token::LParen)
            || self.at(&Token::LBracket)
            || self.at_reified_open()
        {
            return self.grammar(GrammarRule::TripleOperand);
        }
        self.var_or_term(ctx)
    }

    /// `[94] RDFTermData ::= iri | RDFLiteral | NumericLiteral | BooleanLiteral | BlankNode
    /// | NIL | TripleTermData`, `[95] VarOrRDFTerm ::= Var | iri | RDFLiteral |
    /// NumericLiteral | BooleanLiteral | BlankNode | NIL | TripleTerm`.
    fn var_or_term(&mut self, ctx: Place) -> Parse<PatternTerm> {
        if self.at_nil() {
            self.pos += 2;
            return Ok(iri_term(rdf::NIL));
        }
        if self.at_triple_term_open() {
            return self.triple_term(ctx);
        }
        match self.peek() {
            Some(Token::Variable(_)) if ctx == Place::Data => {
                self.grammar(GrammarRule::DataVariable)
            }
            Some(Token::Variable(name)) => {
                let name = (*name).to_owned();
                self.pos += 1;
                Ok(PatternTerm::Variable(name))
            }
            Some(Token::Iri(_) | Token::PrefixedName(..)) => {
                Ok(PatternTerm::Term(Term::NamedNode(self.iri()?)))
            }
            Some(Token::BlankNodeLabel(_) | Token::Anon) => self.blank_node(),
            _ => match self.literal()? {
                Some(literal) => Ok(PatternTerm::Term(Term::Literal(literal.term()))),
                None => self.grammar(GrammarRule::Term),
            },
        }
    }

    /// `[107] BlankNode ::= BLANK_NODE_LABEL | ANON`.
    fn blank_node(&mut self) -> Parse<PatternTerm> {
        match self.peek() {
            Some(Token::BlankNodeLabel(label)) => {
                let label = (*label).to_owned();
                self.pos += 1;
                Ok(PatternTerm::BlankNode(label))
            }
            Some(Token::Anon) => {
                self.pos += 1;
                Ok(self.fresh())
            }
            _ => self.grammar(GrammarRule::Blank),
        }
    }

    // ── terms ───────────────────────────────────────────────────────────────────────

    /// `[105] iri ::= IRIREF | PrefixedName`, `[106] PrefixedName ::= PNAME_LN | PNAME_NS`.
    fn iri(&mut self) -> Parse<NamedNode> {
        match self.peek().cloned() {
            Some(Token::Iri(reference)) => {
                let resolved = self.resolve(&reference)?;
                self.pos += 1;
                Ok(NamedNode::from(resolved.as_str()))
            }
            Some(Token::PrefixedName(prefix, local)) => {
                let Some(namespace) = self.prefixes.get(prefix) else {
                    return Err(SyntaxError::retain(self.offset(), |memory| {
                        Ok(SyntaxRefusal::UndeclaredPrefix {
                            prefix: memory.string(prefix)?,
                            local: memory.string(&local)?,
                        })
                    }));
                };
                let iri = format!("{namespace}{local}");
                if let Err(error) = purrdf_iri::parse(&iri) {
                    return Err(SyntaxError::retain(self.offset(), |memory| {
                        Ok(SyntaxRefusal::Expansion {
                            prefix: memory.string(prefix)?,
                            local: memory.string(&local)?,
                            iri,
                            cause: memory.boxed(error)?,
                        })
                    }));
                }
                self.pos += 1;
                Ok(NamedNode::from(iri.as_str()))
            }
            _ => self.grammar(GrammarRule::Iri),
        }
    }

    /// Resolve an IRI reference against the base in scope (§7.4).
    fn resolve(&self, reference: &str) -> Parse<String> {
        self.base
            .resolve(reference)
            .map(|iri| iri.as_str().to_owned())
            .map_err(|error| {
                SyntaxError::retain(self.offset(), |memory| {
                    Ok(SyntaxRefusal::Reference {
                        iri: memory.string(reference)?,
                        cause: memory.boxed(error)?,
                    })
                })
            })
    }

    /// `[98] RDFLiteral ::= String ( LANG_DIR | '^^' iri )?`,
    /// `[99] NumericLiteral`, `[103] BooleanLiteral ::= 'true' | 'false'`; `None` when the
    /// current token starts none of them.
    fn literal(&mut self) -> Parse<Option<Lit>> {
        // A NumericLiteralPositive/Negative is ONE terminal: the sign touches the numeral.
        let signed = matches!(self.peek(), Some(Token::Plus | Token::Minus))
            && matches!(
                self.peek_at(1),
                Some(Token::Integer(_) | Token::Decimal(_) | Token::Double(_))
            )
            && self.adjacent(0);
        let sign = if signed {
            let sign = if self.at(&Token::Minus) { "-" } else { "+" };
            self.pos += 1;
            sign
        } else {
            ""
        };
        let number = |lexical: &str, datatype: &str| Lit {
            lexical: format!("{sign}{lexical}"),
            datatype: Some(datatype.to_owned()),
            language: None,
        };
        let literal = match self.peek().cloned() {
            Some(Token::Integer(lexical)) => number(lexical, xsd::INTEGER),
            Some(Token::Decimal(lexical)) => number(lexical, xsd::DECIMAL),
            Some(Token::Double(lexical)) => number(lexical, xsd::DOUBLE),
            Some(Token::Word(w)) if self.at_word_literal() => Lit {
                lexical: w.to_ascii_lowercase(),
                datatype: Some(xsd::BOOLEAN.to_owned()),
                language: None,
            },
            Some(Token::StringLit(value) | Token::LongStringLit(value)) => {
                self.pos += 1;
                let value = value.into_owned();
                if let Some(Token::LangTag(tag)) = self.peek().cloned() {
                    let language = self.lang_dir(tag)?;
                    self.pos += 1;
                    return Ok(Some(Lit {
                        lexical: value,
                        datatype: None,
                        language: Some(language),
                    }));
                }
                if self.eat(&Token::HatHat) {
                    let datatype = self.iri()?;
                    return Ok(Some(Lit {
                        lexical: value,
                        datatype: Some(datatype.as_str().to_owned()),
                        language: None,
                    }));
                }
                return Ok(Some(Lit {
                    lexical: value,
                    datatype: Some(xsd::STRING.to_owned()),
                    language: None,
                }));
            }
            _ => return Ok(None),
        };
        self.pos += 1;
        Ok(Some(literal))
    }

    /// `[133] LANG_DIR ::= '@' [a-zA-Z]+ ('-' [a-zA-Z0-9]+)* ('--' [a-zA-Z]+)?`, with the
    /// base direction one of RDF 1.2's two: "The base direction … MUST be one of `ltr` or
    /// `rtl`" (RDF 1.2 Concepts §3.3), and the tag held to the workspace's one concrete-
    /// syntax language-tag profile, the profile every other RDF reader here applies.
    fn lang_dir(&self, tag: &str) -> Parse<(String, Option<RdfTextDirection>)> {
        let (language, direction) = match tag.split_once("--") {
            Some((language, token))
                if let Some(direction) = RdfTextDirection::from_str_token(token) =>
            {
                (language, Some(direction))
            }
            Some((language, direction)) => {
                return Err(SyntaxError::retain(self.offset(), |memory| {
                    Ok(SyntaxRefusal::Direction {
                        language: memory.string(language)?,
                        direction: memory.string(direction)?,
                    })
                }));
            }
            None => (tag, None),
        };
        if let Err(cause) =
            langtag::parse_with(language, langtag::Profile::ConcreteSyntaxLangtagBounded)
        {
            return Err(SyntaxError::retain(self.offset(), |memory| {
                Ok(SyntaxRefusal::Language {
                    tag: memory.string(tag)?,
                    cause,
                })
            }));
        }
        Ok((language.to_owned(), direction))
    }

    // ── expressions [108]–[126] ─────────────────────────────────────────────────────

    /// `[17] Constraint ::= BrackettedExpression | BuiltInCall | FunctionCall`,
    /// `[118] FunctionCall ::= iri ArgList`.
    fn constraint(&mut self) -> Parse<Expression> {
        match self.peek() {
            Some(Token::LParen) => self.bracketted(),
            Some(Token::Word(_)) if !self.at_word_literal() => self.builtin_call(),
            Some(Token::Iri(_) | Token::PrefixedName(..)) => {
                let iri = self.iri()?;
                if !self.at(&Token::LParen) {
                    return self.grammar(GrammarRule::FilterCall);
                }
                let args = self.arg_list()?.into();
                Ok(Expression::FunctionCall(
                    Function::Custom(algebra_iri(&iri)),
                    args,
                ))
            }
            _ => self.grammar(GrammarRule::FilterConstraint),
        }
    }

    fn at_word_literal(&self) -> bool {
        self.at_kw("true") || self.at_kw("false")
    }

    /// `[125] BrackettedExpression ::= '(' Expression ')'`.
    fn bracketted(&mut self) -> Parse<Expression> {
        self.expect(&Token::LParen, "(")?;
        let expression = self.expression()?;
        self.expect(&Token::RParen, ")")?;
        Ok(expression)
    }

    /// `[108] Expression ::= ConditionalOrExpression`,
    /// `[109] ConditionalOrExpression ::= ConditionalAndExpression ( '||'
    /// ConditionalAndExpression )*`.
    fn expression(&mut self) -> Parse<Expression> {
        let mut left = self.conditional_and()?;
        while self.eat(&Token::Or) {
            let right = self.conditional_and()?;
            left = Expression::or(left, right);
        }
        Ok(left)
    }

    /// `[110] ConditionalAndExpression ::= ValueLogical ( '&&' ValueLogical )*`,
    /// `[111] ValueLogical ::= RelationalExpression`.
    fn conditional_and(&mut self) -> Parse<Expression> {
        let mut left = self.relational()?;
        while self.eat(&Token::And) {
            let right = self.relational()?;
            left = Expression::and(left, right);
        }
        Ok(left)
    }

    /// `[112] RelationalExpression ::= NumericExpression ( '=' NumericExpression | '!='
    /// NumericExpression | '<' NumericExpression | '>' NumericExpression | '<='
    /// NumericExpression | '>=' NumericExpression | 'IN' ExpressionList | 'NOT' 'IN'
    /// ExpressionList )?`, `[113] NumericExpression ::= AdditiveExpression`.
    fn relational(&mut self) -> Parse<Expression> {
        let left = self.additive()?;
        let binary: Option<BinaryOp> = match self.peek() {
            Some(Token::Eq) => Some(Expression::Equal),
            Some(Token::Lt) => Some(Expression::Less),
            Some(Token::Gt) => Some(Expression::Greater),
            Some(Token::LtEq) => Some(Expression::LessOrEqual),
            Some(Token::GtEq) => Some(Expression::GreaterOrEqual),
            _ => None,
        };
        if let Some(op) = binary {
            self.pos += 1;
            let right = self.additive()?;
            return Ok(op(Child::new(left), Child::new(right)));
        }
        if self.eat(&Token::NotEq) {
            let right = self.additive()?;
            return Ok(Expression::Not(Child::new(Expression::Equal(
                Child::new(left),
                Child::new(right),
            ))));
        }
        if self.eat_kw("IN") {
            let list = self.expression_list()?.into();
            return Ok(Expression::In(Child::new(left), list));
        }
        if self.at_kw("NOT")
            && matches!(self.peek_at(1), Some(Token::Word(w)) if w.eq_ignore_ascii_case("IN"))
        {
            self.pos += 2;
            let list = self.expression_list()?.into();
            return Ok(Expression::Not(Child::new(Expression::In(
                Child::new(left),
                list,
            ))));
        }
        Ok(left)
    }

    /// `[114] AdditiveExpression ::= MultiplicativeExpression ( '+' MultiplicativeExpression
    /// | '-' MultiplicativeExpression | ( NumericLiteralPositive | NumericLiteralNegative )
    /// ( ( '*' UnaryExpression ) | ( '/' UnaryExpression ) )* )*`.
    ///
    /// The third alternative — `?a -1`, a signed numeral directly after an operand — is
    /// `?a + (-1)`, and `?a -1 * 2` is `?a + (-1 * 2)`. The lexer gives the sign its own
    /// token, so both read here as the binary operator: `?a - 1` and `?a - (1 * 2)` denote
    /// the same value as the grammar's reading in every numeric type, since negation is
    /// exact.
    fn additive(&mut self) -> Parse<Expression> {
        let mut left = self.multiplicative()?;
        loop {
            if self.eat(&Token::Plus) {
                let right = self.multiplicative()?;
                left = Expression::arithmetic(left, ArithmeticOperator::Add, right);
            } else if self.eat(&Token::Minus) {
                let right = self.multiplicative()?;
                left = Expression::arithmetic(left, ArithmeticOperator::Subtract, right);
            } else {
                return Ok(left);
            }
        }
    }

    /// `[115] MultiplicativeExpression ::= UnaryExpression ( '*' UnaryExpression | '/'
    /// UnaryExpression )*`.
    fn multiplicative(&mut self) -> Parse<Expression> {
        let mut left = self.unary()?;
        loop {
            if self.eat(&Token::Star) {
                let right = self.unary()?;
                left = Expression::arithmetic(left, ArithmeticOperator::Multiply, right);
            } else if self.eat(&Token::Slash) {
                let right = self.unary()?;
                left = Expression::arithmetic(left, ArithmeticOperator::Divide, right);
            } else {
                return Ok(left);
            }
        }
    }

    /// `[116] UnaryExpression ::= '!' PrimaryExpression | '+' PrimaryExpression | '-'
    /// PrimaryExpression | PrimaryExpression`.
    fn unary(&mut self) -> Parse<Expression> {
        if self.eat(&Token::Bang) {
            return Ok(Expression::Not(Child::new(self.primary()?)));
        }
        if self.eat(&Token::Plus) {
            return Ok(Expression::UnaryPlus(Child::new(self.primary()?)));
        }
        if self.eat(&Token::Minus) {
            return Ok(Expression::UnaryMinus(Child::new(self.primary()?)));
        }
        self.primary()
    }

    /// `[117] PrimaryExpression ::= BrackettedExpression | BuiltInCall | iriOrFunction |
    /// RDFLiteral | NumericLiteral | BooleanLiteral | Var | ExprTripleTerm`,
    /// `[121] iriOrFunction ::= iri ArgList?`.
    fn primary(&mut self) -> Parse<Expression> {
        if self.at_triple_term_open() {
            return self.expr_triple_term();
        }
        match self.peek() {
            Some(Token::LParen) => self.bracketted(),
            Some(Token::Variable(name)) => {
                let variable = Variable::new(*name);
                self.pos += 1;
                Ok(Expression::Variable(variable))
            }
            Some(Token::Iri(_) | Token::PrefixedName(..)) => {
                let iri = self.iri()?;
                if self.at(&Token::LParen) {
                    let args = self.arg_list()?.into();
                    Ok(Expression::FunctionCall(
                        Function::Custom(algebra_iri(&iri)),
                        args,
                    ))
                } else {
                    Ok(Expression::NamedNode(algebra_iri(&iri)))
                }
            }
            Some(Token::Word(_)) if !self.at_word_literal() => self.builtin_call(),
            _ => match self.literal()? {
                Some(literal) => Ok(Expression::Literal(literal.algebra())),
                None => self.grammar(GrammarRule::Expression),
            },
        }
    }

    /// `[122] ExprTripleTerm ::= '<<(' ExprTripleTermSubject Verb ExprTripleTermObject
    /// ')>>'`, `[123] ExprTripleTermSubject ::= iri | RDFLiteral | NumericLiteral |
    /// BooleanLiteral | Var`, `[124] ExprTripleTermObject ::= iri | RDFLiteral |
    /// NumericLiteral | BooleanLiteral | Var | ExprTripleTerm` — the SPARQL `TRIPLE`
    /// function of its three components.
    fn expr_triple_term(&mut self) -> Parse<Expression> {
        self.expect_triple_term_open()?;
        let subject = self.expr_triple_component(false)?;
        let predicate = match self.simple_verb(Place::Head)? {
            PatternTerm::Variable(name) => Expression::Variable(Variable::new(name)),
            PatternTerm::Term(Term::NamedNode(iri)) => Expression::NamedNode(algebra_iri(&iri)),
            other => unreachable!("a verb is an IRI or a variable, not {other:?}"),
        };
        let object = self.expr_triple_component(true)?;
        self.expect_triple_term_close()?;
        Ok(Expression::FunctionCall(
            Function::Triple,
            Args::from([subject, predicate, object]),
        ))
    }

    fn expr_triple_component(&mut self, object: bool) -> Parse<Expression> {
        if object && self.at_triple_term_open() {
            return self.expr_triple_term();
        }
        match self.peek() {
            Some(Token::Variable(name)) => {
                let variable = Variable::new(*name);
                self.pos += 1;
                Ok(Expression::Variable(variable))
            }
            Some(Token::Iri(_) | Token::PrefixedName(..)) => {
                Ok(Expression::NamedNode(algebra_iri(&self.iri()?)))
            }
            _ => match self.literal()? {
                Some(literal) => Ok(Expression::Literal(literal.algebra())),
                None => self.grammar(GrammarRule::ExpressionOperand),
            },
        }
    }

    /// `[119] ArgList ::= NIL | '(' Expression ( ',' Expression )* ')'`.
    fn arg_list(&mut self) -> Parse<Vec<Expression>> {
        self.expression_list()
    }

    /// `[120] ExpressionList ::= NIL | '(' Expression ( ',' Expression )* ')'`.
    fn expression_list(&mut self) -> Parse<Vec<Expression>> {
        if self.at_nil() {
            self.pos += 2;
            return Ok(Vec::new());
        }
        self.expect(&Token::LParen, "(")?;
        let mut list = vec![self.expression()?];
        while self.eat(&Token::Comma) {
            list.push(self.expression()?);
        }
        self.expect(&Token::RParen, ")")?;
        Ok(list)
    }

    fn arity_error(
        &self,
        name: &str,
        min: usize,
        max: usize,
        actual: Option<usize>,
    ) -> SyntaxError {
        SyntaxError::retain(self.offset(), |memory| {
            Ok(SyntaxRefusal::Arity {
                name: memory.string(name)?,
                min,
                max,
                actual,
            })
        })
    }

    /// `[126] BuiltInCall`: SRL's own list, each with the arity its production spells.
    fn builtin_call(&mut self) -> Parse<Expression> {
        let Some(Token::Word(name)) = self.peek().cloned() else {
            return self.grammar(GrammarRule::BuiltIn);
        };
        let upper = name.to_ascii_uppercase();
        let Some(builtin) = builtin(&upper) else {
            let why = match upper.as_str() {
                "COALESCE" | "BOUND" => " (SPARQL 1.2 RL §5: \"There is no COALESCE, nor BOUND\")",
                "RAND" => " (SPARQL 1.2 RL §5: \"There is no RAND\")",
                "MD5" | "SHA1" | "SHA256" | "SHA384" | "SHA512" => {
                    " (SPARQL 1.2 RL §5: \"There are no hash functions\")"
                }
                "EXISTS" => {
                    " (SPARQL 1.2 RL §5: \"The syntax of NOT limits the inner body to triple \
                     patterns and filters, and does not allow nested patterns, unlike SPARQL \
                     FILTER NOT EXISTS\")"
                }
                _ => "",
            };
            return Err(SyntaxError::retain(self.offset(), |memory| {
                Ok(SyntaxRefusal::UnknownFunction {
                    name: memory.string(name)?,
                    reason: why,
                })
            }));
        };
        self.pos += 1;
        let args = match builtin.arity {
            Arity::Nil => {
                if !self.at_nil() {
                    return Err(self.arity_error(name, 0, 0, None));
                }
                self.pos += 2;
                Vec::new()
            }
            Arity::List => self.expression_list()?,
            Arity::Range(min, max) if min > 0 && self.at_nil() => {
                return Err(self.arity_error(name, min, max, Some(0)));
            }
            Arity::Range(min, max) => {
                if self.at_nil() && min == 0 {
                    self.pos += 2;
                    Vec::new()
                } else {
                    self.expect(&Token::LParen, "(")?;
                    let mut args = vec![self.expression()?];
                    while self.eat(&Token::Comma) {
                        args.push(self.expression()?);
                    }
                    self.expect(&Token::RParen, ")")?;
                    if args.len() < min || args.len() > max {
                        return Err(self.arity_error(name, min, max, Some(args.len())));
                    }
                    args
                }
            }
        };
        Ok(match builtin.form {
            Form::Call(function) => Expression::FunctionCall(function, args.into()),
            Form::If => {
                let mut args = args.into_iter();
                let (Some(a), Some(b), Some(c)) = (args.next(), args.next(), args.next()) else {
                    unreachable!("IF's arity is checked above")
                };
                Expression::If(Child::new(a), Child::new(b), Child::new(c))
            }
            Form::SameTerm => {
                let mut args = args.into_iter();
                let (Some(a), Some(b)) = (args.next(), args.next()) else {
                    unreachable!("sameTerm's arity is checked above")
                };
                Expression::SameTerm(Child::new(a), Child::new(b))
            }
        })
    }
}

/// A binary expression constructor.
type BinaryOp = fn(Child<Expression>, Child<Expression>) -> Expression;

/// A literal as parsed, before it becomes a term or an expression constant.
#[derive(Debug, Clone)]
struct Lit {
    /// The lexical form.
    lexical: String,
    /// The datatype IRI; `None` for a language-tagged string.
    datatype: Option<String>,
    /// The language tag and base direction.
    language: Option<(String, Option<RdfTextDirection>)>,
}

impl Lit {
    /// As an RDF term.
    fn term(self) -> Literal {
        match (self.language, self.datatype) {
            (Some((language, None)), _) => {
                Literal::new_language_tagged_literal_unchecked(self.lexical, language)
            }
            (Some((language, Some(direction))), _) => {
                Literal::new_directional_language_tagged_literal_unchecked(
                    self.lexical,
                    language,
                    direction,
                )
            }
            (None, Some(datatype)) if datatype == xsd::STRING => {
                Literal::new_simple_literal(self.lexical)
            }
            (None, datatype) => Literal::new_typed_literal(
                self.lexical,
                NamedNode::from(datatype.as_deref().unwrap_or(xsd::STRING)),
            ),
        }
    }

    /// As a SPARQL expression constant.
    fn algebra(self) -> purrdf_sparql_algebra::Literal {
        match (self.language, self.datatype) {
            (Some((language, direction)), _) => {
                purrdf_sparql_algebra::Literal::new_lang(self.lexical, language, direction)
            }
            (None, Some(datatype)) if datatype == xsd::STRING => {
                purrdf_sparql_algebra::Literal::new_simple(self.lexical)
            }
            (None, datatype) => purrdf_sparql_algebra::Literal::new_typed(
                self.lexical,
                purrdf_sparql_algebra::NamedNode::new_unchecked(
                    datatype.as_deref().unwrap_or(xsd::STRING),
                ),
            ),
        }
    }
}

/// How a built-in's arguments are written.
#[derive(Debug, Clone, Copy)]
enum Arity {
    /// `NAME NIL`.
    Nil,
    /// `NAME ExpressionList` (CONCAT).
    List,
    /// `NAME '(' Expression ( ',' Expression ){min-1,max-1} ')'`; `min == 0` admits `NIL`
    /// as well (BNODE).
    Range(usize, usize),
}

/// What a built-in call builds.
#[derive(Debug, Clone)]
enum Form {
    /// A function call.
    Call(Function),
    /// `IF(c, t, f)`.
    If,
    /// `sameTerm(a, b)`.
    SameTerm,
}

/// A built-in: its form and arity.
#[derive(Debug, Clone)]
struct Builtin {
    /// What it builds.
    form: Form,
    /// How its arguments are written.
    arity: Arity,
}

/// SPARQL 1.2 RL `[126] BuiltInCall`, keyed by the upper-cased keyword ("Keywords are
/// case-insensitive").
fn builtin(upper: &str) -> Option<Builtin> {
    let call = |function: Function, min: usize, max: usize| Builtin {
        form: Form::Call(function),
        arity: Arity::Range(min, max),
    };
    let one = |function: Function| call(function, 1, 1);
    let two = |function: Function| call(function, 2, 2);
    let nil = |function: Function| Builtin {
        form: Form::Call(function),
        arity: Arity::Nil,
    };
    Some(match upper {
        "STR" => one(Function::Str),
        "LANG" => one(Function::Lang),
        "LANGMATCHES" => two(Function::LangMatches),
        "LANGDIR" => one(Function::LangDir),
        "DATATYPE" => one(Function::Datatype),
        "IRI" => one(Function::Iri),
        "URI" => one(Function::Uri),
        // 'BNODE' ( '(' Expression ')' | NIL )
        "BNODE" => call(Function::BNode, 0, 1),
        "ABS" => one(Function::Abs),
        "CEIL" => one(Function::Ceil),
        "FLOOR" => one(Function::Floor),
        "ROUND" => one(Function::Round),
        "CONCAT" => Builtin {
            form: Form::Call(Function::Concat),
            arity: Arity::List,
        },
        "SUBSTR" => call(Function::SubStr, 2, 3),
        "STRLEN" => one(Function::StrLen),
        "REPLACE" => call(Function::Replace, 3, 4),
        "UCASE" => one(Function::UCase),
        "LCASE" => one(Function::LCase),
        "ENCODE_FOR_URI" => one(Function::EncodeForUri),
        "CONTAINS" => two(Function::Contains),
        "STRSTARTS" => two(Function::StrStarts),
        "STRENDS" => two(Function::StrEnds),
        "STRBEFORE" => two(Function::StrBefore),
        "STRAFTER" => two(Function::StrAfter),
        "YEAR" => one(Function::Year),
        "MONTH" => one(Function::Month),
        "DAY" => one(Function::Day),
        "HOURS" => one(Function::Hours),
        "MINUTES" => one(Function::Minutes),
        "SECONDS" => one(Function::Seconds),
        "TIMEZONE" => one(Function::Timezone),
        "TZ" => one(Function::Tz),
        "NOW" => nil(Function::Now),
        "UUID" => nil(Function::Uuid),
        "STRUUID" => nil(Function::StrUuid),
        "IF" => Builtin {
            form: Form::If,
            arity: Arity::Range(3, 3),
        },
        "STRLANG" => two(Function::StrLang),
        "STRLANGDIR" => call(Function::StrLangDir, 3, 3),
        "STRDT" => two(Function::StrDt),
        "SAMETERM" => Builtin {
            form: Form::SameTerm,
            arity: Arity::Range(2, 2),
        },
        "ISIRI" => one(Function::IsIri),
        "ISURI" => one(Function::IsUri),
        "ISBLANK" => one(Function::IsBlank),
        "ISLITERAL" => one(Function::IsLiteral),
        "ISNUMERIC" => one(Function::IsNumeric),
        "HASLANG" => one(Function::HasLang),
        "HASLANGDIR" => one(Function::HasLangDir),
        "REGEX" => call(Function::Regex, 2, 3),
        "ISTRIPLE" => one(Function::IsTriple),
        "TRIPLE" => call(Function::Triple, 3, 3),
        "SUBJECT" => one(Function::Subject),
        "PREDICATE" => one(Function::Predicate),
        "OBJECT" => one(Function::Object),
        _ => return None,
    })
}

/// An IRI as an expression constant.
fn algebra_iri(iri: &NamedNode) -> purrdf_sparql_algebra::NamedNode {
    purrdf_sparql_algebra::NamedNode::new_unchecked(iri.as_str())
}

/// An IRI pattern term.
fn iri_term(iri: &str) -> PatternTerm {
    PatternTerm::Term(Term::NamedNode(NamedNode::from(iri)))
}

/// The triple term `<<( s p o )>>`: a ground term when every position is a constant, a
/// triple-term pattern otherwise.
fn make_triple(subject: PatternTerm, predicate: PatternTerm, object: PatternTerm) -> PatternTerm {
    match (subject, predicate, object) {
        (
            PatternTerm::Term(subject),
            PatternTerm::Term(Term::NamedNode(predicate)),
            PatternTerm::Term(object),
        ) => PatternTerm::Term(Term::Triple(Box::new(Triple {
            subject,
            predicate,
            object,
        }))),
        (subject, predicate, object) => {
            PatternTerm::Triple(Box::new(TriplePattern::new(subject, predicate, object)))
        }
    }
}

/// `reifier rdf:reifies <<( s p o )>>`.
fn reifies(reifier: PatternTerm, triple: &TriplePattern) -> TriplePattern {
    TriplePattern::new(
        reifier,
        iri_term(rdf::REIFIES),
        make_triple(
            triple.subject.clone(),
            triple.predicate.clone(),
            triple.object.clone(),
        ),
    )
}

/// A data-block position as a term: a blank node is a blank node of the data. The
/// grammar admits no variable in a data block, so none reaches here.
fn ground(position: PatternTerm) -> Term {
    match position {
        PatternTerm::Term(term) => term,
        PatternTerm::BlankNode(label) => Term::BlankNode(label),
        PatternTerm::Triple(inner) => {
            let predicate = match ground(inner.predicate) {
                Term::NamedNode(iri) => iri,
                other => unreachable!("a data-block verb is an IRI, not {other}"),
            };
            Term::Triple(Box::new(Triple {
                subject: ground(inner.subject),
                predicate,
                object: ground(inner.object),
            }))
        }
        PatternTerm::Variable(name) => {
            unreachable!("the DATA productions admit no variable, yet ?{name} reached a data block")
        }
    }
}
