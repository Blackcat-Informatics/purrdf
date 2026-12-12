// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! BCP 47 / RFC 5646 language-tag **well-formedness** (the `Language-Tag`
//! production of [RFC 5646 §2.1]).
//!
//! ```rust
//! use purrdf_iri::langtag::{Profile, is_well_formed, is_well_formed_with, parse};
//!
//! // A tag is decomposed into the sections the §2.1 ABNF names.
//! let tag = parse("zh-Hans-CN-x-priv")?;
//! assert_eq!(tag.primary_language(), Some("zh"));
//! assert_eq!(tag.script(), Some("Hans"));
//! assert_eq!(tag.region(), Some("CN"));
//! assert_eq!(tag.private_use(), Some("x-priv"));
//!
//! // Boundary, both sides: two region subtags are not a `langtag`, one is.
//! assert!(!is_well_formed("de-419-DE"));
//! assert!(is_well_formed("de-DE"));
//!
//! // Which profile you ask matters. An eight-character ceiling applies to
//! // private-use subtags under §2.1, and only the wider profiles lift it.
//! assert!(!is_well_formed("x-purrdf-afrikaans"));
//! assert!(is_well_formed_with(
//!     "x-purrdf-afrikaans",
//!     Profile::Rfc5646PrivateUseRelaxed
//! ));
//! # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
//! ```
//!
//! # Scope
//!
//! [`parse`] decides **well-formedness** and nothing else: the purely syntactic
//! judgement of RFC 5646 §2.2.9, taken against the §2.1 ABNF and the closed
//! §2.2.8 grandfathered list. It does **not** decide *validity* — whether each
//! subtag is registered in the IANA Language Subtag Registry — and it is not an
//! RFC 4647 language-range matcher. Neither of those is available anywhere in
//! this crate; a caller that needs them must obtain them elsewhere.
//!
//! Two consequences of where §2.2.9 draws that line are worth stating outright,
//! because both look like bugs to a reader who expects validity:
//!
//! * A tag with a **duplicate extension singleton** (`ar-a-aaa-b-bbb-a-ccc`) is
//!   well-formed and *not* valid. It is accepted here.
//! * Subtags are never looked up, so `qq-Zzzz-QQ` is well-formed even though no
//!   such language, script or region is registered.
//!
//! Case is insignificant to the judgement, and *this module* never re-encodes
//! or case-normalizes: the §2.1.1 case conventions are a *presentation*
//! recommendation, not part of the grammar, so a parsed tag borrows its input
//! unchanged. A caller that wants that presentation asks for it explicitly with
//! [`canonical_case`], which is a separate, allocating rewrite and never
//! changes what [`parse`] or [`is_well_formed`] answer.
//!
//! What a *store* does with the tag afterwards is its own concern and is not
//! this module's promise: RDF 1.2 Concepts gives language tags a lower-case
//! value space, and the PurRDF IR folds case when it interns a literal so that
//! two spellings of one tag are one term. So `"a"@en-US-abc` read from a file
//! and written back comes out `"a"@en-us-abc`. Do not read this module's
//! case-blindness as a guarantee that a tag survives a round trip byte-for-byte
//! — it guarantees only that the *verdict* and the *decomposition* do not
//! depend on case.
//!
//! # What a parsed tag gives you
//!
//! [`LanguageTag`] borrows the input and reports each section as a slice of it.
//! Beyond the flat sections it decomposes the two grouped ones the grammar
//! leaves joined — [`LanguageTag::extensions_by_singleton`] yields one
//! [`Extension`] per `singleton 1*("-" (2*8alphanum))` run, and
//! [`LanguageTag::private_use_subtags`] yields the subtags after the `x`
//! marker. [`LanguageTagBuf`] is the owning twin for callers that must outlive
//! the borrow, and carries the standard trait set ([`core::str::FromStr`],
//! [`AsRef`], [`core::borrow::Borrow`], [`Ord`], [`core::hash::Hash`]).
//!
//! # Profiles
//!
//! [`Profile`] names the acceptance language a judgement is made against.
//! [`Profile::Rfc5646`] is the ABNF verbatim and is what the profile-free
//! entry points ([`parse`], [`is_well_formed`]) use. The alternatives are
//! [`Profile::Rfc5646PrivateUseRelaxed`], which lifts exactly one bound;
//! [`Profile::ConcreteSyntaxLangtagBounded`], which swaps the production for
//! the `LANGTAG` terminal the RDF concrete syntaxes specify while keeping the
//! §2.1 eight-character subtag ceiling outside private use; and
//! [`Profile::ConcreteSyntaxLangtag`], the same terminal with no length bound
//! at all — see each variant for what it widens and why. Adding a profile is
//! adding a documented widening in *this* module, which is the point: a caller
//! that needs "RFC 5646 but…" names a profile here rather than growing a fifth
//! private copy of the grammar somewhere else in the workspace.
//!
//! The variants are totally ordered by acceptance —
//! [`Profile::Rfc5646`] ⊂ [`Profile::Rfc5646PrivateUseRelaxed`] ⊂
//! [`Profile::ConcreteSyntaxLangtagBounded`] ⊂
//! [`Profile::ConcreteSyntaxLangtag`] — and a tag a narrower profile accepts
//! [`parse_with`]s to the *same* [`LanguageTag`] under every wider one, so
//! widening never costs a caller its decomposition.
//!
//! # How the grammar is decomposed
//!
//! The parser is recursive descent with one function per line of the `langtag`
//! production, driven by a shared subtag `Cursor`. See [`parse`] for the
//! production-to-function map. There is no parser state variable: the sequence
//! of calls *is* the production, and each optional or repeated section is a
//! `take_if`/`while let` over a predicate that is itself one ABNF alternative.
//! No backtracking is needed, because at every position the admissible
//! productions are disjoint on subtag shape (a 3-letter subtag can only be an
//! `extlang`, a 4-letter one only a `script`, and so on).
//!
//! # Failure
//!
//! Every rejection is a typed [`LanguageTagError`] naming the production that
//! refused, and carries a stable [`LanguageTagError::diagnostic_code`]. This
//! module is the single owner of the `langtag-*` code family.
//!
//! # How the accepted language is pinned
//!
//! `tests/langtag_differential.rs` holds a frozen accept/reject table of 3935
//! candidate tags, generated from the ABNF and labelled by an external oracle,
//! and asserts [`is_well_formed`] against every row. `tests/PROVENANCE.md`
//! records where the inputs and the verdicts each came from. A disagreement
//! there is a defect in this module, never in the table.
//!
//! [RFC 5646 §2.1]: https://www.rfc-editor.org/rfc/rfc5646#section-2.1

use core::borrow::Borrow;
use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::str::FromStr;

/// The closed `grandfathered` set of RFC 5646 §2.2.8, in the order the RFC
/// presents it: the seventeen `irregular` tags, then the nine `regular` ones.
///
/// Matched case-insensitively as whole tags, and the spelling here is the
/// **registered** one, which is what §2.1.1 canonical case preserves for these
/// tags rather than deriving. The set is closed by the specification — "no new
/// grandfathered tags will be created" — so this array is complete by
/// construction rather than by maintenance.
const GRANDFATHERED: [&str; 26] = [
    // irregular
    "en-GB-oed",
    "i-ami",
    "i-bnn",
    "i-default",
    "i-enochian",
    "i-hak",
    "i-klingon",
    "i-lux",
    "i-mingo",
    "i-navajo",
    "i-pwn",
    "i-tao",
    "i-tay",
    "i-tsu",
    "sgn-BE-FR",
    "sgn-BE-NL",
    "sgn-CH-DE",
    // regular
    "art-lojban",
    "cel-gaulish",
    "no-bok",
    "no-nyn",
    "zh-guoyu",
    "zh-hakka",
    "zh-min",
    "zh-min-nan",
    "zh-xiang",
];

/// The longest subtag any RFC 5646 production admits.
///
/// Read off the ABNF rather than assumed: `language` tops out at `5*8ALPHA`,
/// `variant` at `5*8alphanum`, an `extension` subtag at `2*8alphanum` and a
/// `privateuse` subtag at `1*8alphanum`; the fixed-width productions
/// (`extlang`, `script`, `region`, `singleton`) are all shorter. Eight is
/// therefore a bound every subtag position shares, which is what makes the
/// lexical pre-pass in [`check_subtag_envelope`] legitimate.
const SUBTAG_CEILING: usize = 8;

/// `extlang = 3ALPHA *2("-" 3ALPHA)` — the repetition is bounded at two, so at
/// most three `extlang` subtags in total.
const EXTLANG_REPEAT_LIMIT: usize = 2;

/// A `singleton`, and the `x`/`X` `privateuse` marker, are each exactly one
/// character. That is what makes a one-character subtag unambiguous: no other
/// production admits one.
const SINGLETON_LENGTH: usize = 1;

/// Bytes to skip to step past a leading one-character marker *and* the hyphen
/// that joins it to the subtags it introduces (`u-islamcal` -> `islamcal`).
const MARKER_PREFIX_WIDTH: usize = SINGLETON_LENGTH + 1;

/// The acceptance language a judgement is made against.
///
/// Every variant other than [`Self::Rfc5646`] is a *widening* of it: the set of
/// accepted tags only grows, and each variant documents the single bound it
/// lifts. Nothing here narrows the grammar, so a tag accepted under
/// [`Self::Rfc5646`] is accepted under every profile.
///
/// The variants are declared in acceptance order, so the derived [`Ord`] *is*
/// the ⊂ relation this module documents: a greater profile accepts every tag a
/// lesser one does.
///
/// # Examples
///
/// One tag, three answers — which is exactly why the profile is a parameter and
/// not a constant:
///
/// ```rust
/// use purrdf_iri::langtag::{Profile, is_well_formed_with};
///
/// // Well-formed RFC 5646: every profile takes it.
/// for profile in [
///     Profile::Rfc5646,
///     Profile::Rfc5646PrivateUseRelaxed,
///     Profile::ConcreteSyntaxLangtagBounded,
///     Profile::ConcreteSyntaxLangtag,
/// ] {
///     assert!(is_well_formed_with("de-CH-x-phonebk", profile));
/// }
///
/// // Over the §2.1 private-use ceiling: the widening starts at the second one.
/// assert!(!is_well_formed_with("x-gmeow-norwegiannynorsk", Profile::Rfc5646));
/// assert!(is_well_formed_with(
///     "x-gmeow-norwegiannynorsk",
///     Profile::Rfc5646PrivateUseRelaxed
/// ));
///
/// // No RFC 5646 reading at all — `jura` is 4ALPHA, and `variant` admits four
/// // characters only when the first is a DIGIT. Only the terminal takes it.
/// assert!(!is_well_formed_with("en-fr-jura", Profile::Rfc5646PrivateUseRelaxed));
/// assert!(is_well_formed_with(
///     "en-fr-jura",
///     Profile::ConcreteSyntaxLangtagBounded
/// ));
///
/// // The length bound is what separates the two terminal profiles.
/// assert!(!is_well_formed_with(
///     "cantbethislong",
///     Profile::ConcreteSyntaxLangtagBounded
/// ));
/// assert!(is_well_formed_with("cantbethislong", Profile::ConcreteSyntaxLangtag));
///
/// // The declaration order IS the acceptance order.
/// assert!(Profile::Rfc5646 < Profile::Rfc5646PrivateUseRelaxed);
/// assert!(Profile::Rfc5646PrivateUseRelaxed < Profile::ConcreteSyntaxLangtagBounded);
/// assert!(Profile::ConcreteSyntaxLangtagBounded < Profile::ConcreteSyntaxLangtag);
/// assert_eq!(Profile::default(), Profile::Rfc5646);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Profile {
    /// The RFC 5646 §2.1 ABNF verbatim, with nothing added or removed. This is
    /// what [`parse`] and [`is_well_formed`] apply.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{Profile, is_well_formed, is_well_formed_with};
    ///
    /// // The profile-free entry points are this profile, exactly.
    /// for tag in ["en-US", "zh-Hans-CN", "i-enochian", "abcdefghi", "de-419-DE"] {
    ///     assert_eq!(
    ///         is_well_formed(tag),
    ///         is_well_formed_with(tag, Profile::Rfc5646)
    ///     );
    /// }
    ///
    /// // The §2.1 bounds apply everywhere: eight characters per subtag…
    /// assert!(is_well_formed_with("abcdefgh", Profile::Rfc5646));
    /// assert!(!is_well_formed_with("abcdefghi", Profile::Rfc5646));
    /// ```
    #[default]
    Rfc5646,
    /// RFC 5646 §2.1 with the eight-character subtag ceiling lifted for
    /// `privateuse` subtags only.
    ///
    /// # What it widens
    ///
    /// Precisely one bound: the `1*8alphanum` in
    /// `privateuse = "x" 1*("-" (1*8alphanum))` becomes `1*alphanum`, for the
    /// subtags that follow an `x`/`X` marker and for those only. Every other
    /// production keeps its exact §2.1 shape, so `abcdefghi-x-a` is still
    /// refused (the over-long subtag is a `language`, not a private-use one)
    /// and `de-419-DE` is still refused for the reason it always was. The
    /// widening is unambiguous because a standalone one-character `x` subtag
    /// can be nothing but the `privateuse` marker: `singleton` explicitly
    /// carves `x` and `X` out, and no other production admits a one-character
    /// subtag at all.
    ///
    /// # Why it exists
    ///
    /// PurRDF's internal artifacts carry private-use tags of the form
    /// `x-purrdf-<name>`, where `<name>` is a spelled-out English language name
    /// rather than a subtag. Several of those names exceed eight characters —
    /// `x-purrdf-afrikaans` (9) and `x-purrdf-norwegiannynorsk` (16) are both
    /// live in the workspace's fixtures and corpora — so the §2.1 ceiling
    /// refuses them. The tags are confined to the private-use space the RFC
    /// sets aside for exactly this ("subtags ... available for private
    /// definition"), and the only thing standing in the way is a length bound
    /// whose whole purpose is registry discipline, which does not apply inside
    /// `x-`. Callers that must round-trip those artifacts select this profile;
    /// callers that judge externally-supplied tags should not.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{LanguageTagError, Profile, parse, parse_with};
    ///
    /// // What it widens: a private-use subtag past the eight-character bound,
    /// // in both the whole-tag and the trailing-section position.
    /// assert_eq!(
    ///     parse("x-gmeow-norwegiannynorsk"),
    ///     Err(LanguageTagError::SubtagLengthOverEight)
    /// );
    /// let relaxed = parse_with("x-gmeow-norwegiannynorsk", Profile::Rfc5646PrivateUseRelaxed)?;
    /// assert_eq!(
    ///     relaxed.private_use_subtags().collect::<Vec<_>>(),
    ///     ["gmeow", "norwegiannynorsk"]
    /// );
    ///
    /// // What it does NOT widen: an over-long subtag before the marker is not
    /// // a private-use one, and every other production keeps its §2.1 shape.
    /// assert_eq!(
    ///     parse_with("abcdefghi-x-a", Profile::Rfc5646PrivateUseRelaxed),
    ///     Err(LanguageTagError::SubtagLengthOverEight)
    /// );
    /// assert_eq!(
    ///     parse_with("de-419-DE", Profile::Rfc5646PrivateUseRelaxed),
    ///     Err(LanguageTagError::UnconsumedSubtag)
    /// );
    /// // …and the neighbours that must still be taken.
    /// assert!(parse_with("abcdefgh-x-a", Profile::Rfc5646PrivateUseRelaxed).is_ok());
    /// assert!(parse_with("de-DE", Profile::Rfc5646PrivateUseRelaxed).is_ok());
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    Rfc5646PrivateUseRelaxed,
    /// The `LANGTAG` **terminal** of the RDF concrete syntaxes, keeping the
    /// §2.1 eight-character subtag ceiling everywhere except private use.
    ///
    /// This is the profile an **ingesting RDF codec** holds a language tag to,
    /// and every codec in the workspace holds it to this one. It is the union
    /// of two rules that the concrete syntaxes and RFC 5646 each contribute one
    /// of, and neither rule is a lenience knob:
    ///
    /// * the terminal
    ///   `LANGTAG ::= '@' [a-zA-Z]+ ('-' [a-zA-Z0-9]+)*` decides the *shape* —
    ///   a non-empty all-ALPHA first subtag, then non-empty alphanumeric ones,
    ///   with no production structure, so `en-fr-jura` and `fr-be-fbcl` are
    ///   accepted where §2.1 has no reading for them;
    /// * the §2.1 `1*8` bound decides the *length* of every subtag that is not
    ///   a private-use one, so a bare fourteen-character primary subtag is
    ///   refused.
    ///
    /// Private-use subtags keep the [`Self::Rfc5646PrivateUseRelaxed`]
    /// widening: once a standalone `x`/`X` subtag has been seen, nothing that
    /// follows is capped.
    ///
    /// # Why it exists
    ///
    /// Because a codec reads back what a codec wrote. A dataset parsed from one
    /// syntax is serialized into another with the language tag copied
    /// verbatim, so if two codecs draw their acceptance language differently
    /// the workspace writes files it cannot read — which is what a single
    /// profile shared by all of them prevents. It has to be *this* one because
    /// both bounds are load-bearing at once: approved W3C corpora carry
    /// `"ab"@en-fr-jura` and `"septante"@fr-be-fbcl` in `text/turtle`
    /// documents, which only the terminal takes, while the N-Triples
    /// negative-syntax corpus requires `@cantbethislong` — a bare
    /// fourteen-character subtag — to be refused, which only the length bound
    /// does. Neither rule can be dropped, and applying them to different
    /// codecs is what opens the gap.
    ///
    /// A caller deciding whether a tag is fit to publish, index or match wants
    /// [`Self::Rfc5646`] instead; a caller that must accept the terminal with
    /// no length bound whatsoever wants [`Self::ConcreteSyntaxLangtag`].
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{LanguageTagError, Profile, TagForm, parse_with};
    ///
    /// // Terminal-only tags, which §2.1 has no reading for, are taken.
    /// for tag in ["en-fr-jura", "fr-be-fbcl"] {
    ///     let parsed = parse_with(tag, Profile::ConcreteSyntaxLangtagBounded)?;
    ///     assert_eq!(parsed.form(), TagForm::ConcreteSyntaxOnly);
    /// }
    ///
    /// // Private use keeps the relaxation, at any length.
    /// assert!(parse_with("x-gmeow-norwegiannynorsk", Profile::ConcreteSyntaxLangtagBounded).is_ok());
    /// assert!(parse_with("en-x-cantbethislong", Profile::ConcreteSyntaxLangtagBounded).is_ok());
    ///
    /// // Outside private use the §2.1 ceiling still bites…
    /// assert_eq!(
    ///     parse_with("cantbethislong", Profile::ConcreteSyntaxLangtagBounded),
    ///     Err(LanguageTagError::SubtagLengthOverEight)
    /// );
    /// // …with the neighbour one character either side of it, so the bound is
    /// // pinned rather than merely present.
    /// assert!(parse_with("abcdefghi", Profile::ConcreteSyntaxLangtagBounded).is_err());
    /// assert!(parse_with("abcdefgh", Profile::ConcreteSyntaxLangtagBounded).is_ok());
    ///
    /// // Still a grammar: the terminal's own refusals are unchanged.
    /// for refused in ["1", "-", "9-9", "en-", "123-456", "en-ü"] {
    ///     assert!(parse_with(refused, Profile::ConcreteSyntaxLangtagBounded).is_err());
    /// }
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    ConcreteSyntaxLangtagBounded,
    /// The `LANGTAG` **terminal** of the RDF concrete syntaxes, rather than the
    /// RFC 5646 `Language-Tag` production, with no length bound on any subtag.
    ///
    /// # What it accepts
    ///
    /// Exactly the terminal the Turtle, TriG, N-Triples and N-Quads grammars
    /// spell, minus its leading `@`:
    ///
    /// ```text
    /// LANGTAG ::= '@' [a-zA-Z]+ ('-' [a-zA-Z0-9]+)*
    /// ```
    ///
    /// A non-empty all-ALPHA first subtag, then zero or more non-empty
    /// alphanumeric subtags. There is no length cap on any subtag and no
    /// production structure at all: `script`, `region`, `variant`, `extension`
    /// and `privateuse` simply do not exist at this level, so `en-fr-jura` and
    /// `fr-be-fbcl` — neither of which is well-formed RFC 5646, `variant`
    /// admitting a four-character subtag only when the first character is a
    /// DIGIT — are both accepted.
    ///
    /// # What it still refuses
    ///
    /// The genuine garbage the terminal itself excludes, which is what makes
    /// this a grammar and not a rubber stamp: a first subtag that is not all
    /// letters (`1`, `9-9`, `123-456`), an empty subtag anywhere (the empty
    /// string, `-`, `en-`, `en--US`), and any non-alphanumeric character
    /// (`en-ü`, `en-a!`).
    ///
    /// # Why it exists
    ///
    /// It is the terminal as the concrete syntaxes literally spell it, with
    /// nothing of RFC 5646 added back. That makes it the right answer to
    /// exactly one question — "would a conformant Turtle, TriG, N-Triples or
    /// N-Quads *lexer* have produced this `LANGTAG` token?" — which is what a
    /// grammar-level tool (a linter reporting where a document diverges from
    /// §2.1, a fuzzer's oracle, a test that must not pre-judge the corpus)
    /// needs to ask.
    ///
    /// It is deliberately **not** what this workspace's codecs use: the
    /// N-Triples negative-syntax corpus requires a bare fourteen-character
    /// subtag to be refused, and this profile caps nothing, so a codec on this
    /// profile would accept a document the suite says is invalid. Codecs use
    /// [`Self::ConcreteSyntaxLangtagBounded`], which is this terminal plus the
    /// §2.1 length bound outside private use. A caller deciding whether a tag
    /// is fit to publish, index or match wants [`Self::Rfc5646`] instead —
    /// neither terminal profile answers that question.
    ///
    /// # Decomposition
    ///
    /// Because the terminal is a strict superset of
    /// [`Self::Rfc5646PrivateUseRelaxed`], a tag with an RFC 5646 reading keeps
    /// it: [`parse_with`] reports the same sections it would under the narrower
    /// profile. Only a tag that has no such reading comes back as
    /// [`TagForm::ConcreteSyntaxOnly`], with no sections, because the terminal
    /// genuinely does not name any.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{LanguageTagError, Profile, TagForm, parse, parse_with};
    ///
    /// // A tag with an RFC 5646 reading keeps its decomposition.
    /// let kept = parse_with("de-CH-x-phonebk", Profile::ConcreteSyntaxLangtag)?;
    /// assert_eq!(kept, parse("de-CH-x-phonebk")?);
    /// assert_eq!(kept.region(), Some("CH"));
    ///
    /// // A tag with no such reading is accepted with nothing to decompose,
    /// // because the terminal names no sections.
    /// assert_eq!(parse("en-fr-jura"), Err(LanguageTagError::UnconsumedSubtag));
    /// let terminal = parse_with("en-fr-jura", Profile::ConcreteSyntaxLangtag)?;
    /// assert_eq!(terminal.form(), TagForm::ConcreteSyntaxOnly);
    /// assert_eq!(terminal.as_str(), "en-fr-jura");
    /// assert_eq!(terminal.primary_language(), None);
    ///
    /// // Still a grammar, not a rubber stamp: the neighbour is what proves the
    /// // refusal is about the character class rather than about the subtag.
    /// assert_eq!(
    ///     parse_with("9-9", Profile::ConcreteSyntaxLangtag),
    ///     Err(LanguageTagError::TerminalPrimaryNotAlpha)
    /// );
    /// assert!(parse_with("en-9", Profile::ConcreteSyntaxLangtag).is_ok());
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    ConcreteSyntaxLangtag,
}

/// Which of the three top-level `Language-Tag` alternatives matched, or that
/// none did and only a looser profile's grammar was satisfied.
///
/// # Examples
///
/// The form is what tells a caller whether there are sections to read at all:
/// only [`Self::Langtag`] decomposes.
///
/// ```rust
/// use purrdf_iri::langtag::{Profile, TagForm, parse, parse_with};
///
/// assert_eq!(parse("zh-Hans-CN")?.form(), TagForm::Langtag);
/// assert_eq!(parse("x-gmeow-english")?.form(), TagForm::PrivateUse);
/// assert_eq!(parse("i-enochian")?.form(), TagForm::Grandfathered);
/// assert_eq!(
///     parse_with("en-fr-jura", Profile::ConcreteSyntaxLangtag)?.form(),
///     TagForm::ConcreteSyntaxOnly
/// );
///
/// // The whole-tag forms name no `language`; the ordinary one does.
/// assert_eq!(parse("zh-Hans-CN")?.primary_language(), Some("zh"));
/// assert_eq!(parse("i-enochian")?.primary_language(), None);
/// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TagForm {
    /// The ordinary `langtag` production (`language ["-" script] ...`).
    Langtag,
    /// A whole-tag `privateuse` production (`"x" 1*("-" (1*8alphanum))`).
    PrivateUse,
    /// One of the 26 closed `grandfathered` tags, matched as a unit.
    Grandfathered,
    /// No RFC 5646 alternative matched, but the concrete syntaxes' `LANGTAG`
    /// terminal did. Reachable only under the two terminal profiles
    /// ([`Profile::ConcreteSyntaxLangtagBounded`],
    /// [`Profile::ConcreteSyntaxLangtag`]), and the one form with no
    /// decomposable sections to report — the terminal names none. `en-fr-jura`
    /// is this.
    ConcreteSyntaxOnly,
}

/// Why a string failed the `Language-Tag` production.
///
/// One variant per way the decomposition in [`parse`] can refuse: two from the
/// lexical envelope every production shares, four from a named production that
/// could not be satisfied, and one for input left over after the whole
/// production ran. Callers (and fixtures) can therefore assert *which* rule
/// refused, not merely that something did.
///
/// # Examples
///
/// ```rust
/// use purrdf_iri::langtag::{LanguageTagError, is_well_formed, parse};
///
/// // The error names the production, so a diagnostic can say which rule bit.
/// assert_eq!(parse("en--US"), Err(LanguageTagError::SubtagLengthZero));
/// assert_eq!(parse("e"), Err(LanguageTagError::LanguageProductionUnmatched));
/// assert_eq!(parse("en-a"), Err(LanguageTagError::SingletonWithoutSubtag));
/// assert_eq!(parse("en-x"), Err(LanguageTagError::PrivateUseWithoutSubtag));
/// assert_eq!(parse("de-419-DE"), Err(LanguageTagError::UnconsumedSubtag));
///
/// // Each refusal has a neighbour a single edit away that is still accepted.
/// for accepted in ["en-US", "en", "en-a-bb", "en-x-a", "de-DE"] {
///     assert!(is_well_formed(accepted));
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum LanguageTagError {
    /// A subtag position held no characters at all: an empty input, a leading
    /// or trailing `-`, or two adjacent hyphens. Every production requires at
    /// least one character per subtag.
    SubtagLengthZero,
    /// A subtag ran past the eight-character bound shared by every production
    /// (see `SUBTAG_CEILING`).
    SubtagLengthOverEight,
    /// The first subtag satisfies no alternative of
    /// `language = 2*3ALPHA ["-" extlang] / 4ALPHA / 5*8ALPHA` — it is shorter
    /// than two characters, longer than eight, or not entirely ASCII letters.
    LanguageProductionUnmatched,
    /// A fourth `extlang` subtag followed a full one. `extlang` is
    /// `3ALPHA *2("-" 3ALPHA)`, so its repetition stops at three.
    ExtlangRepetitionExceeded,
    /// An `extension` singleton was not followed by a subtag, but
    /// `extension = singleton 1*("-" (2*8alphanum))` requires at least one
    /// (`en-a`, `en-a-b-cc`).
    SingletonWithoutSubtag,
    /// An `x`/`X` marker was not followed by a subtag, but
    /// `privateuse = "x" 1*("-" (1*8alphanum))` requires at least one (`x`,
    /// `en-x`).
    PrivateUseWithoutSubtag,
    /// Subtags remained after every section of the production had its turn, so
    /// the leftover fits nowhere the grammar still allows (`de-419-DE`,
    /// `en-Lat1`, `en-ü`).
    UnconsumedSubtag,
    /// The first subtag of the `LANGTAG` terminal was not one or more ASCII
    /// letters (`1`, `9-9`, `123-456`). Reachable only under the two terminal
    /// profiles ([`Profile::ConcreteSyntaxLangtagBounded`],
    /// [`Profile::ConcreteSyntaxLangtag`]); the RFC 5646 profiles refuse the
    /// same inputs under [`Self::LanguageProductionUnmatched`], whose message
    /// would name a production those profiles do not apply.
    TerminalPrimaryNotAlpha,
    /// A `LANGTAG` subtag after the first held a character outside
    /// `[a-zA-Z0-9]` (`en-ü`, `en-a!`). Reachable only under the two terminal
    /// profiles, for the same reason as
    /// [`Self::TerminalPrimaryNotAlpha`].
    TerminalSubtagNotAlphanum,
}

impl purrdf_hash::error::StructuredError for LanguageTagError {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        // Keep the existing public code home, while checking every unit shape.
        match self {
            Self::SubtagLengthZero
            | Self::SubtagLengthOverEight
            | Self::LanguageProductionUnmatched
            | Self::ExtlangRepetitionExceeded
            | Self::SingletonWithoutSubtag
            | Self::PrivateUseWithoutSubtag
            | Self::UnconsumedSubtag
            | Self::TerminalPrimaryNotAlpha
            | Self::TerminalSubtagNotAlphanum => {}
        }
        visitor.variant(self.diagnostic_code());
    }
}

impl LanguageTagError {
    /// The stable machine-readable code for this failure.
    ///
    /// This module is the single owner of the `langtag-*` family; the strings
    /// are a contract and never change meaning.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{LanguageTagError, parse};
    ///
    /// let error = parse("de-419-DE").expect_err("two region subtags");
    /// assert_eq!(error.diagnostic_code(), "langtag-unconsumed-subtag");
    ///
    /// // Every code is in the one family, and distinct within it.
    /// assert_eq!(
    ///     LanguageTagError::SubtagLengthOverEight.diagnostic_code(),
    ///     "langtag-subtag-length-over-eight"
    /// );
    /// assert!(error.diagnostic_code().starts_with("langtag-"));
    ///
    /// // The code is machine-readable; `message`/`Display` is the prose twin.
    /// assert_eq!(error.to_string(), error.message());
    /// assert_ne!(error.to_string(), error.diagnostic_code());
    /// ```
    #[must_use]
    pub const fn diagnostic_code(self) -> &'static str {
        match self {
            Self::SubtagLengthZero => "langtag-subtag-length-zero",
            Self::SubtagLengthOverEight => "langtag-subtag-length-over-eight",
            Self::LanguageProductionUnmatched => "langtag-language-production-unmatched",
            Self::ExtlangRepetitionExceeded => "langtag-extlang-repetition-exceeded",
            Self::SingletonWithoutSubtag => "langtag-singleton-without-subtag",
            Self::PrivateUseWithoutSubtag => "langtag-private-use-without-subtag",
            Self::UnconsumedSubtag => "langtag-unconsumed-subtag",
            Self::TerminalPrimaryNotAlpha => "langtag-terminal-primary-not-alpha",
            Self::TerminalSubtagNotAlphanum => "langtag-terminal-subtag-not-alphanum",
        }
    }

    /// The human-readable reason, as a `&'static str`.
    ///
    /// [`fmt::Display`] renders exactly this. It is exposed separately because
    /// a consumer whose own error type carries a `&'static str` payload — the
    /// embedding artifact validator is one — would otherwise have to collapse
    /// every refusal to a single generic sentence to fit, which is precisely
    /// how a typed diagnostic stops reaching the user.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{LanguageTagError, parse};
    ///
    /// // A `&'static str` payload, so it fits an error type that cannot format.
    /// let reason: &'static str = LanguageTagError::SubtagLengthZero.message();
    /// assert_eq!(reason, "language tag has a zero-length subtag");
    ///
    /// // `Display` renders exactly this, so both doors say the same thing.
    /// let error = parse("en--US").expect_err("empty interior subtag");
    /// assert_eq!(error.to_string(), reason);
    /// ```
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::SubtagLengthZero => "language tag has a zero-length subtag",
            Self::SubtagLengthOverEight => "language-tag subtag longer than 8 characters",
            Self::LanguageProductionUnmatched => {
                "first subtag matches no alternative of the RFC 5646 `language` production"
            }
            Self::ExtlangRepetitionExceeded => {
                "more than three `extlang` subtags (the repetition is bounded at two)"
            }
            Self::SingletonWithoutSubtag => "extension singleton with no following subtag",
            Self::PrivateUseWithoutSubtag => "private-use marker with no following subtag",
            Self::UnconsumedSubtag => "subtag left over after the RFC 5646 `langtag` production",
            Self::TerminalPrimaryNotAlpha => {
                "first subtag of the `LANGTAG` terminal is not one or more ASCII letters"
            }
            Self::TerminalSubtagNotAlphanum => {
                "`LANGTAG` subtag after the first holds a character outside [a-zA-Z0-9]"
            }
        }
    }
}

impl fmt::Display for LanguageTagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl core::error::Error for LanguageTagError {}

/// A half-open byte range into the tag a [`LanguageTag`] borrows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Span {
    /// Byte offset of the first character of the section.
    start: usize,
    /// Byte offset one past its last character.
    end: usize,
}

impl Span {
    /// The section this span covers. Both offsets are subtag boundaries, which
    /// are ASCII `-` positions or the ends of the string, so they always fall
    /// on a character boundary.
    fn of(self, tag: &str) -> &str {
        &tag[self.start..self.end]
    }

    /// How many bytes the span covers.
    const fn len(self) -> usize {
        self.end - self.start
    }
}

/// Where each section of the `langtag` production sat in the input.
///
/// Split out from [`LanguageTag`] so that the borrowing and the owning form can
/// share one decomposition rather than two copies of the same seven fields that
/// could drift apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Sections {
    /// `language`, minus any `extlang`; `None` for the whole-tag forms.
    language: Option<Span>,
    /// The `extlang` subtags as one hyphen-joined run.
    extlang: Option<Span>,
    /// `script = 4ALPHA`.
    script: Option<Span>,
    /// `region = 2ALPHA / 3DIGIT`.
    region: Option<Span>,
    /// Every `variant` subtag as one hyphen-joined run.
    variants: Option<Span>,
    /// Every `extension` including its singleton, as one hyphen-joined run.
    extensions: Option<Span>,
    /// `privateuse` including its `x`/`X` marker; the whole tag for the
    /// whole-tag form.
    private_use: Option<Span>,
}

impl Sections {
    /// The decomposition of a form that names no sections.
    const NONE: Self = Self {
        language: None,
        extlang: None,
        script: None,
        region: None,
        variants: None,
        extensions: None,
        private_use: None,
    };
}

/// A language tag accepted by the profile it was parsed under, borrowing the
/// input verbatim.
///
/// Each section of the `langtag` production is recorded as the byte range it
/// occupied, so every accessor is a slice of the original input: nothing is
/// copied, re-encoded or case-normalized. A tag whose [`form`](Self::form) is
/// [`TagForm::ConcreteSyntaxOnly`] has no sections at all, that terminal naming
/// none.
///
/// # Identity
///
/// [`PartialEq`], [`Ord`] and [`Hash`] all key on the tag string alone, so a
/// `HashMap` or `BTreeMap` keyed by a tag can be probed with a plain `&str`
/// ([`Borrow<str>`]). The decomposition is not part of the identity: the same
/// string read by [`parse`] and by [`parse_langtag`] can differ in
/// [`form`](Self::form) (`art-lojban` is both a grandfathered tag and a
/// `langtag`), and those records are equal and share one key.
///
/// # Examples
///
/// ```rust
/// use purrdf_iri::langtag::{TagForm, parse};
///
/// let tag = parse("zh-cmn-Hans-CN-1901-u-islamcal-x-priv")?;
/// assert_eq!(tag.form(), TagForm::Langtag);
/// assert_eq!(tag.primary_language(), Some("zh"));
/// assert_eq!(tag.extended_language(), Some("cmn"));
/// assert_eq!(tag.script(), Some("Hans"));
/// assert_eq!(tag.region(), Some("CN"));
/// assert_eq!(tag.variants().collect::<Vec<_>>(), ["1901"]);
/// assert_eq!(tag.extensions(), Some("u-islamcal"));
/// assert_eq!(tag.private_use(), Some("x-priv"));
///
/// // Nothing is copied or re-cased: every section is a slice of the input.
/// let mixed = parse("EN-us")?;
/// assert_eq!(mixed.as_str(), "EN-us");
/// assert_eq!(mixed.primary_language(), Some("EN"));
/// assert_eq!(mixed.region(), Some("us"));
/// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
/// ```
#[derive(Clone, Copy, Debug)]
pub struct LanguageTag<'a> {
    /// The input, exactly as supplied.
    tag: &'a str,
    /// Which top-level alternative matched.
    form: TagForm,
    /// Where each section of the production sat.
    sections: Sections,
}

impl<'a> LanguageTag<'a> {
    /// A tag that matched a whole-tag alternative (`privateuse` as the entire
    /// input, or `grandfathered`), which has no decomposable sections.
    const fn whole(tag: &'a str, form: TagForm, private_use: Option<Span>) -> Self {
        Self {
            tag,
            form,
            sections: Sections {
                private_use,
                ..Sections::NONE
            },
        }
    }

    /// The parse record for an accepted tag, given its decomposition.
    const fn decomposed(tag: &'a str, form: TagForm, sections: Sections) -> Self {
        Self {
            tag,
            form,
            sections,
        }
    }

    /// The tag exactly as supplied.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::parse;
    ///
    /// // Verbatim: the parser never re-encodes or case-normalizes its input.
    /// assert_eq!(parse("eN-Us")?.as_str(), "eN-Us");
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub const fn as_str(&self) -> &'a str {
        self.tag
    }

    /// Which top-level alternative matched.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{TagForm, parse};
    ///
    /// assert_eq!(parse("en-US")?.form(), TagForm::Langtag);
    /// assert_eq!(parse("x-purrdf-english")?.form(), TagForm::PrivateUse);
    /// assert_eq!(parse("art-lojban")?.form(), TagForm::Grandfathered);
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub const fn form(&self) -> TagForm {
        self.form
    }

    /// The primary language subtag (`langtag` form only; a grandfathered or
    /// whole-tag private-use tag has no decomposable components).
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::parse;
    ///
    /// // The `extlang` is reported separately, so this is the primary alone.
    /// assert_eq!(parse("zh-cmn-Hans-CN")?.primary_language(), Some("zh"));
    /// assert_eq!(parse("und")?.primary_language(), Some("und"));
    ///
    /// // The whole-tag forms name no `language` at all.
    /// assert_eq!(parse("x-whatever")?.primary_language(), None);
    /// assert_eq!(parse("i-enochian")?.primary_language(), None);
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn primary_language(&self) -> Option<&'a str> {
        self.sections.language.map(|span| span.of(self.tag))
    }

    /// The extended-language subtags, hyphen-joined, when present.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::parse;
    ///
    /// // `extlang = 3ALPHA *2("-" 3ALPHA)` — up to three subtags, one run.
    /// assert_eq!(parse("zh-cmn-Hans-CN")?.extended_language(), Some("cmn"));
    /// assert_eq!(parse("zh-cmn-yue-nan")?.extended_language(), Some("cmn-yue-nan"));
    ///
    /// // `["-" extlang]` hangs off the `2*3ALPHA` alternative of `language`
    /// // only, so a 4ALPHA primary language never has one.
    /// assert_eq!(parse("mnop-Efgh")?.extended_language(), None);
    /// assert_eq!(parse("cmn-Hans-CN")?.extended_language(), None);
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn extended_language(&self) -> Option<&'a str> {
        self.sections.extlang.map(|span| span.of(self.tag))
    }

    /// The script subtag, when present.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{is_well_formed, parse};
    ///
    /// // `script = 4ALPHA`, reported as written rather than title-cased.
    /// assert_eq!(parse("sr-Latn-RS")?.script(), Some("Latn"));
    /// assert_eq!(parse("ZH-HANT")?.script(), Some("HANT"));
    /// assert_eq!(parse("en-US")?.script(), None);
    ///
    /// // Four letters exactly: `Lat1` is not a script, and is not anything else
    /// // either, so the tag is refused; the neighbour is accepted.
    /// assert!(!is_well_formed("en-Lat1"));
    /// assert!(is_well_formed("en-Latn"));
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn script(&self) -> Option<&'a str> {
        self.sections.script.map(|span| span.of(self.tag))
    }

    /// The region subtag, when present.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{is_well_formed, parse};
    ///
    /// // `region = 2ALPHA / 3DIGIT`.
    /// assert_eq!(parse("de-DE")?.region(), Some("DE"));
    /// assert_eq!(parse("es-419")?.region(), Some("419"));
    /// assert_eq!(parse("de")?.region(), None);
    ///
    /// // One region, not two — with the one-region neighbour that still works.
    /// assert!(!is_well_formed("de-419-DE"));
    /// assert!(is_well_formed("de-DE"));
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn region(&self) -> Option<&'a str> {
        self.sections.region.map(|span| span.of(self.tag))
    }

    /// The variant subtags in order of appearance.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{is_well_formed, parse};
    ///
    /// // `variant = 5*8alphanum / (DIGIT 3alphanum)`.
    /// assert_eq!(
    ///     parse("sl-rozaj-biske-1994")?.variants().collect::<Vec<_>>(),
    ///     ["rozaj", "biske", "1994"]
    /// );
    ///
    /// // A tag with no variants yields nothing, not an empty subtag.
    /// assert_eq!(parse("en-US")?.variants().count(), 0);
    ///
    /// // The four-character alternative must start with a DIGIT; the
    /// // digit-led neighbour is accepted.
    /// assert!(!is_well_formed("en-a234"));
    /// assert!(is_well_formed("en-1234"));
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    pub fn variants(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        subtags_in(self.sections.variants.map(|span| span.of(self.tag)))
    }

    /// The raw extension section (`a-myext-b-another`), hyphen-joined, when
    /// present.
    ///
    /// This is the run exactly as written. Use
    /// [`extensions_by_singleton`](Self::extensions_by_singleton) to walk it as
    /// the `singleton 1*("-" (2*8alphanum))` groups the ABNF actually names.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::parse;
    ///
    /// // Every extension as one run, singletons included.
    /// assert_eq!(parse("en-a-myext-b-another")?.extensions(), Some("a-myext-b-another"));
    /// assert_eq!(parse("en-US-u-islamcal")?.extensions(), Some("u-islamcal"));
    /// assert_eq!(parse("en-US")?.extensions(), None);
    ///
    /// // The private-use section is not an extension and is reported apart.
    /// let both = parse("zh-CN-a-myext-x-private")?;
    /// assert_eq!(both.extensions(), Some("a-myext"));
    /// assert_eq!(both.private_use(), Some("x-private"));
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn extensions(&self) -> Option<&'a str> {
        self.sections.extensions.map(|span| span.of(self.tag))
    }

    /// The extension sections, one [`Extension`] per singleton, in the order
    /// they appear.
    ///
    /// The grouping is recovered from the run rather than recorded during the
    /// parse, and it is unambiguous: `extension = singleton 1*("-"
    /// (2*8alphanum))` gives every extension subtag at least two characters, so
    /// the only one-character subtag inside the run is the next singleton.
    ///
    /// Well-formedness does not *interpret* extensions and does not deduplicate
    /// them: RFC 5646 §2.2.9 puts a repeated singleton on the invalid-but-well-
    /// formed side, so `ar-a-aaa-b-bbb-a-ccc` yields three extensions, two of
    /// which are keyed `a`. A caller that needs one section per singleton must
    /// decide for itself which repeat wins.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{Extension, is_well_formed, parse};
    ///
    /// let tag = parse("de-DE-u-co-phonebk-t-en-a-myext")?;
    /// assert_eq!(
    ///     tag.extensions_by_singleton()
    ///         .map(|extension| (extension.singleton(), extension.as_str()))
    ///         .collect::<Vec<_>>(),
    ///     [('u', "u-co-phonebk"), ('t', "t-en"), ('a', "a-myext")]
    /// );
    ///
    /// // A repeated singleton is well-formed (validity is a registry concern),
    /// // so the grouping reports both rather than folding them together.
    /// assert_eq!(
    ///     parse("ar-a-aaa-b-bbb-a-ccc")?
    ///         .extensions_by_singleton()
    ///         .map(Extension::as_str)
    ///         .collect::<Vec<_>>(),
    ///     ["a-aaa", "b-bbb", "a-ccc"]
    /// );
    ///
    /// // Each singleton needs a subtag before the next one may start; the
    /// // neighbour that gives it one is accepted.
    /// assert!(!is_well_formed("en-a-b-cc"));
    /// assert!(is_well_formed("en-a-bb-b-cc"));
    ///
    /// // No extensions at all is an empty iterator, not a one-item one.
    /// assert_eq!(parse("en-US")?.extensions_by_singleton().count(), 0);
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    pub fn extensions_by_singleton(&self) -> impl Iterator<Item = Extension<'a>> {
        split_extensions(self.extensions())
    }

    /// The first extension section keyed by `singleton`, matched
    /// case-insensitively because `singleton` is an ABNF character range over
    /// both cases.
    ///
    /// "First" rather than "the": see
    /// [`extensions_by_singleton`](Self::extensions_by_singleton) for why a
    /// well-formed tag may carry a singleton twice.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{Extension, parse};
    ///
    /// let tag = parse("de-DE-u-co-phonebk-nu-latn")?;
    /// let unicode = tag.extension('u').expect("a `u` extension");
    /// assert_eq!(unicode.as_str(), "u-co-phonebk-nu-latn");
    /// assert_eq!(unicode.subtags().collect::<Vec<_>>(), ["co", "phonebk", "nu", "latn"]);
    ///
    /// // `singleton` is an ABNF character range over both cases.
    /// assert_eq!(tag.extension('U'), Some(unicode));
    /// // A singleton the tag does not carry is `None`, not an empty section.
    /// assert_eq!(tag.extension('z'), None);
    ///
    /// // With a repeated singleton the lookup reports the first, and says so.
    /// assert_eq!(
    ///     parse("ar-a-aaa-b-bbb-a-ccc")?.extension('a').map(Extension::as_str),
    ///     Some("a-aaa")
    /// );
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn extension(&self, singleton: char) -> Option<Extension<'a>> {
        self.extensions_by_singleton()
            .find(|extension| extension.singleton().eq_ignore_ascii_case(&singleton))
    }

    /// The private-use section including its `x`/`X` marker (`x-phonebk`), or
    /// the whole tag for the whole-tag private-use form.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{is_well_formed, parse};
    ///
    /// // As the trailing section of a `langtag`…
    /// assert_eq!(parse("de-CH-x-phonebk")?.private_use(), Some("x-phonebk"));
    /// // …and as the whole tag.
    /// assert_eq!(parse("x-gmeow-english")?.private_use(), Some("x-gmeow-english"));
    /// assert_eq!(parse("en-US")?.private_use(), None);
    ///
    /// // The marker needs at least one subtag; the neighbour that has one is
    /// // accepted.
    /// assert!(!is_well_formed("en-x"));
    /// assert!(is_well_formed("en-x-a"));
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn private_use(&self) -> Option<&'a str> {
        self.sections.private_use.map(|span| span.of(self.tag))
    }

    /// The private-use subtags after the `x`/`X` marker, in order.
    ///
    /// Empty when the tag has no private-use section. The marker itself is
    /// never yielded, and `privateuse = "x" 1*("-" (1*8alphanum))` guarantees at
    /// least one subtag whenever the section exists.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{Profile, parse, parse_with};
    ///
    /// // The `x`/`X` marker is never yielded.
    /// assert_eq!(
    ///     parse("x-gmeow-chinese-latn")?.private_use_subtags().collect::<Vec<_>>(),
    ///     ["gmeow", "chinese", "latn"]
    /// );
    /// assert_eq!(
    ///     parse("de-CH-x-phonebk")?.private_use_subtags().collect::<Vec<_>>(),
    ///     ["phonebk"]
    /// );
    ///
    /// // A subtag past the §2.1 eight-character bound needs the profile that
    /// // admits it, and then reads back whole.
    /// assert_eq!(
    ///     parse_with("x-gmeow-norwegiannynorsk", Profile::Rfc5646PrivateUseRelaxed)?
    ///         .private_use_subtags()
    ///         .collect::<Vec<_>>(),
    ///     ["gmeow", "norwegiannynorsk"]
    /// );
    ///
    /// // No private-use section yields nothing, not an empty subtag.
    /// assert_eq!(parse("en-US")?.private_use_subtags().count(), 0);
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    pub fn private_use_subtags(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        subtags_in(
            self.private_use()
                .and_then(|section| section.get(MARKER_PREFIX_WIDTH..)),
        )
    }

    /// This tag rewritten in the RFC 5646 §2.1.1 canonical case convention.
    ///
    /// See [`canonical_case`] for the rule and its two exceptions. Allocating
    /// and idempotent; the result parses to an equal tag under the same profile,
    /// case being insignificant to the grammar.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::parse;
    ///
    /// // Language lower, region upper, script title — a positional rule.
    /// assert_eq!(parse("ZH-hant-cn")?.canonical_case(), "zh-Hant-CN");
    /// // Idempotent: the canonical spelling is a fixed point.
    /// assert_eq!(parse("zh-Hant-CN")?.canonical_case(), "zh-Hant-CN");
    /// // Nothing after a singleton is title-cased, so private use folds down.
    /// assert_eq!(parse("X-GMEOW-CHINESE-LATN")?.canonical_case(), "x-gmeow-chinese-latn");
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    ///
    /// A [`TagForm::ConcreteSyntaxOnly`] tag is returned unchanged. §2.1.1
    /// assigns case *per production* — lower for the language, upper for a
    /// region, title for a script — and the terminal names no productions, so
    /// there is nothing to assign case by. Casing it positionally would read
    /// structure into the tag that the grammar never found:
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{Profile, canonical_case_with, parse_with};
    ///
    /// // `en-fr-jura` has no §2.1 reading: `jura` is four letters, and a variant
    /// // may be four characters only when the first is a digit. So it has no
    /// // region and no script, and is handed back byte-for-byte rather than
    /// // rewritten to `en-FR-Jura`.
    /// let tag = parse_with("en-fr-jura", Profile::ConcreteSyntaxLangtag)?;
    /// assert_eq!(tag.canonical_case(), "en-fr-jura");
    /// assert!(tag.is_canonical_case());
    ///
    /// // A tag the same profile *can* decompose still normalizes.
    /// assert_eq!(
    ///     canonical_case_with("ZH-hant-cn", Profile::ConcreteSyntaxLangtag)?,
    ///     "zh-Hant-CN"
    /// );
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn canonical_case(&self) -> String {
        if matches!(self.form, TagForm::ConcreteSyntaxOnly) {
            return self.tag.to_owned();
        }
        let mut canonical = String::with_capacity(self.tag.len());
        write_canonical_case(self.tag, &mut canonical);
        canonical
    }

    /// `true` when this tag is already spelled in §2.1.1 canonical case.
    ///
    /// Decides the same question as `tag.as_str() == tag.canonical_case()`
    /// without allocating.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::parse;
    ///
    /// for tag in ["en-US", "zh-Hans-CN", "es-419", "i-enochian", "de-CH-x-phonebk"] {
    ///     let parsed = parse(tag)?;
    ///     assert!(parsed.is_canonical_case(), "{tag} is already canonical");
    ///     // The same question the allocating rewrite answers.
    ///     assert_eq!(parsed.is_canonical_case(), parsed.as_str() == parsed.canonical_case());
    /// }
    ///
    /// let folded = parse("EN-us")?;
    /// assert!(!folded.is_canonical_case());
    /// assert_eq!(folded.canonical_case(), "en-US");
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn is_canonical_case(&self) -> bool {
        matches!(self.form, TagForm::ConcreteSyntaxOnly) || canonical_case_holds(self.tag)
    }

    /// This tag as an owning [`LanguageTagBuf`], copying the input once.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{LanguageTagBuf, parse};
    ///
    /// // The borrow ends with the input; the owning twin outlives it.
    /// let owned = {
    ///     let input = String::from("zh-Hans-CN-x-priv");
    ///     parse(&input)?.to_owned_tag()
    /// };
    /// assert_eq!(owned.as_str(), "zh-Hans-CN-x-priv");
    /// assert_eq!(owned.script(), Some("Hans"));
    /// assert_eq!(owned, LanguageTagBuf::parse("zh-Hans-CN-x-priv")?);
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn to_owned_tag(&self) -> LanguageTagBuf {
        LanguageTagBuf {
            tag: self.tag.to_owned(),
            form: self.form,
            sections: self.sections,
        }
    }
}

impl fmt::Display for LanguageTag<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.tag)
    }
}

impl AsRef<str> for LanguageTag<'_> {
    fn as_ref(&self) -> &str {
        self.tag
    }
}

impl Borrow<str> for LanguageTag<'_> {
    fn borrow(&self) -> &str {
        self.tag
    }
}

impl PartialEq for LanguageTag<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag
    }
}

impl Eq for LanguageTag<'_> {}

impl Hash for LanguageTag<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.tag.hash(state);
    }
}

impl Ord for LanguageTag<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.tag.cmp(other.tag)
    }
}

impl PartialOrd for LanguageTag<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// One `extension = singleton 1*("-" (2*8alphanum))` section of a tag.
///
/// Yielded by [`LanguageTag::extensions_by_singleton`]. The section is a slice
/// of the original input, so its case is whatever the author wrote.
///
/// # Examples
///
/// ```rust
/// use purrdf_iri::langtag::parse;
///
/// let tag = parse("EN-US-U-ISLAMCAL")?;
/// let extension = tag.extension('u').expect("a `u` extension");
/// assert_eq!(extension.singleton(), 'U');
/// assert_eq!(extension.as_str(), "U-ISLAMCAL");
/// assert_eq!(extension.to_string(), "U-ISLAMCAL");
/// assert_eq!(extension.subtags().collect::<Vec<_>>(), ["ISLAMCAL"]);
/// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Extension<'a> {
    /// The `singleton` that keys this extension.
    singleton: char,
    /// The whole section, singleton included (`u-islamcal`).
    section: &'a str,
}

impl<'a> Extension<'a> {
    /// The singleton this extension is keyed by (`'u'` in `u-islamcal`), as
    /// written.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::parse;
    ///
    /// let tag = parse("en-US-u-islamcal-t-en")?;
    /// assert_eq!(
    ///     tag.extensions_by_singleton()
    ///         .map(|extension| extension.singleton())
    ///         .collect::<Vec<_>>(),
    ///     ['u', 't']
    /// );
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub const fn singleton(self) -> char {
        self.singleton
    }

    /// The whole section including its singleton (`u-islamcal`).
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::parse;
    ///
    /// let tag = parse("de-DE-u-co-phonebk")?;
    /// let extension = tag.extension('u').expect("a `u` extension");
    /// assert_eq!(extension.as_str(), "u-co-phonebk");
    /// // A slice of the input, so it is also a slice of the extension run.
    /// assert_eq!(tag.extensions(), Some("u-co-phonebk"));
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub const fn as_str(self) -> &'a str {
        self.section
    }

    /// The subtags after the singleton, in order (`co`, `phonebk` for
    /// `u-co-phonebk`).
    ///
    /// Never empty: the `1*` in the production requires at least one.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::parse;
    ///
    /// let tag = parse("de-DE-u-co-phonebk-nu-latn-a-myext")?;
    /// assert_eq!(
    ///     tag.extension('u').expect("a `u` extension").subtags().collect::<Vec<_>>(),
    ///     ["co", "phonebk", "nu", "latn"]
    /// );
    /// // The singleton is never yielded, and the run is never empty.
    /// let myext = tag.extension('a').expect("an `a` extension");
    /// assert_eq!(myext.subtags().collect::<Vec<_>>(), ["myext"]);
    /// assert!(myext.subtags().next().is_some());
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    pub fn subtags(self) -> impl Iterator<Item = &'a str> {
        self.section
            .get(MARKER_PREFIX_WIDTH..)
            .into_iter()
            .flat_map(|subtags| subtags.split('-'))
    }
}

impl fmt::Display for Extension<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.section)
    }
}

impl AsRef<str> for Extension<'_> {
    fn as_ref(&self) -> &str {
        self.section
    }
}

/// An owning [`LanguageTag`].
///
/// The borrowing form is the working one — it copies nothing — but a caller
/// that stores a tag past the lifetime of the bytes it was read from needs the
/// tag to own them. This is that form: the same decomposition over a `String`,
/// with the trait set a map key or a sort key needs.
///
/// Its identity rules are [`LanguageTag`]'s, for the same reason: string-keyed
/// [`PartialEq`], [`Ord`] and [`Hash`], and therefore a lawful
/// [`Borrow<str>`] that lets `HashMap<LanguageTagBuf, _>` be probed with `&str`.
///
/// # Examples
///
/// ```rust
/// use std::collections::HashMap;
///
/// use purrdf_iri::langtag::{LanguageTagBuf, TagForm};
///
/// // `FromStr` is `parse` with the default profile.
/// let tag: LanguageTagBuf = "zh-Hans-CN-x-priv".parse()?;
/// assert_eq!(tag.form(), TagForm::Langtag);
/// assert_eq!(tag.script(), Some("Hans"));
/// assert_eq!(tag.private_use_subtags().collect::<Vec<_>>(), ["priv"]);
/// assert_eq!(tag.to_string(), "zh-Hans-CN-x-priv");
///
/// // `Borrow<str>` is why the owning form exists: a map keyed by a tag can be
/// // probed with a plain string.
/// let mut labels = HashMap::new();
/// labels.insert(tag, "simplified Chinese, private");
/// assert_eq!(labels.get("zh-Hans-CN-x-priv"), Some(&"simplified Chinese, private"));
///
/// // And it refuses exactly what the borrowing form refuses.
/// assert!("de-419-DE".parse::<LanguageTagBuf>().is_err());
/// assert!("de-DE".parse::<LanguageTagBuf>().is_ok());
/// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
/// ```
#[derive(Clone, Debug)]
pub struct LanguageTagBuf {
    /// The tag exactly as supplied.
    tag: String,
    /// Which top-level alternative matched.
    form: TagForm,
    /// Where each section of the production sat.
    sections: Sections,
}

impl LanguageTagBuf {
    /// Parses `tag` against [`Profile::Rfc5646`] into an owning tag.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{LanguageTagBuf, LanguageTagError};
    ///
    /// let tag = LanguageTagBuf::parse("sl-IT-nedis")?;
    /// assert_eq!(tag.primary_language(), Some("sl"));
    /// assert_eq!(tag.region(), Some("IT"));
    /// assert_eq!(tag.variants().collect::<Vec<_>>(), ["nedis"]);
    ///
    /// // §2.1's eight-character ceiling applies, as always under this profile —
    /// // and the neighbour one character shorter is still accepted.
    /// assert_eq!(
    ///     LanguageTagBuf::parse("x-purrdf-afrikaans"),
    ///     Err(LanguageTagError::SubtagLengthOverEight)
    /// );
    /// assert!(LanguageTagBuf::parse("x-purrdf-english").is_ok());
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// The typed [`LanguageTagError`] [`parse`] would have returned.
    pub fn parse(tag: &str) -> Result<Self, LanguageTagError> {
        Self::parse_with(tag, Profile::Rfc5646)
    }

    /// Parses `tag` against `profile` into an owning tag.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{LanguageTagBuf, Profile, TagForm};
    ///
    /// // The profile that admits the private-use families real projects publish.
    /// let tag = LanguageTagBuf::parse_with(
    ///     "x-gmeow-norwegiannynorsk",
    ///     Profile::Rfc5646PrivateUseRelaxed,
    /// )?;
    /// assert_eq!(tag.form(), TagForm::PrivateUse);
    /// assert_eq!(
    ///     tag.private_use_subtags().collect::<Vec<_>>(),
    ///     ["gmeow", "norwegiannynorsk"]
    /// );
    ///
    /// // The same string under the strict profile is refused, which is the
    /// // whole reason the parameter exists.
    /// assert!(LanguageTagBuf::parse_with("x-gmeow-norwegiannynorsk", Profile::Rfc5646).is_err());
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// The typed [`LanguageTagError`] [`parse_with`] would have returned.
    pub fn parse_with(tag: &str, profile: Profile) -> Result<Self, LanguageTagError> {
        parse_with(tag, profile).map(|parsed| parsed.to_owned_tag())
    }

    /// The borrowing view, which is where every section accessor lives.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::{LanguageTagBuf, parse};
    ///
    /// let owned = LanguageTagBuf::parse("hy-Latn-IT-arevela")?;
    /// let borrowed = owned.as_language_tag();
    /// // The two forms are one decomposition, not two that could drift.
    /// assert_eq!(borrowed, parse("hy-Latn-IT-arevela")?);
    /// assert_eq!(borrowed.script(), Some("Latn"));
    /// assert_eq!(borrowed.variants().collect::<Vec<_>>(), ["arevela"]);
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn as_language_tag(&self) -> LanguageTag<'_> {
        LanguageTag {
            tag: &self.tag,
            form: self.form,
            sections: self.sections,
        }
    }

    /// The tag exactly as supplied.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.tag
    }

    /// Consumes the tag, returning the string it owns.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::LanguageTagBuf;
    ///
    /// // No copy, and the string comes back exactly as it went in.
    /// let tag = LanguageTagBuf::parse("EN-us")?;
    /// assert_eq!(tag.into_string(), "EN-us");
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn into_string(self) -> String {
        self.tag
    }

    /// Which top-level alternative matched.
    #[must_use]
    pub const fn form(&self) -> TagForm {
        self.form
    }

    /// The primary language subtag, when the form has one.
    #[must_use]
    pub fn primary_language(&self) -> Option<&str> {
        self.as_language_tag().primary_language()
    }

    /// The extended-language subtags, hyphen-joined, when present.
    #[must_use]
    pub fn extended_language(&self) -> Option<&str> {
        self.as_language_tag().extended_language()
    }

    /// The script subtag, when present.
    #[must_use]
    pub fn script(&self) -> Option<&str> {
        self.as_language_tag().script()
    }

    /// The region subtag, when present.
    #[must_use]
    pub fn region(&self) -> Option<&str> {
        self.as_language_tag().region()
    }

    /// The variant subtags in order of appearance.
    pub fn variants(&self) -> impl Iterator<Item = &str> {
        self.as_language_tag().variants()
    }

    /// The raw extension section, hyphen-joined, when present.
    #[must_use]
    pub fn extensions(&self) -> Option<&str> {
        self.as_language_tag().extensions()
    }

    /// The extension sections, one per singleton, in order.
    pub fn extensions_by_singleton(&self) -> impl Iterator<Item = Extension<'_>> {
        split_extensions(self.extensions())
    }

    /// The first extension section keyed by `singleton`.
    #[must_use]
    pub fn extension(&self, singleton: char) -> Option<Extension<'_>> {
        self.as_language_tag().extension(singleton)
    }

    /// The private-use section including its `x`/`X` marker.
    #[must_use]
    pub fn private_use(&self) -> Option<&str> {
        self.as_language_tag().private_use()
    }

    /// The private-use subtags after the `x`/`X` marker, in order.
    pub fn private_use_subtags(&self) -> impl Iterator<Item = &str> {
        self.as_language_tag().private_use_subtags()
    }

    /// This tag rewritten in RFC 5646 §2.1.1 canonical case.
    #[must_use]
    pub fn canonical_case(&self) -> String {
        self.as_language_tag().canonical_case()
    }

    /// `true` when this tag is already spelled in §2.1.1 canonical case.
    #[must_use]
    pub fn is_canonical_case(&self) -> bool {
        self.as_language_tag().is_canonical_case()
    }

    /// This tag re-spelled in §2.1.1 canonical case, keeping the decomposition.
    ///
    /// Case is insignificant to every production, so the spans are unchanged by
    /// construction — the rewrite replaces bytes, never subtag boundaries.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_iri::langtag::LanguageTagBuf;
    ///
    /// let folded = LanguageTagBuf::parse("ZH-hant-cn")?;
    /// assert!(!folded.is_canonical_case());
    ///
    /// let canonical = folded.into_canonical_case();
    /// assert_eq!(canonical.as_str(), "zh-Hant-CN");
    /// // The sections survive the rewrite, because only bytes changed.
    /// assert_eq!(canonical.script(), Some("Hant"));
    /// assert_eq!(canonical.region(), Some("CN"));
    /// // …and it lands on the record a fresh parse would have given.
    /// assert_eq!(canonical, LanguageTagBuf::parse("zh-Hant-CN")?);
    /// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
    /// ```
    #[must_use]
    pub fn into_canonical_case(self) -> Self {
        if matches!(self.form, TagForm::ConcreteSyntaxOnly) {
            return self;
        }
        let mut canonical = String::with_capacity(self.tag.len());
        write_canonical_case(&self.tag, &mut canonical);
        Self {
            tag: canonical,
            ..self
        }
    }
}

impl fmt::Display for LanguageTagBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.tag)
    }
}

impl AsRef<str> for LanguageTagBuf {
    fn as_ref(&self) -> &str {
        &self.tag
    }
}

impl Borrow<str> for LanguageTagBuf {
    fn borrow(&self) -> &str {
        &self.tag
    }
}

impl PartialEq for LanguageTagBuf {
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag
    }
}

impl Eq for LanguageTagBuf {}

impl Hash for LanguageTagBuf {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.tag.hash(state);
    }
}

impl Ord for LanguageTagBuf {
    fn cmp(&self, other: &Self) -> Ordering {
        self.tag.cmp(&other.tag)
    }
}

impl PartialOrd for LanguageTagBuf {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl FromStr for LanguageTagBuf {
    type Err = LanguageTagError;

    fn from_str(tag: &str) -> Result<Self, Self::Err> {
        Self::parse(tag)
    }
}

impl From<LanguageTag<'_>> for LanguageTagBuf {
    fn from(tag: LanguageTag<'_>) -> Self {
        tag.to_owned_tag()
    }
}

/// The subtags of one hyphen-joined run, or nothing when the run is absent.
///
/// A free function rather than a method because both [`LanguageTag`] and
/// [`LanguageTagBuf`] need it at *different* lifetimes: the borrowing form
/// yields slices of the input it was parsed from, the owning form slices of the
/// `String` it holds.
fn subtags_in(run: Option<&str>) -> impl Iterator<Item = &str> {
    run.into_iter().flat_map(|section| section.split('-'))
}

/// The extension sections of one hyphen-joined extension run, keyed by
/// singleton. The twin of [`subtags_in`], and a free function for the same
/// reason.
fn split_extensions(run: Option<&str>) -> impl Iterator<Item = Extension<'_>> {
    let mut rest = run.unwrap_or_default();
    core::iter::from_fn(move || next_extension(&mut rest))
}

/// Splits the leading `extension` section off a hyphen-joined extension run,
/// advancing `rest` past it.
///
/// The section ends immediately before the next one-character subtag, which can
/// only be the following singleton: every `extension` subtag is `2*8alphanum`.
fn next_extension<'a>(rest: &mut &'a str) -> Option<Extension<'a>> {
    if rest.is_empty() {
        return None;
    }
    let mut end = rest.len();
    let mut offset = 0usize;
    for (index, subtag) in rest.split('-').enumerate() {
        if index > 0 && subtag.len() == SINGLETON_LENGTH {
            // Back up over the hyphen that joined this singleton to the section
            // being split off, so neither side keeps a dangling separator.
            end = offset - 1;
            break;
        }
        offset += subtag.len() + 1;
    }
    let (section, tail) = rest.split_at(end);
    *rest = tail.strip_prefix('-').unwrap_or_default();
    let singleton = section.chars().next()?;
    Some(Extension { singleton, section })
}

/// `true` when `tag` matches the RFC 5646 `Language-Tag` production.
///
/// # Examples
///
/// ```rust
/// use purrdf_iri::langtag::is_well_formed;
///
/// // All three top-level alternatives.
/// assert!(is_well_formed("en-US"));
/// assert!(is_well_formed("x-purrdf-english"));
/// assert!(is_well_formed("i-enochian"));
///
/// // Well-formedness is syntax only: no subtag is ever looked up, so an
/// // unregistered language, script and region are all well-formed…
/// assert!(is_well_formed("qq-Zzzz-QQ"));
/// // …and so is a duplicate extension singleton, which §2.2.9 puts on the
/// // invalid-but-well-formed side.
/// assert!(is_well_formed("ar-a-aaa-b-bbb-a-ccc"));
///
/// // What actually fails is the ABNF, each refusal beside its neighbour.
/// assert!(!is_well_formed("e"));
/// assert!(is_well_formed("en"));
/// assert!(!is_well_formed("en--US"));
/// assert!(is_well_formed("en-US"));
/// assert!(!is_well_formed("a1"));
/// assert!(is_well_formed("aa"));
/// ```
#[must_use]
pub fn is_well_formed(tag: &str) -> bool {
    parse(tag).is_ok()
}

/// The RDF 1.2 identity fold of a language tag: its ASCII lowercase spelling.
///
/// RDF 1.2 Concepts §3.3 gives language tags a lowercase value space — two
/// literals whose tags differ only in case are the same term — and every
/// `Language-Tag` this module accepts is ASCII, so the fold is ASCII
/// lowercasing: on a well-formed tag it agrees with Unicode lowercasing byte for
/// byte. This is the key under which a store identifies a tag and under which
/// two tags compare case-insensitively (a language-range match, a
/// language-keyed map); it is not the §2.1.1 presentation case, which
/// [`canonical_case`] writes. It never judges the tag: fold what the grammar has
/// accepted.
///
/// # Examples
///
/// ```rust
/// use purrdf_iri::langtag::{identity_fold, is_identity_folded};
///
/// assert_eq!(identity_fold("en-US"), "en-us");
/// assert_eq!(identity_fold("zh-Hant-TW"), "zh-hant-tw");
/// assert!(is_identity_folded("en-us"));
/// assert!(!is_identity_folded("en-US"));
/// ```
#[must_use]
pub fn identity_fold(tag: &str) -> String {
    identity_fold_with_memory(
        tag,
        &mut purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident),
    )
    .expect("resident language identity fold allocation failed")
}

/// Fold a language identity into an originally admitted destination.
///
/// # Errors
/// Returns native layout, admission or allocator refusal.
pub fn identity_fold_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
    tag: &str,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<String, purrdf_lex::allocation::StorageError> {
    let mut text = memory.string(tag)?;
    text.make_ascii_lowercase();
    Ok(text)
}

/// `true` when `tag` is already its own [`identity_fold`], tested without
/// building the folded copy.
#[must_use]
pub fn is_identity_folded(tag: &str) -> bool {
    !tag.bytes().any(|byte| byte.is_ascii_uppercase())
}

/// `true` when `tag` matches the `Language-Tag` production as `profile` draws
/// it. [`is_well_formed`] is this with [`Profile::Rfc5646`].
///
/// # Examples
///
/// ```rust
/// use purrdf_iri::langtag::{Profile, is_well_formed, is_well_formed_with};
///
/// // The profile-free entry point is `Profile::Rfc5646`, exactly.
/// assert_eq!(
///     is_well_formed("de-CH-x-phonebk"),
///     is_well_formed_with("de-CH-x-phonebk", Profile::Rfc5646)
/// );
///
/// // Why the profile matters: an ingesting Turtle parser holds a tag to the
/// // `LANGTAG` terminal its own grammar states, which is looser than §2.1.
/// assert!(!is_well_formed_with("en-fr-jura", Profile::Rfc5646));
/// assert!(is_well_formed_with("en-fr-jura", Profile::ConcreteSyntaxLangtag));
///
/// // A caller deciding whether a tag is fit to publish wants the strict one,
/// // which is why the looser profile is never the default.
/// assert!(!is_well_formed_with("abcdefghijklmnop", Profile::Rfc5646));
/// assert!(is_well_formed_with("abcdefghijklmnop", Profile::ConcreteSyntaxLangtag));
/// ```
#[must_use]
pub fn is_well_formed_with(tag: &str, profile: Profile) -> bool {
    parse_with(tag, profile).is_ok()
}

/// Rewrites `tag` in the **RFC 5646 §2.1.1** canonical case convention.
///
/// # The rule
///
/// §2.1.1 is a recommendation about *presentation*, not part of the grammar:
/// "all subtags, including extension and private use subtags, use lowercase
/// letters with two exceptions: two-letter and four-letter subtags that neither
/// appear at the start of the tag nor occur after singletons. Such two-letter
/// subtags are all uppercase … and four-letter subtags are titlecase". So
/// `de-de` becomes `de-DE`, `zh-hant` becomes `zh-Hant`, and `EN-us` becomes
/// `en-US`.
///
/// # The two forms with their own rule
///
/// * A **grandfathered** tag keeps its *registered* spelling, which the §2.2.8
///   list holds verbatim: `I-ENOCHIAN` becomes `i-enochian`, `en-gb-oed`
///   becomes `en-GB-oed`, `SGN-be-fr` becomes `sgn-BE-FR`. These are canonical
///   by registration rather than by rule, so they are looked up, not derived.
/// * A **whole-tag private-use** form (`x-…`) lowercases entirely. It falls out
///   of the positional rule rather than needing a special case — the `x` marker
///   *is* a one-character subtag, so every subtag after it is "after a
///   singleton" — but it is worth stating, because the naive reading of "title-
///   case the four-letter subtag" would corrupt `x-gmeow-chinese-latn` into a
///   `Latn` that is not a script and never was. Private-use subtags are
///   case-insensitive and carry no title-case rule at any length.
///
/// The rewrite touches bytes only, never subtag boundaries, so the result is
/// well-formed under the same profile and re-parses to an equal tag. It is
/// idempotent.
///
/// # Examples
///
/// ```rust
/// use purrdf_iri::langtag::{Profile, canonical_case, canonical_case_with};
///
/// // The three conventions: language lower, region upper, script title.
/// assert_eq!(canonical_case("de-de")?, "de-DE");
/// assert_eq!(canonical_case("zh-hant")?, "zh-Hant");
/// assert_eq!(canonical_case("EN-us")?, "en-US");
///
/// // A grandfathered tag keeps its registered spelling.
/// assert_eq!(canonical_case("EN-GB-OED")?, "en-GB-oed");
/// assert_eq!(canonical_case("I-ENOCHIAN")?, "i-enochian");
///
/// // A whole-tag private-use form lowercases, and nothing in it is a script.
/// assert_eq!(canonical_case("X-GMEOW-CHINESE-LATN")?, "x-gmeow-chinese-latn");
///
/// // Long private-use subtags need the profile that admits them, and then
/// // come back byte-identical.
/// assert_eq!(
///     canonical_case_with("x-gmeow-norwegiannynorsk", Profile::Rfc5646PrivateUseRelaxed)?,
///     "x-gmeow-norwegiannynorsk"
/// );
/// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
/// ```
///
/// # Errors
///
/// A typed [`LanguageTagError`]: there is no canonical case for a string that
/// is not a language tag, and inventing one would be the silent-drop bug in its
/// normalizing disguise.
pub fn canonical_case(tag: &str) -> Result<String, LanguageTagError> {
    canonical_case_with(tag, Profile::Rfc5646)
}

/// Rewrites `tag` in §2.1.1 canonical case, accepting whatever `profile` does.
///
/// [`canonical_case`] is this with [`Profile::Rfc5646`], and describes the rule.
/// A tag accepted only by a terminal profile has no RFC 5646
/// reading and therefore no sections; §2.1.1's rule is positional, so it still
/// applies, and it is applied exactly as written.
///
/// # Examples
///
/// ```rust
/// use purrdf_iri::langtag::{LanguageTagError, Profile, canonical_case, canonical_case_with};
///
/// // The private-use families downstream projects publish need the profile
/// // that admits them, and then come back byte-identical: nothing in the
/// // private-use space is title-cased at any length.
/// assert_eq!(
///     canonical_case("x-gmeow-norwegiannynorsk"),
///     Err(LanguageTagError::SubtagLengthOverEight)
/// );
/// assert_eq!(
///     canonical_case_with("x-gmeow-norwegiannynorsk", Profile::Rfc5646PrivateUseRelaxed)?,
///     "x-gmeow-norwegiannynorsk"
/// );
/// assert_eq!(
///     canonical_case_with("X-PURRDF-ENGLISH", Profile::Rfc5646PrivateUseRelaxed)?,
///     "x-purrdf-english"
/// );
///
/// // A terminal-only tag has no productions to assign case by, so it is handed
/// // back unchanged rather than cased as if it had a region and a script.
/// assert_eq!(
///     canonical_case_with("en-fr-jura", Profile::ConcreteSyntaxLangtag)?,
///     "en-fr-jura"
/// );
/// // The same profile still normalizes a tag it *can* decompose.
/// assert_eq!(
///     canonical_case_with("EN-us", Profile::ConcreteSyntaxLangtag)?,
///     "en-US"
/// );
/// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
/// ```
///
/// # Errors
///
/// A typed [`LanguageTagError`] naming the production that refused.
pub fn canonical_case_with(tag: &str, profile: Profile) -> Result<String, LanguageTagError> {
    Ok(parse_with(tag, profile)?.canonical_case())
}

/// Parses `tag` against `Language-Tag = langtag / privateuse / grandfathered`.
///
/// The three alternatives are tried in the order below, and the `langtag` body
/// is one call per line of the production:
///
/// | ABNF | implemented by |
/// |------|----------------|
/// | `grandfathered` | `is_grandfathered` |
/// | `privateuse` (whole tag) | `take_private_use` |
/// | `language = 2*3ALPHA ["-" extlang] / 4ALPHA / 5*8ALPHA` | `take_language` |
/// | `extlang = 3ALPHA *2("-" 3ALPHA)` | `take_extlang` |
/// | `["-" script]` | `Cursor::take_if(is_script)` |
/// | `["-" region]` | `Cursor::take_if(is_region)` |
/// | `*("-" variant)` | `take_variants` |
/// | `*("-" extension)` | `take_extensions` |
/// | `["-" privateuse]` | `take_private_use` |
///
/// # Examples
///
/// ```rust
/// use purrdf_iri::langtag::{LanguageTagError, parse};
///
/// // One call per line of the production, one section per accessor.
/// let tag = parse("sl-rozaj-biske-1994")?;
/// assert_eq!(tag.primary_language(), Some("sl"));
/// assert_eq!(tag.variants().collect::<Vec<_>>(), ["rozaj", "biske", "1994"]);
///
/// // A refusal names the production that refused, not just "invalid".
/// assert_eq!(
///     parse("zh-cmn-yue-nan-hak"),
///     Err(LanguageTagError::ExtlangRepetitionExceeded)
/// );
/// // `extlang = 3ALPHA *2("-" 3ALPHA)`: three subtags is the bound, and a
/// // spent repetition must not poison the sections that follow it.
/// assert!(parse("zh-cmn-yue-nan").is_ok());
/// assert!(parse("zh-cmn-yue-nan-Hant-CN").is_ok());
/// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
/// ```
///
/// # Errors
///
/// A typed [`LanguageTagError`] naming the production that refused; see that
/// type for the failure map.
pub fn parse(tag: &str) -> Result<LanguageTag<'_>, LanguageTagError> {
    parse_with(tag, Profile::Rfc5646)
}

/// The `{1,8}` repetition XSD 1.1 Part 2 §3.3.3 puts on every subtag of an `xsd:language`
/// value, the first and private-use ones included.
///
/// The number equals RFC 5646 §2.1's subtag ceiling but is a different rule: the profiles that
/// lift the §2.1 ceiling after an `x` marker do not apply, because the schema pattern gives
/// `x` no meaning.
const XSD_LANGUAGE_SUBTAG_CEILING: usize = 8;

/// A string outside the lexical space of `xsd:language`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum XsdLanguageError {
    /// The shape is not `[a-zA-Z]+ ('-' [a-zA-Z0-9]+)*`.
    Shape(LanguageTagError),
    /// This subtag is longer than the pattern's eight characters.
    Subtag(String),
}

impl purrdf_hash::error::StructuredError for XsdLanguageError {
    purrdf_hash::error_visit! {
        Shape(cause) => "xsd-language-shape" { "cause" => Cause(cause) },
        Subtag(subtag) => "xsd-language-subtag" { "subtag" => Text(subtag) },
    }
}

impl fmt::Display for XsdLanguageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shape(error) => {
                write!(
                    f,
                    "invalid language value ({}: {error})",
                    error.diagnostic_code()
                )
            }
            Self::Subtag(subtag) => write!(
                f,
                "invalid language value: subtag `{subtag}` runs past the \
                 {XSD_LANGUAGE_SUBTAG_CEILING}-character xsd:language bound"
            ),
        }
    }
}

impl core::error::Error for XsdLanguageError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Shape(error) => Some(error),
            Self::Subtag(_) => None,
        }
    }
}

/// Check `value` against the lexical space of `xsd:language`.
///
/// XSD 1.1 Part 2 §3.3.3 gives `language` the flat pattern
/// `[a-zA-Z]{1,8}(-[a-zA-Z0-9]{1,8})*`, which has no BCP 47 production structure:
/// `en-fr-jura` is inside it, and `x-purrdf-afrikaans` is outside it. The shape is the
/// concrete syntaxes' `LANGTAG` terminal ([`Profile::ConcreteSyntaxLangtag`]); the eight
/// character bound on every subtag is added here.
///
/// # Errors
///
/// [`XsdLanguageError::Shape`] for a shape the terminal refuses, and
/// [`XsdLanguageError::Subtag`] for the first subtag past eight characters.
///
/// ```rust
/// use purrdf_iri::langtag::validate_xsd_language;
///
/// assert!(validate_xsd_language("en-fr-jura").is_ok());
/// assert!(validate_xsd_language("en us").is_err());
/// assert!(validate_xsd_language("x-purrdf-afrikaans").is_err());
/// ```
pub fn validate_xsd_language(value: &str) -> Result<(), XsdLanguageError> {
    parse_with(value, Profile::ConcreteSyntaxLangtag).map_err(XsdLanguageError::Shape)?;
    // Every byte the terminal accepted is ASCII, so `len` counts the pattern's characters.
    match value
        .split('-')
        .find(|subtag| subtag.len() > XSD_LANGUAGE_SUBTAG_CEILING)
    {
        Some(subtag) => Err(XsdLanguageError::Subtag(subtag.to_owned())),
        None => Ok(()),
    }
}

/// Parse the RFC 5646 `langtag` production, including an optional private-use suffix.
///
/// A grandfathered spelling is accepted when it independently satisfies `langtag`.
///
/// # Errors
/// Returns the native grammar refusal for input outside the `langtag` production.
pub fn parse_langtag(tag: &str) -> Result<LanguageTag<'_>, LanguageTagError> {
    let profile = Profile::Rfc5646;
    let control = Control { checkpoint: None };
    resident_tag(
        check_subtag_envelope(tag, profile, control)
            .and_then(|()| parse_langtag_production(tag, Cursor::new(tag, control), profile)),
    )
}

/// Parses `tag` against the grammar `profile` names.
///
/// For the two RFC 5646 profiles the decomposition is the one [`parse`]
/// documents, and `profile` only selects which bounds the `privateuse` subtags
/// are held to. [`Profile::ConcreteSyntaxLangtag`] replaces the production with
/// the concrete syntaxes' `LANGTAG` terminal; see [`Profile`] for what each
/// variant widens.
///
/// # Examples
///
/// ```rust
/// use purrdf_iri::langtag::{Profile, TagForm, parse, parse_with};
///
/// // Widening never costs a caller its decomposition: a tag the narrower
/// // profile accepts parses to the SAME record under every wider one.
/// let strict = parse("de-CH-x-phonebk")?;
/// for profile in [Profile::Rfc5646PrivateUseRelaxed, Profile::ConcreteSyntaxLangtag] {
///     assert_eq!(parse_with("de-CH-x-phonebk", profile)?, strict);
/// }
///
/// // Only a tag with no RFC 5646 reading at all comes back with no sections,
/// // because the `LANGTAG` terminal genuinely names none.
/// let terminal = parse_with("fr-be-fbcl", Profile::ConcreteSyntaxLangtag)?;
/// assert_eq!(terminal.form(), TagForm::ConcreteSyntaxOnly);
/// assert_eq!(terminal.primary_language(), None);
/// // …and the neighbour that does have one keeps it.
/// assert_eq!(
///     parse_with("fr-BE", Profile::ConcreteSyntaxLangtag)?.region(),
///     Some("BE")
/// );
/// # Ok::<(), purrdf_iri::langtag::LanguageTagError>(())
/// ```
///
/// # Errors
///
/// A typed [`LanguageTagError`] naming the production that refused; see that
/// type for the failure map.
pub fn parse_with(tag: &str, profile: Profile) -> Result<LanguageTag<'_>, LanguageTagError> {
    resident_tag(parse_native(tag, profile, Control { checkpoint: None }))
}

fn resident_tag(parsed: ReadResult<LanguageTag<'_>>) -> Result<LanguageTag<'_>, LanguageTagError> {
    parsed.map_err(|error| match error {
        purrdf_lex::control::ControlledError::Native(cause) => cause,
        purrdf_lex::control::ControlledError::Control(_) => {
            unreachable!("resident language parser has no callback")
        }
    })
}

type ReadResult<T> = Result<
    T,
    purrdf_lex::control::ControlledError<LanguageTagError, purrdf_lex::allocation::StorageError>,
>;

#[derive(Clone, Copy)]
struct Control<'a> {
    checkpoint: Option<&'a dyn Fn(u64) -> Result<(), purrdf_lex::allocation::StorageError>>,
}
impl fmt::Debug for Control<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Control").finish_non_exhaustive()
    }
}
impl Control<'_> {
    fn checkpoint(self, units: u64) -> ReadResult<()> {
        if let Some(checkpoint) = self.checkpoint {
            checkpoint(units).map_err(purrdf_lex::control::ControlledError::Control)?;
        }
        Ok(())
    }
    fn separator(self, bytes: &[u8]) -> ReadResult<Option<usize>> {
        if self.checkpoint.is_none() {
            return Ok(bytes.iter().position(|&byte| byte == b'-'));
        }
        for (index, chunk) in bytes.chunks(256).enumerate() {
            self.checkpoint(chunk.len() as u64)?;
            if let Some(at) = chunk.iter().position(|&byte| byte == b'-') {
                return Ok(Some(index * 256 + at));
            }
        }
        Ok(None)
    }
    fn all(self, text: &str, predicate: impl Fn(u8) -> bool) -> ReadResult<bool> {
        if self.checkpoint.is_none() {
            return Ok(text.bytes().all(predicate));
        }
        for chunk in text.as_bytes().chunks(256) {
            self.checkpoint(chunk.len() as u64)?;
            if !chunk.iter().copied().all(&predicate) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Parse the native language grammar under the original account's progress authority.
/// The returned tag borrows `tag` and allocates no storage.
/// # Errors
/// Preserves native language errors separately from original storage/progress refusal.
pub fn parse_with_memory<'a, S: purrdf_lex::allocation::Admission + ?Sized>(
    tag: &'a str,
    profile: Profile,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> ReadResult<LanguageTag<'a>> {
    let enabled = memory.admission().progress_enabled();
    let memory = core::cell::RefCell::new(memory);
    let checkpoint = |units| memory.borrow_mut().admission_mut().checkpoint(units);
    let control = Control {
        checkpoint: enabled.then_some(&checkpoint),
    };
    let parsed = parse_native(tag, profile, control)?;
    control.checkpoint(0)?;
    Ok(parsed)
}

fn parse_native<'a>(
    tag: &'a str,
    profile: Profile,
    control: Control<'_>,
) -> ReadResult<LanguageTag<'a>> {
    control.checkpoint(0)?;
    if matches!(
        profile,
        Profile::ConcreteSyntaxLangtagBounded | Profile::ConcreteSyntaxLangtag
    ) {
        return parse_concrete_syntax_langtag(tag, profile, control);
    }

    // `grandfathered` first: it is a closed set of literals, most of which the
    // `langtag` production cannot analyse at all (`i-ami` has a one-letter
    // primary language) and some of which it would analyse into *different*
    // components (`art-lojban` would read as a language plus a variant). The
    // set is disjoint from `privateuse`, so only `langtag` is shadowed, and
    // only for the 26 tags the RFC says are grandfathered.
    if is_grandfathered(tag) {
        return Ok(LanguageTag::whole(tag, TagForm::Grandfathered, None));
    }

    // Every remaining alternative is a hyphen-separated list of 1..=8-character
    // subtags. Checking that envelope once, up front, keeps the two length
    // failures out of the production functions below, which then only ever ask
    // "does this subtag have the shape my production names?".
    check_subtag_envelope(tag, profile, control)?;

    let mut cursor = Cursor::new(tag, control);

    // `privateuse` as the whole tag. It is the only alternative that may begin
    // with the reserved `x` singleton, so a leading `x` commits to it: there is
    // no `langtag` reading to fall back to.
    if let Some(span) = take_private_use(&mut cursor, profile)? {
        require_exhausted(&cursor)?;
        return Ok(LanguageTag::whole(tag, TagForm::PrivateUse, Some(span)));
    }

    parse_langtag_production(tag, cursor, profile)
}

fn parse_langtag_production<'a>(
    tag: &'a str,
    mut cursor: Cursor<'a, '_>,
    profile: Profile,
) -> ReadResult<LanguageTag<'a>> {
    // `langtag = language ["-" script] ["-" region] *("-" variant)
    //            *("-" extension) ["-" privateuse]`
    let (language, extlang) = take_language(&mut cursor)?;
    let script = cursor.take_if(is_script)?;
    let region = cursor.take_if(is_region)?;
    let variants = take_variants(&mut cursor)?;
    let extensions = take_extensions(&mut cursor)?;
    let private_use = take_private_use(&mut cursor, profile)?;
    require_exhausted(&cursor)?;

    Ok(LanguageTag::decomposed(
        tag,
        TagForm::Langtag,
        Sections {
            language: Some(language),
            extlang,
            script,
            region,
            variants,
            extensions,
            private_use,
        },
    ))
}

/// The two terminal profiles ([`Profile::ConcreteSyntaxLangtagBounded`],
/// [`Profile::ConcreteSyntaxLangtag`]): the `LANGTAG` terminal rather than the
/// RFC 5646 production.
///
/// The RFC 5646 reading is tried FIRST, and not as an optimisation: the
/// terminal is a strict superset of [`Profile::Rfc5646PrivateUseRelaxed`] — the
/// production's every subtag is non-empty and alphanumeric, and its every first
/// subtag is all-ALPHA (`language` is ALPHA, `privateuse` opens with `x`, and
/// all 26 grandfathered tags begin with letters) — so whenever that reading
/// exists it is a reading of the *same* accepted tag, and reporting it keeps
/// the decomposition a caller would have got from the narrower profile. Only a
/// tag with no such reading falls through to the terminal, where there is
/// nothing to decompose.
///
/// The bounded profile then re-applies the §2.1 length envelope to that
/// fall-through, and in that order: the terminal's own refusals are about
/// *shape*, and naming the shape is more use to a reader than naming a length
/// for a subtag that was never admissible at any length (`123456789` is refused
/// for not being ALPHA, not for being nine characters). A tag that took the
/// RFC 5646 reading above needs no envelope check, having already passed the
/// same one inside [`parse_with`].
fn parse_concrete_syntax_langtag<'a>(
    tag: &'a str,
    profile: Profile,
    control: Control<'_>,
) -> ReadResult<LanguageTag<'a>> {
    match parse_native(tag, Profile::Rfc5646PrivateUseRelaxed, control) {
        Ok(parsed) => return Ok(parsed),
        Err(error @ purrdf_lex::control::ControlledError::Control(_)) => return Err(error),
        Err(purrdf_lex::control::ControlledError::Native(_)) => {}
    }
    check_langtag_terminal(tag, control)?;
    if matches!(profile, Profile::ConcreteSyntaxLangtagBounded) {
        check_subtag_envelope(tag, profile, control)?;
    }
    Ok(LanguageTag::whole(tag, TagForm::ConcreteSyntaxOnly, None))
}

/// `LANGTAG ::= '@' [a-zA-Z]+ ('-' [a-zA-Z0-9]+)*`, minus the `@` the lexer has
/// already taken.
///
/// One `+` per subtag is the whole grammar, so the emptiness test comes before
/// the character-class test at every position: `all_alpha` and `all_alphanum`
/// are vacuously true for the empty string, and without the ordering `en-`
/// would be accepted.
fn check_langtag_terminal(tag: &str, control: Control<'_>) -> ReadResult<()> {
    let mut cursor = Cursor::new(tag, control);
    let (_, primary) = cursor.peek()?.expect("a split has its first subtag");
    if primary.is_empty() {
        return Err(LanguageTagError::SubtagLengthZero.into());
    }
    if !control.all(primary, |byte| byte.is_ascii_alphabetic())? {
        return Err(LanguageTagError::TerminalPrimaryNotAlpha.into());
    }
    cursor.bump()?;
    while let Some((_, subtag)) = cursor.peek()? {
        if subtag.is_empty() {
            return Err(LanguageTagError::SubtagLengthZero.into());
        }
        if !control.all(subtag, |byte| byte.is_ascii_alphanumeric())? {
            return Err(LanguageTagError::TerminalSubtagNotAlphanum.into());
        }
        cursor.bump()?;
    }
    Ok(())
}

/// The **registered** spelling of `tag`, when it is one of the 26 closed
/// `grandfathered` tags of §2.2.8.
///
/// Whole-tag comparison, so `zh-min` and `zh-min-nan` cannot shadow each other,
/// and case-insensitive, because RFC 5234 literals are. Returning the registry's
/// own spelling rather than a bool is what lets §2.1.1 canonical case *preserve*
/// these tags instead of deriving them: the registered forms are the canonical
/// ones by fiat, not by rule.
fn registered_grandfathered(tag: &str) -> Option<&'static str> {
    GRANDFATHERED
        .iter()
        .copied()
        .find(|candidate| candidate.eq_ignore_ascii_case(tag))
}

/// `true` when `tag` is one of the 26 closed `grandfathered` tags of §2.2.8.
fn is_grandfathered(tag: &str) -> bool {
    registered_grandfathered(tag).is_some()
}

/// The case RFC 5646 §2.1.1 asks of one subtag position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubtagCase {
    /// Every character lowercase — the default, and the whole rule for the
    /// first subtag and for everything after a singleton.
    Lower,
    /// Every character uppercase — a two-character `region`.
    Upper,
    /// First character uppercase, rest lowercase — a four-character `script`.
    Title,
}

/// The §2.1.1 case convention for the subtag at `index`, given whether a
/// `singleton` (or the `x` private-use marker) has already been seen.
///
/// §2.1.1 states the rule *positionally* rather than by production — everything
/// is lowercase except "two-letter and four-letter subtags that neither appear
/// at the start of the tag nor occur after singletons", which are uppercase and
/// title-case respectively. That is exactly this function, and it is why the
/// rule applies to the raw subtag sequence with no parse tree in hand. The
/// carve-outs are not decoration: they are what keeps `x-gmeow-chinese-latn`
/// from acquiring a `Latn` that was never a script subtag, and what keeps the
/// four-character subtags of an extension (`de-DE-u-co-phonebk`) lowercase.
const fn subtag_case(index: usize, after_singleton: bool, length: usize) -> SubtagCase {
    if index == 0 || after_singleton {
        return SubtagCase::Lower;
    }
    match length {
        2 => SubtagCase::Upper,
        4 => SubtagCase::Title,
        _ => SubtagCase::Lower,
    }
}

/// One byte of a subtag, cased as `case` asks. `first` selects the title-case
/// pivot and is ignored by the other two conventions.
const fn cased_byte(byte: u8, case: SubtagCase, first: bool) -> u8 {
    match case {
        SubtagCase::Lower => byte.to_ascii_lowercase(),
        SubtagCase::Upper => byte.to_ascii_uppercase(),
        SubtagCase::Title if first => byte.to_ascii_uppercase(),
        SubtagCase::Title => byte.to_ascii_lowercase(),
    }
}

/// Appends the §2.1.1 canonical spelling of `tag` to `out`.
///
/// Only bytes change: the subtag boundaries are copied across untouched, which
/// is what makes the rewrite safe to apply to an already-parsed tag without
/// re-deriving its spans.
fn write_canonical_case(tag: &str, out: &mut String) {
    if let Some(registered) = registered_grandfathered(tag) {
        out.push_str(registered);
        return;
    }
    let mut after_singleton = false;
    for (index, subtag) in tag.split('-').enumerate() {
        if index > 0 {
            out.push('-');
        }
        let case = subtag_case(index, after_singleton, subtag.len());
        for (position, byte) in subtag.bytes().enumerate() {
            out.push(char::from(cased_byte(byte, case, position == 0)));
        }
        after_singleton = after_singleton || subtag.len() == SINGLETON_LENGTH;
    }
}

/// `true` when `tag` is already spelled in §2.1.1 canonical case. The same walk
/// as [`write_canonical_case`], comparing instead of appending.
fn canonical_case_holds(tag: &str) -> bool {
    if let Some(registered) = registered_grandfathered(tag) {
        return tag == registered;
    }
    let mut after_singleton = false;
    for (index, subtag) in tag.split('-').enumerate() {
        let case = subtag_case(index, after_singleton, subtag.len());
        let cased = subtag
            .bytes()
            .enumerate()
            .all(|(position, byte)| byte == cased_byte(byte, case, position == 0));
        if !cased {
            return false;
        }
        after_singleton = after_singleton || subtag.len() == SINGLETON_LENGTH;
    }
    true
}

/// Enforces the subtag-length envelope every production shares.
///
/// Byte lengths are used rather than character counts. That is exact for the
/// grammar, whose every terminal is ASCII: a subtag that would need the
/// distinction is one containing a multi-byte character, which no production
/// admits anyway.
///
/// Under every profile but [`Profile::Rfc5646`] the ceiling stops applying at
/// the first standalone `x`/`X` subtag, because every subtag from there on is
/// a `privateuse` subtag and nothing else can be: `singleton` carves `x` out,
/// and no other production admits a one-character subtag. The zero-length
/// refusal is unconditional — an empty subtag fits no production under any
/// profile. Lifting the ceiling *here* as well as in
/// the private-use production is what keeps this pre-pass and the productions
/// below in agreement, rather than having the pre-pass refuse a tag the
/// productions would have taken.
fn check_subtag_envelope(tag: &str, profile: Profile, control: Control<'_>) -> ReadResult<()> {
    let relaxed = matches!(
        profile,
        Profile::Rfc5646PrivateUseRelaxed
            | Profile::ConcreteSyntaxLangtagBounded
            | Profile::ConcreteSyntaxLangtag
    );
    let mut ceiling_applies = true;
    let mut cursor = Cursor::new(tag, control);
    while let Some((_, subtag)) = cursor.peek()? {
        if subtag.is_empty() {
            return Err(LanguageTagError::SubtagLengthZero.into());
        }
        if ceiling_applies && subtag.len() > SUBTAG_CEILING {
            return Err(LanguageTagError::SubtagLengthOverEight.into());
        }
        if relaxed && is_private_use_marker(subtag) {
            ceiling_applies = false;
        }
        cursor.bump()?;
    }
    Ok(())
}

/// A forward cursor over a tag's hyphen-separated subtags.
///
/// Holds a byte offset rather than an iterator so that each accepted subtag can
/// report the [`Span`] it occupied, which is what lets the accessors on
/// [`LanguageTag`] slice the original input.
#[derive(Debug)]
struct Cursor<'a, 'c> {
    /// The tag being walked.
    tag: &'a str,
    control: Control<'c>,
    /// Byte offset at which the pending subtag starts.
    at: usize,
    /// Set once the final subtag has been consumed. Needed because a cursor
    /// sitting at `tag.len()` is otherwise indistinguishable from one pointing
    /// at a trailing empty subtag.
    exhausted: bool,
}

impl<'a, 'c> Cursor<'a, 'c> {
    /// A cursor positioned at the first subtag of `tag`.
    const fn new(tag: &'a str, control: Control<'c>) -> Self {
        Self {
            tag,
            control,
            at: 0,
            exhausted: false,
        }
    }

    /// The pending subtag and the span it occupies, without consuming it.
    fn peek(&self) -> ReadResult<Option<(Span, &'a str)>> {
        if self.exhausted {
            return Ok(None);
        }
        let rest: &'a str = &self.tag[self.at..];
        let length = self
            .control
            .separator(rest.as_bytes())?
            .unwrap_or(rest.len());
        let (text, _) = rest.split_at(length);
        Ok(Some((
            Span {
                start: self.at,
                end: self.at + length,
            },
            text,
        )))
    }

    /// Consumes the pending subtag.
    fn bump(&mut self) -> ReadResult<()> {
        let rest = &self.tag[self.at..];
        match self.control.separator(rest.as_bytes())? {
            Some(separator) => self.at += separator + 1,
            None => {
                self.at = self.tag.len();
                self.exhausted = true;
            }
        }
        Ok(())
    }

    /// Consumes the pending subtag when it satisfies `production`, and reports
    /// the span it occupied. This is the whole of an ABNF `[...]` option and
    /// one step of a `*(...)` repetition.
    fn take_if(&mut self, production: impl Fn(&str) -> bool) -> ReadResult<Option<Span>> {
        let Some((span, text)) = self.peek()? else {
            return Ok(None);
        };
        // Every predicate here inspects at most eight bytes after a length
        // check. The unbounded private-use predicate uses Control::all instead.
        self.control.checkpoint(1)?;
        if !production(text) {
            return Ok(None);
        }
        self.bump()?;
        Ok(Some(span))
    }

    /// `true` when the pending subtag satisfies `production`, without
    /// consuming anything.
    fn peek_is(&self, production: impl Fn(&str) -> bool) -> ReadResult<bool> {
        self.control.checkpoint(1)?;
        Ok(self.peek()?.is_some_and(|(_, text)| production(text)))
    }
}

/// Refuses a tag with subtags the production never reached.
fn require_exhausted(cursor: &Cursor<'_, '_>) -> ReadResult<()> {
    if cursor.peek()?.is_some() {
        return Err(LanguageTagError::UnconsumedSubtag.into());
    }
    Ok(())
}

/// `language = 2*3ALPHA ["-" extlang] / 4ALPHA / 5*8ALPHA`
///
/// Returns the primary language span and the `extlang` run, if any. The three
/// alternatives collapse to "2..=8 ASCII letters" for the primary subtag; what
/// distinguishes them is that only the `2*3ALPHA` one admits a following
/// `extlang`, which is why the length is re-tested before recursing.
fn take_language(cursor: &mut Cursor<'_, '_>) -> ReadResult<(Span, Option<Span>)> {
    let Some(span) = cursor.take_if(is_language)? else {
        return Err(LanguageTagError::LanguageProductionUnmatched.into());
    };
    if span.len() > 3 {
        // The `4ALPHA` and `5*8ALPHA` alternatives have no `["-" extlang]`.
        return Ok((span, None));
    }
    let extlang = take_extlang(cursor)?;
    Ok((span, extlang))
}

/// `extlang = 3ALPHA *2("-" 3ALPHA)`
fn take_extlang(cursor: &mut Cursor<'_, '_>) -> ReadResult<Option<Span>> {
    let Some(first) = cursor.take_if(is_extlang_subtag)? else {
        return Ok(None);
    };
    let mut run = first;
    for _ in 0..EXTLANG_REPEAT_LIMIT {
        match cursor.take_if(is_extlang_subtag)? {
            Some(repeat) => run.end = repeat.end,
            None => return Ok(Some(run)),
        }
    }
    // The repetition is spent. A further 3-letter subtag can satisfy no later
    // production — `script` is 4ALPHA, `region` is 2ALPHA or 3DIGIT, `variant`
    // is 5*8alphanum or DIGIT 3alphanum, `singleton` and the `privateuse`
    // marker are one character — so it is unambiguously one `extlang` too
    // many, and saying so beats a generic leftover-subtag complaint. Anything
    // that is *not* 3 letters still falls through to the sections below, so
    // `zh-cmn-yue-nan-Hant-CN` is unaffected.
    if cursor.peek_is(is_extlang_subtag)? {
        return Err(LanguageTagError::ExtlangRepetitionExceeded.into());
    }
    Ok(Some(run))
}

/// `*("-" variant)`
fn take_variants(cursor: &mut Cursor<'_, '_>) -> ReadResult<Option<Span>> {
    let mut run: Option<Span> = None;
    while let Some(variant) = cursor.take_if(is_variant)? {
        run = Some(extend(run, variant));
    }
    Ok(run)
}

/// `*("-" extension)`, where `extension = singleton 1*("-" (2*8alphanum))`
///
/// The `1*` is the only thing that can fail: a one-character alphanumeric
/// subtag is never an extension subtag, so it ends the inner repetition and is
/// re-offered to the outer one as the next singleton.
fn take_extensions(cursor: &mut Cursor<'_, '_>) -> ReadResult<Option<Span>> {
    let mut run: Option<Span> = None;
    while let Some(singleton) = cursor.take_if(is_singleton)? {
        let mut extension = singleton;
        let mut subtags = 0usize;
        while let Some(subtag) = cursor.take_if(is_extension_subtag)? {
            extension.end = subtag.end;
            subtags += 1;
        }
        if subtags == 0 {
            return Err(LanguageTagError::SingletonWithoutSubtag.into());
        }
        run = Some(extend(run, extension));
    }
    Ok(run)
}

/// `privateuse = "x" 1*("-" (1*8alphanum))`
///
/// Used twice, because the ABNF uses it twice: as the whole `Language-Tag` and
/// as the trailing option of `langtag`.
///
/// This is the only production `profile` reaches: the `1*8alphanum` bound on
/// its subtags is the single thing
/// [`Profile::Rfc5646PrivateUseRelaxed`] widens.
fn take_private_use(cursor: &mut Cursor<'_, '_>, profile: Profile) -> ReadResult<Option<Span>> {
    let Some(marker) = cursor.take_if(is_private_use_marker)? else {
        return Ok(None);
    };
    let mut run = marker;
    let mut subtags = 0usize;
    while let Some((subtag, text)) = cursor.peek()? {
        let ceiling = if matches!(profile, Profile::Rfc5646) {
            SUBTAG_CEILING
        } else {
            usize::MAX
        };
        if !(1..=ceiling).contains(&text.len())
            || !cursor
                .control
                .all(text, |byte| byte.is_ascii_alphanumeric())?
        {
            break;
        }
        cursor.bump()?;
        run.end = subtag.end;
        subtags += 1;
    }
    if subtags == 0 {
        return Err(LanguageTagError::PrivateUseWithoutSubtag.into());
    }
    Ok(Some(run))
}

/// Grows a hyphen-joined run to cover one more section.
fn extend(run: Option<Span>, next: Span) -> Span {
    Span {
        start: run.map_or(next.start, |run| run.start),
        end: next.end,
    }
}

/// `ALPHA` over a whole subtag. Vacuously true for the empty string, which
/// [`check_subtag_envelope`] has already excluded.
fn all_alpha(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_alphabetic())
}

/// `DIGIT` over a whole subtag.
fn all_digit(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_digit())
}

/// `alphanum` (RFC 5646's `ALPHA / DIGIT`) over a whole subtag.
fn all_alphanum(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// The primary subtag of `language = 2*3ALPHA ... / 4ALPHA / 5*8ALPHA`: the
/// union of the three alternatives' first subtags is 2..=8 letters.
fn is_language(text: &str) -> bool {
    (2..=SUBTAG_CEILING).contains(&text.len()) && all_alpha(text)
}

/// One `3ALPHA` subtag of `extlang`.
fn is_extlang_subtag(text: &str) -> bool {
    text.len() == 3 && all_alpha(text)
}

/// `script = 4ALPHA`
fn is_script(text: &str) -> bool {
    text.len() == 4 && all_alpha(text)
}

/// `region = 2ALPHA / 3DIGIT`
fn is_region(text: &str) -> bool {
    (text.len() == 2 && all_alpha(text)) || (text.len() == 3 && all_digit(text))
}

/// `variant = 5*8alphanum / (DIGIT 3alphanum)`
///
/// The two alternatives do not overlap: the second is exactly four characters,
/// the first at least five.
fn is_variant(text: &str) -> bool {
    match text.len() {
        4 => text.starts_with(|first: char| first.is_ascii_digit()) && all_alphanum(text),
        5..=SUBTAG_CEILING => all_alphanum(text),
        _ => false,
    }
}

/// `singleton = DIGIT / %x41-57 / %x59-5A / %x61-77 / %x79-7A`
///
/// That is one alphanumeric character with `x` and `X` carved out, the RFC
/// having reserved them for `privateuse`.
fn is_singleton(text: &str) -> bool {
    text.len() == 1 && all_alphanum(text) && !is_private_use_marker(text)
}

/// One `2*8alphanum` subtag of `extension`.
fn is_extension_subtag(text: &str) -> bool {
    (2..=SUBTAG_CEILING).contains(&text.len()) && all_alphanum(text)
}

/// The `"x"` literal that opens `privateuse`. ABNF literals are
/// case-insensitive (RFC 5234 §2.3), so `X` opens it too.
fn is_private_use_marker(text: &str) -> bool {
    text.eq_ignore_ascii_case("x")
}

#[cfg(test)]
mod tests {
    use super::{
        Extension, GRANDFATHERED, LanguageTagBuf, LanguageTagError, Profile, TagForm,
        canonical_case, canonical_case_with, identity_fold, is_identity_folded, is_well_formed,
        is_well_formed_with, parse, parse_langtag, parse_with,
    };

    /// Equality agrees with `Ord`, `Hash` and `Borrow<str>`, so a tag read by
    /// `parse` and the same string read by `parse_langtag` are one collection
    /// key even where the two productions decompose it differently
    /// (`art-lojban` is grandfathered and also a `langtag`), while an
    /// ordinary tag keeps its decomposition.
    #[test]
    fn equality_follows_the_tag_string_across_productions() {
        use std::collections::{BTreeSet, HashSet};
        let grandfathered = parse("art-lojban").expect("grandfathered");
        let langtag = parse_langtag("art-lojban").expect("langtag");
        assert_eq!(grandfathered.form(), TagForm::Grandfathered);
        assert_eq!(langtag.form(), TagForm::Langtag);
        assert_eq!(grandfathered, langtag);
        assert_eq!(grandfathered.cmp(&langtag), core::cmp::Ordering::Equal);
        assert_eq!(grandfathered.to_owned_tag(), langtag.to_owned_tag(),);
        let mut hashed = HashSet::with_hasher(purrdf_hash::fixed::FixedState::new());
        hashed.extend([grandfathered, langtag]);
        let ordered: BTreeSet<_> = [grandfathered, langtag].into_iter().collect();
        assert_eq!((hashed.len(), ordered.len()), (1, 1));

        let ordinary = parse("en-US").expect("ordinary");
        assert_eq!(ordinary, parse_langtag("en-US").expect("ordinary langtag"));
        assert_eq!(ordinary.region(), Some("US"));
        assert_ne!(ordinary, parse("en-GB").expect("neighbour"));
    }

    /// The identity fold agrees with Unicode lowercasing on every well-formed
    /// tag, is idempotent, and is what `is_identity_folded` tests.
    #[test]
    fn the_identity_fold_is_unicode_lowercase_on_well_formed_tags() {
        for tag in [
            "en",
            "EN-us",
            "zh-Hant-TW",
            "sgn-BE-FR",
            "de-CH-x-Phonebk",
            "i-KLINGON",
            "en-US-u-CA-gregory",
            "x-Whatever",
        ] {
            assert!(is_well_formed(tag), "{tag}");
            let folded = identity_fold(tag);
            assert_eq!(folded, tag.to_lowercase(), "{tag}");
            assert_eq!(identity_fold(&folded), folded, "{tag}");
            assert!(is_identity_folded(&folded), "{tag}");
            assert_eq!(is_identity_folded(tag), folded == tag, "{tag}");
        }
        assert_eq!(identity_fold(""), "");
        assert!(is_identity_folded(""));
    }

    #[test]
    fn langtag_sections_are_reported_as_slices_of_the_input() {
        let tag = parse("zh-cmn-Hans-CN-1901-u-islamcal-x-priv").expect("well-formed");
        assert_eq!(tag.form(), TagForm::Langtag);
        assert_eq!(tag.as_str(), "zh-cmn-Hans-CN-1901-u-islamcal-x-priv");
        assert_eq!(tag.primary_language(), Some("zh"));
        assert_eq!(tag.extended_language(), Some("cmn"));
        assert_eq!(tag.script(), Some("Hans"));
        assert_eq!(tag.region(), Some("CN"));
        assert_eq!(tag.variants().collect::<Vec<_>>(), ["1901"]);
        assert_eq!(tag.extensions(), Some("u-islamcal"));
        assert_eq!(tag.private_use(), Some("x-priv"));
    }

    #[test]
    fn absent_sections_are_none() {
        let tag = parse("de").expect("well-formed");
        assert_eq!(tag.primary_language(), Some("de"));
        assert_eq!(tag.extended_language(), None);
        assert_eq!(tag.script(), None);
        assert_eq!(tag.region(), None);
        assert_eq!(tag.variants().count(), 0);
        assert_eq!(tag.extensions(), None);
        assert_eq!(tag.private_use(), None);
    }

    #[test]
    fn repeated_sections_join_with_their_hyphens() {
        let tag = parse("sl-rozaj-biske-1994").expect("well-formed");
        assert_eq!(
            tag.variants().collect::<Vec<_>>(),
            ["rozaj", "biske", "1994"]
        );
        let extensions = parse("en-a-myext-b-another").expect("well-formed");
        assert_eq!(extensions.extensions(), Some("a-myext-b-another"));
    }

    #[test]
    fn whole_tag_forms_have_no_decomposable_sections() {
        let private_use = parse("x-whatever").expect("well-formed");
        assert_eq!(private_use.form(), TagForm::PrivateUse);
        assert_eq!(private_use.primary_language(), None);
        assert_eq!(private_use.private_use(), Some("x-whatever"));

        let grandfathered = parse("i-enochian").expect("well-formed");
        assert_eq!(grandfathered.form(), TagForm::Grandfathered);
        assert_eq!(grandfathered.primary_language(), None);
        assert_eq!(grandfathered.private_use(), None);
    }

    #[test]
    fn grandfathered_list_is_the_closed_set_of_twenty_six() {
        assert_eq!(GRANDFATHERED.len(), 26);
        for (index, tag) in GRANDFATHERED.iter().enumerate() {
            assert!(
                !GRANDFATHERED[..index].contains(tag),
                "{tag:?} appears twice"
            );
            assert_eq!(
                parse(tag).expect("grandfathered").form(),
                TagForm::Grandfathered
            );
        }
    }

    #[test]
    fn every_error_variant_is_reachable_with_an_accepted_neighbour() {
        // (refused input, the error it must name, a neighbour that must accept)
        let cases: &[(&str, LanguageTagError, &str)] = &[
            ("en--US", LanguageTagError::SubtagLengthZero, "en-US"),
            (
                "abcdefghi",
                LanguageTagError::SubtagLengthOverEight,
                "abcdefgh",
            ),
            ("e", LanguageTagError::LanguageProductionUnmatched, "en"),
            (
                "zh-cmn-yue-nan-hak",
                LanguageTagError::ExtlangRepetitionExceeded,
                "zh-cmn-yue-nan",
            ),
            ("en-a", LanguageTagError::SingletonWithoutSubtag, "en-a-bb"),
            ("en-x", LanguageTagError::PrivateUseWithoutSubtag, "en-x-a"),
            ("de-419-DE", LanguageTagError::UnconsumedSubtag, "de-DE"),
        ];
        for (refused, expected, accepted) in cases {
            assert_eq!(parse(refused), Err(*expected), "{refused:?}");
            assert!(is_well_formed(accepted), "{accepted:?} must stay accepted");
        }
    }

    #[test]
    fn the_extlang_bound_refuses_only_a_fourth_extlang() {
        // `extlang = 3ALPHA *2("-" 3ALPHA)`: one subtag plus at most two more.
        assert!(is_well_formed("zh-cmn"));
        assert!(is_well_formed("zh-cmn-yue"));
        assert!(is_well_formed("zh-cmn-yue-nan"));
        assert_eq!(
            parse("zh-cmn-yue-nan-hak"),
            Err(LanguageTagError::ExtlangRepetitionExceeded)
        );
        // A spent repetition must not poison the sections that follow it.
        assert!(is_well_formed("zh-cmn-yue-nan-Hant"));
        assert!(is_well_formed("zh-cmn-yue-nan-Hant-CN"));
        assert!(is_well_formed("zh-cmn-yue-nan-CN"));
        assert!(is_well_formed("zh-cmn-yue-nan-x-priv"));
        // `extlang` only follows the `2*3ALPHA` alternative of `language`.
        // `mnop` steps the `4ALPHA` reserved-language bound and `Efgh` the
        // `script = 4ALPHA` one, so the second subtag can only be a script;
        // `jkl` is the `3ALPHA` extlang shape the 4ALPHA branch cannot admit.
        assert!(is_well_formed("mnop-Efgh"));
        assert_eq!(
            parse("mnop-jkl"),
            Err(LanguageTagError::UnconsumedSubtag),
            "a 4ALPHA primary language admits no extlang"
        );
    }

    #[test]
    fn diagnostic_codes_are_stable_and_distinct() {
        let codes = [
            LanguageTagError::SubtagLengthZero,
            LanguageTagError::SubtagLengthOverEight,
            LanguageTagError::LanguageProductionUnmatched,
            LanguageTagError::ExtlangRepetitionExceeded,
            LanguageTagError::SingletonWithoutSubtag,
            LanguageTagError::PrivateUseWithoutSubtag,
            LanguageTagError::UnconsumedSubtag,
            LanguageTagError::TerminalPrimaryNotAlpha,
            LanguageTagError::TerminalSubtagNotAlphanum,
        ]
        .map(LanguageTagError::diagnostic_code);
        assert_eq!(codes[0], "langtag-subtag-length-zero");
        assert_eq!(codes[6], "langtag-unconsumed-subtag");
        assert_eq!(codes[8], "langtag-terminal-subtag-not-alphanum");
        for (index, code) in codes.iter().enumerate() {
            assert!(code.starts_with("langtag-"), "{code:?}");
            assert!(!codes[..index].contains(code), "{code:?} appears twice");
        }
    }

    #[test]
    fn well_formedness_ignores_registry_validity() {
        // §2.2.9 puts a duplicate singleton on the invalid-but-well-formed side.
        assert!(is_well_formed("ar-a-aaa-b-bbb-a-ccc"));
        // Unregistered subtags of the right shape are likewise well-formed.
        assert!(is_well_formed("qq-Zzzz-QQ"));
    }

    #[test]
    fn case_is_insignificant() {
        for tag in ["en-US", "EN-us", "eN-Us", "ZH-HANT", "X-FOO", "I-ENOCHIAN"] {
            assert!(is_well_formed(tag), "{tag:?}");
        }
    }

    #[test]
    fn the_profile_free_entry_points_are_exactly_rfc5646() {
        // The frozen differential table asserts `is_well_formed`, so the
        // default profile must never drift away from the unparameterized pair.
        assert_eq!(Profile::default(), Profile::Rfc5646);
        for tag in [
            "en",
            "x-purrdf-english",
            "x-purrdf-afrikaans",
            "abcdefghi",
            "de-CH-x-phonebk",
            "",
        ] {
            assert_eq!(
                parse(tag),
                parse_with(tag, Profile::Rfc5646),
                "{tag:?} must agree"
            );
            assert_eq!(
                is_well_formed(tag),
                is_well_formed_with(tag, Profile::Rfc5646),
                "{tag:?} must agree"
            );
        }
    }

    #[test]
    fn the_relaxed_profile_widens_private_use_subtags_and_only_those() {
        // What it widens: a `privateuse` subtag past the eight-character
        // ceiling, in both the whole-tag and the trailing-section position.
        for widened in [
            "x-purrdf-afrikaans",
            "x-purrdf-norwegiannynorsk",
            "de-CH-x-norwegiannynorsk",
            "en-x-abcdefghi",
        ] {
            assert_eq!(
                parse(widened),
                Err(LanguageTagError::SubtagLengthOverEight),
                "{widened:?} is over the RFC 5646 ceiling"
            );
            assert!(
                is_well_formed_with(widened, Profile::Rfc5646PrivateUseRelaxed),
                "{widened:?} must be accepted by the relaxed profile"
            );
        }

        // What it does NOT widen. Each of these is refused by BOTH profiles,
        // and is paired with a neighbour the relaxed profile must still take,
        // so a future "relax a bit more" cannot pass unnoticed.
        let unchanged: &[(&str, LanguageTagError, &str)] = &[
            // An over-long subtag BEFORE the marker is not a private-use one.
            (
                "abcdefghi-x-a",
                LanguageTagError::SubtagLengthOverEight,
                "abcdefgh-x-a",
            ),
            (
                "en-abcdefghi-x-a",
                LanguageTagError::SubtagLengthOverEight,
                "en-abcdefgh-x-a",
            ),
            // Non-alphanumerics stay out of the private-use section too.
            (
                "x-purrdf-afri!",
                LanguageTagError::UnconsumedSubtag,
                "x-purrdf-afri",
            ),
            // Every other production keeps its exact §2.1 shape.
            ("de-419-DE", LanguageTagError::UnconsumedSubtag, "de-DE"),
            ("e", LanguageTagError::LanguageProductionUnmatched, "en"),
            ("en--US", LanguageTagError::SubtagLengthZero, "en-US"),
            ("en-x", LanguageTagError::PrivateUseWithoutSubtag, "en-x-a"),
            ("x", LanguageTagError::PrivateUseWithoutSubtag, "x-a"),
        ];
        for (refused, expected, accepted) in unchanged {
            assert_eq!(parse(refused), Err(*expected), "{refused:?} under RFC 5646");
            assert_eq!(
                parse_with(refused, Profile::Rfc5646PrivateUseRelaxed),
                Err(*expected),
                "{refused:?} must stay refused under the relaxed profile"
            );
            assert!(
                is_well_formed_with(accepted, Profile::Rfc5646PrivateUseRelaxed),
                "{accepted:?} must stay accepted under the relaxed profile"
            );
        }
    }

    #[test]
    fn the_relaxed_profile_still_decomposes_into_the_same_sections() {
        let tag = parse_with(
            "de-CH-x-norwegiannynorsk",
            Profile::Rfc5646PrivateUseRelaxed,
        )
        .expect("relaxed profile accepts an over-long private-use subtag");
        assert_eq!(tag.form(), TagForm::Langtag);
        assert_eq!(tag.primary_language(), Some("de"));
        assert_eq!(tag.region(), Some("CH"));
        assert_eq!(tag.private_use(), Some("x-norwegiannynorsk"));

        let whole = parse_with("x-purrdf-afrikaans", Profile::Rfc5646PrivateUseRelaxed)
            .expect("whole-tag private use");
        assert_eq!(whole.form(), TagForm::PrivateUse);
        assert_eq!(whole.private_use(), Some("x-purrdf-afrikaans"));
    }

    /// The terminal profile's whole contract, both halves. The accept column is
    /// not decoration: this profile exists BECAUSE tags that are not well-formed
    /// RFC 5646 are lawful in a Turtle document, so a regression that quietly
    /// tightened it would look exactly like correct strictness.
    #[test]
    fn the_terminal_profile_accepts_the_langtag_terminal_and_refuses_the_rest() {
        // `LANGTAG ::= '@' [a-zA-Z]+ ('-' [a-zA-Z0-9]+)*`, minus the `@`.
        for accepted in [
            // Ordinary tags, well-formed under every profile.
            "en",
            "en-US",
            "zh-Hans-CN",
            "i-enochian",
            "de-CH-x-phonebk",
            // Not well-formed RFC 5646, but lawful terminals — and both are
            // carried by approved W3C ShEx vectors read as `text/turtle`.
            // `jura` and `fbcl` are four ALPHA, and `variant` admits four
            // characters only when the first is a DIGIT.
            "en-fr-jura",
            "fr-be-fbcl",
            // Private-use families this workspace and a downstream project
            // publish. The last two are over the §2.1 eight-character
            // private-use cap, which is why the strict profile cannot be the
            // ingestion contract.
            "x-purrdf-english",
            "x-purrdf-afrikaans",
            "x-purrdf-norwegiannynorsk",
            "x-gmeow-english",
            "x-gmeow-chinese-latn",
            "x-gmeow-norwegiannynorsk",
            // No length cap applies at any position under this profile.
            "abcdefghijklmnop",
            "en-abcdefghijklmnop",
        ] {
            assert!(
                is_well_formed_with(accepted, Profile::ConcreteSyntaxLangtag),
                "{accepted:?} is a lawful `LANGTAG` terminal and must be accepted"
            );
        }

        // (refused input, the error it must name, a neighbour that must accept)
        let refused: &[(&str, LanguageTagError, &str)] = &[
            ("", LanguageTagError::SubtagLengthZero, "en"),
            ("-", LanguageTagError::SubtagLengthZero, "en"),
            ("en-", LanguageTagError::SubtagLengthZero, "en"),
            ("-en", LanguageTagError::SubtagLengthZero, "en"),
            ("en--US", LanguageTagError::SubtagLengthZero, "en-US"),
            ("1", LanguageTagError::TerminalPrimaryNotAlpha, "en"),
            ("9-9", LanguageTagError::TerminalPrimaryNotAlpha, "en-9"),
            (
                "123-456",
                LanguageTagError::TerminalPrimaryNotAlpha,
                "abc-456",
            ),
            (
                "en-ü",
                LanguageTagError::TerminalSubtagNotAlphanum,
                "en-u-uu",
            ),
            (
                "en-a!",
                LanguageTagError::TerminalSubtagNotAlphanum,
                "en-a-bb",
            ),
        ];
        for (input, expected, neighbour) in refused {
            assert_eq!(
                parse_with(input, Profile::ConcreteSyntaxLangtag),
                Err(*expected),
                "{input:?} must refuse"
            );
            assert!(
                is_well_formed_with(neighbour, Profile::ConcreteSyntaxLangtag),
                "{neighbour:?} must stay accepted"
            );
        }
    }

    /// The profiles are totally ordered by acceptance, and widening never costs
    /// a caller the decomposition the narrower profile gave it.
    #[test]
    fn the_terminal_profile_is_a_superset_that_preserves_decomposition() {
        for tag in [
            "en",
            "en-US",
            "zh-cmn-Hans-CN-1901-u-islamcal-x-priv",
            "i-enochian",
            "x-whatever",
            "x-purrdf-afrikaans",
            "ar-a-aaa-b-bbb-a-ccc",
        ] {
            // Whatever the relaxed profile accepts, the terminal accepts, and
            // parses to the very same record.
            let relaxed = parse_with(tag, Profile::Rfc5646PrivateUseRelaxed)
                .expect("accepted by the relaxed profile");
            assert_eq!(
                parse_with(tag, Profile::ConcreteSyntaxLangtag),
                Ok(relaxed),
                "{tag:?} must keep its RFC 5646 decomposition under the terminal"
            );
            assert_ne!(
                relaxed.form(),
                TagForm::ConcreteSyntaxOnly,
                "{tag:?} has an RFC 5646 reading"
            );
        }

        // A tag with no RFC 5646 reading comes back with no sections, because
        // the terminal names none.
        let terminal_only = parse_with("en-fr-jura", Profile::ConcreteSyntaxLangtag)
            .expect("a lawful `LANGTAG` terminal");
        assert_eq!(terminal_only.form(), TagForm::ConcreteSyntaxOnly);
        assert_eq!(terminal_only.as_str(), "en-fr-jura");
        assert_eq!(terminal_only.primary_language(), None);
        assert_eq!(terminal_only.script(), None);
        assert_eq!(terminal_only.region(), None);
        assert_eq!(terminal_only.variants().count(), 0);
        assert_eq!(terminal_only.extensions(), None);
        assert_eq!(terminal_only.private_use(), None);
        assert_eq!(
            parse(terminal_only.as_str()),
            Err(LanguageTagError::UnconsumedSubtag),
            "…and RFC 5646 still refuses it, which is the whole point"
        );
    }

    /// §2.1.1's three conventions, each with a neighbour that must come back
    /// byte-identical. Normalization rewrites strings, so "it changed nothing"
    /// is as much a claim to prove as "it changed this".
    #[test]
    fn canonical_case_applies_the_section_2_1_1_conventions() {
        // (input, canonical spelling)
        let rewritten: &[(&str, &str)] = &[
            // region: two characters, uppercase.
            ("de-de", "de-DE"),
            ("EN-us", "en-US"),
            ("sr-latn-rs", "sr-Latn-RS"),
            // script: four characters, title case.
            ("zh-hant", "zh-Hant"),
            ("ZH-HANS-CN", "zh-Hans-CN"),
            // language: always lowercase, whatever its length.
            ("DE", "de"),
            ("ABCDEFGH", "abcdefgh"),
            // variants and extensions: lowercase, and a four-character variant
            // is not a script even though it is four characters.
            ("SL-ROZAJ-BISKE-1994", "sl-rozaj-biske-1994"),
            ("HY-LATN-IT-AREVELA", "hy-Latn-IT-arevela"),
            ("DE-DE-U-CO-PHONEBK", "de-DE-u-co-phonebk"),
            ("EN-US-U-ISLAMCAL", "en-US-u-islamcal"),
            // a three-digit region stays as written; digits have no case.
            ("ES-419", "es-419"),
        ];
        for (input, canonical) in rewritten {
            assert_eq!(
                canonical_case(input).as_deref(),
                Ok(*canonical),
                "{input:?}"
            );
            assert!(!parse(input).expect("well-formed").is_canonical_case());
        }

        // Already canonical: the rewrite must be the identity on these.
        for unchanged in [
            "en",
            "en-US",
            "zh-Hans-CN",
            "de-CH-x-phonebk",
            "i-enochian",
            "es-419",
            "sl-rozaj-biske-1994",
            "zh-cmn-Hans-CN-1901-u-islamcal-x-priv",
        ] {
            assert_eq!(
                canonical_case(unchanged).as_deref(),
                Ok(unchanged),
                "{unchanged:?} is already canonical"
            );
            assert!(
                parse(unchanged).expect("well-formed").is_canonical_case(),
                "{unchanged:?}"
            );
        }
    }

    /// Grandfathered tags are canonical by *registration*, so the rewrite looks
    /// them up rather than deriving them.
    #[test]
    fn canonical_case_restores_the_registered_grandfathered_spelling() {
        for (input, registered) in [
            ("I-ENOCHIAN", "i-enochian"),
            ("i-enochian", "i-enochian"),
            ("en-gb-oed", "en-GB-oed"),
            ("EN-GB-OED", "en-GB-oed"),
            ("SGN-be-fr", "sgn-BE-FR"),
            ("ART-LOJBAN", "art-lojban"),
            ("ZH-MIN-NAN", "zh-min-nan"),
        ] {
            assert_eq!(
                canonical_case(input).as_deref(),
                Ok(registered),
                "{input:?}"
            );
        }
        // Every registered spelling is its own canonical form, which is what
        // makes the lookup a fixed point rather than a second convention.
        for tag in GRANDFATHERED {
            assert_eq!(canonical_case(tag).as_deref(), Ok(tag), "{tag:?}");
            assert!(parse(tag).expect("grandfathered").is_canonical_case());
        }
    }

    /// The private-use space has no title-case rule at any subtag length, and
    /// the families below are published downstream in volume. A normalizer that
    /// "helpfully" title-cased a four-character private-use subtag would mangle
    /// every one of them while every other test stayed green.
    #[test]
    fn canonical_case_lowercases_private_use_and_title_cases_nothing_in_it() {
        for unchanged in [
            "x-gmeow-english",
            "x-gmeow-chinese-latn",
            "x-purrdf-english",
            "de-CH-x-phonebk",
            "en-x-ab",
            "en-x-abcd",
            "x-ab-cd",
        ] {
            assert_eq!(
                canonical_case(unchanged).as_deref(),
                Ok(unchanged),
                "{unchanged:?} must survive normalization byte-identical"
            );
        }
        // Mixed case inside the private-use space folds down, and only down.
        for (input, canonical) in [
            ("X-GMEOW-CHINESE-LATN", "x-gmeow-chinese-latn"),
            ("az-Arab-x-AZE-derbend", "az-Arab-x-aze-derbend"),
            ("DE-ch-X-PhoneBk", "de-CH-x-phonebk"),
        ] {
            assert_eq!(canonical_case(input).as_deref(), Ok(canonical), "{input:?}");
        }
        // The over-long families need the profile that admits them; §2.1.1 then
        // leaves them exactly as written, sixteen-character subtag and all.
        for over_ceiling in [
            "x-gmeow-norwegiannynorsk",
            "x-gmeow-westernfrisian",
            "x-purrdf-afrikaans",
            "x-purrdf-norwegiannynorsk",
        ] {
            assert_eq!(
                canonical_case_with(over_ceiling, Profile::Rfc5646PrivateUseRelaxed).as_deref(),
                Ok(over_ceiling),
                "{over_ceiling:?} must survive normalization byte-identical"
            );
        }
    }

    /// Normalization is a rewrite of an *accepted* tag: it never invents a
    /// canonical form for something the grammar refused, and never changes what
    /// the grammar accepts.
    #[test]
    fn canonical_case_refuses_exactly_what_the_grammar_refuses() {
        // (refused input, the error it must name, a neighbour that must
        // normalize)
        let cases: &[(&str, LanguageTagError, &str)] = &[
            ("", LanguageTagError::SubtagLengthZero, "en"),
            ("en--US", LanguageTagError::SubtagLengthZero, "en-US"),
            ("e", LanguageTagError::LanguageProductionUnmatched, "en"),
            ("de-419-DE", LanguageTagError::UnconsumedSubtag, "de-DE"),
            ("en-x", LanguageTagError::PrivateUseWithoutSubtag, "en-x-a"),
            (
                "x-purrdf-afrikaans",
                LanguageTagError::SubtagLengthOverEight,
                "x-purrdf-english",
            ),
        ];
        for (refused, expected, accepted) in cases {
            assert_eq!(canonical_case(refused), Err(*expected), "{refused:?}");
            assert!(canonical_case(accepted).is_ok(), "{accepted:?}");
        }
    }

    /// Idempotent, and a fixed point of the grammar: the canonical spelling is
    /// accepted by the same profile and decomposes into the same sections,
    /// because case is insignificant to every production.
    #[test]
    fn canonical_case_is_idempotent_and_stays_well_formed() {
        for tag in [
            "DE-de",
            "ZH-HANT",
            "en-us",
            "SL-IT-NEDIS",
            "zh-CMN-hans-CN",
            "AR-a-aaa-b-bbb-a-ccc",
            "X-WHATEVER",
            "I-ENOCHIAN",
        ] {
            let once = canonical_case(tag).expect("well-formed");
            let twice = canonical_case(&once).expect("canonical form stays well-formed");
            assert_eq!(once, twice, "{tag:?} must reach a fixed point");
            assert!(parse(&once).expect("well-formed").is_canonical_case());
            let original = parse(tag).expect("well-formed");
            let normalized = parse(&once).expect("well-formed");
            assert_eq!(original.form(), normalized.form(), "{tag:?}");
            assert_eq!(
                original.primary_language().map(str::to_ascii_lowercase),
                normalized.primary_language().map(str::to_ascii_lowercase),
                "{tag:?} must keep its decomposition"
            );
        }
    }

    #[test]
    fn extensions_group_under_their_singletons() {
        let tag = parse("en-US-u-islamcal-a-myext-t-en").expect("well-formed");
        let grouped = tag
            .extensions_by_singleton()
            .map(|extension| (extension.singleton(), extension.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            grouped,
            [('u', "u-islamcal"), ('a', "a-myext"), ('t', "t-en")]
        );
        assert_eq!(
            tag.extension('u')
                .map(|extension| extension.subtags().collect::<Vec<_>>()),
            Some(vec!["islamcal"])
        );
        assert_eq!(tag.extension('z'), None);

        // Multi-subtag extensions, and the singleton lookup that finds them.
        let multi = parse("de-DE-u-co-phonebk-nu-latn").expect("well-formed");
        let unicode = multi.extension('u').expect("a `u` extension");
        assert_eq!(unicode.as_str(), "u-co-phonebk-nu-latn");
        assert_eq!(
            unicode.subtags().collect::<Vec<_>>(),
            ["co", "phonebk", "nu", "latn"]
        );
        // `singleton` is an ABNF character range over both cases.
        assert_eq!(multi.extension('U'), Some(unicode));

        // No extensions at all is an empty iterator, not a one-item one.
        assert_eq!(
            parse("en-US")
                .expect("well-formed")
                .extensions_by_singleton()
                .count(),
            0
        );
        assert_eq!(
            parse("x-whatever")
                .expect("well-formed")
                .extensions_by_singleton()
                .count(),
            0
        );

        // §2.2.9 admits a repeated singleton, so the grouping must report it
        // rather than silently fold the two together.
        let duplicated = parse("ar-a-aaa-b-bbb-a-ccc").expect("well-formed");
        assert_eq!(
            duplicated
                .extensions_by_singleton()
                .map(Extension::as_str)
                .collect::<Vec<_>>(),
            ["a-aaa", "b-bbb", "a-ccc"]
        );
        assert_eq!(
            duplicated.extension('a').map(Extension::as_str),
            Some("a-aaa"),
            "the lookup reports the first, and says so"
        );
    }

    #[test]
    fn private_use_subtags_are_reported_one_by_one() {
        let trailing = parse("de-CH-x-phonebk").expect("well-formed");
        assert_eq!(trailing.private_use(), Some("x-phonebk"));
        assert_eq!(
            trailing.private_use_subtags().collect::<Vec<_>>(),
            ["phonebk"]
        );

        let whole = parse("x-gmeow-chinese-latn").expect("well-formed");
        assert_eq!(
            whole.private_use_subtags().collect::<Vec<_>>(),
            ["gmeow", "chinese", "latn"]
        );

        let relaxed = parse_with(
            "x-gmeow-norwegiannynorsk",
            Profile::Rfc5646PrivateUseRelaxed,
        )
        .expect("the relaxed profile admits the long subtag");
        assert_eq!(
            relaxed.private_use_subtags().collect::<Vec<_>>(),
            ["gmeow", "norwegiannynorsk"]
        );

        // The marker is never yielded, and a tag without the section yields
        // nothing rather than an empty subtag.
        assert_eq!(
            parse("en-US")
                .expect("well-formed")
                .private_use_subtags()
                .count(),
            0
        );
        assert_eq!(
            parse("en-a-bb")
                .expect("well-formed")
                .private_use_subtags()
                .count(),
            0
        );
    }

    #[test]
    fn the_owning_form_carries_the_borrowing_form_and_its_traits() {
        use std::collections::{BTreeMap, HashMap};

        let owned: LanguageTagBuf = "zh-Hans-CN-x-priv".parse().expect("well-formed");
        assert_eq!(owned.as_str(), "zh-Hans-CN-x-priv");
        assert_eq!(owned.form(), TagForm::Langtag);
        assert_eq!(owned.primary_language(), Some("zh"));
        assert_eq!(owned.script(), Some("Hans"));
        assert_eq!(owned.region(), Some("CN"));
        assert_eq!(owned.private_use_subtags().collect::<Vec<_>>(), ["priv"]);
        assert_eq!(owned.to_string(), "zh-Hans-CN-x-priv");
        assert_eq!(AsRef::<str>::as_ref(&owned), "zh-Hans-CN-x-priv");

        // The two forms agree section for section.
        let borrowed = parse("zh-Hans-CN-x-priv").expect("well-formed");
        assert_eq!(owned.as_language_tag(), borrowed);
        assert_eq!(borrowed.to_owned_tag(), owned);
        assert_eq!(LanguageTagBuf::from(borrowed), owned);

        // `Borrow<str>` is what makes a tag usable as a map key probed by a
        // plain string, which is the whole reason the owning form exists.
        let mut hashed = HashMap::with_hasher(purrdf_hash::fixed::FixedState::new());
        hashed.insert(owned.clone(), 1_u8);
        assert_eq!(hashed.get("zh-Hans-CN-x-priv"), Some(&1));
        let mut ordered = BTreeMap::new();
        ordered.insert(owned, 1_u8);
        assert_eq!(ordered.get("zh-Hans-CN-x-priv"), Some(&1));
        let owned = LanguageTagBuf::parse("zh-Hans-CN-x-priv").expect("well-formed");
        assert_eq!(ordered.get(&owned), Some(&1));

        // `Ord` is the string order, so a sort is the spelling's sort.
        let mut tags = ["en-US", "de-DE", "zh-Hant"]
            .map(|tag| LanguageTagBuf::parse(tag).expect("well-formed"))
            .to_vec();
        tags.sort();
        assert_eq!(
            tags.iter().map(LanguageTagBuf::as_str).collect::<Vec<_>>(),
            ["de-DE", "en-US", "zh-Hant"]
        );

        // Normalization on the owning form keeps the decomposition.
        let folded = LanguageTagBuf::parse("ZH-hant-cn").expect("well-formed");
        assert!(!folded.is_canonical_case());
        assert_eq!(folded.canonical_case(), "zh-Hant-CN");
        let canonical = folded.into_canonical_case();
        assert_eq!(canonical.as_str(), "zh-Hant-CN");
        assert_eq!(canonical.script(), Some("Hant"));
        assert_eq!(canonical.region(), Some("CN"));
        assert_eq!(
            canonical,
            LanguageTagBuf::parse("zh-Hant-CN").expect("well-formed"),
            "normalizing must land on the record a fresh parse gives"
        );

        // And it refuses what the borrowing form refuses, by the same error.
        assert_eq!(
            "de-419-DE".parse::<LanguageTagBuf>(),
            Err(LanguageTagError::UnconsumedSubtag)
        );
        assert!("de-DE".parse::<LanguageTagBuf>().is_ok());
        assert_eq!(
            LanguageTagBuf::parse("x-purrdf-afrikaans"),
            Err(LanguageTagError::SubtagLengthOverEight)
        );
        assert!(
            LanguageTagBuf::parse_with("x-purrdf-afrikaans", Profile::Rfc5646PrivateUseRelaxed)
                .is_ok()
        );
    }

    /// Every error renders the same text through both doors, so a consumer that
    /// can only carry a `&'static str` reports the same reason as one that can
    /// format.
    #[test]
    fn the_error_message_is_what_display_renders() {
        for error in [
            LanguageTagError::SubtagLengthZero,
            LanguageTagError::SubtagLengthOverEight,
            LanguageTagError::LanguageProductionUnmatched,
            LanguageTagError::ExtlangRepetitionExceeded,
            LanguageTagError::SingletonWithoutSubtag,
            LanguageTagError::PrivateUseWithoutSubtag,
            LanguageTagError::UnconsumedSubtag,
            LanguageTagError::TerminalPrimaryNotAlpha,
            LanguageTagError::TerminalSubtagNotAlphanum,
        ] {
            assert_eq!(error.to_string(), error.message(), "{error:?}");
            assert!(!error.message().is_empty(), "{error:?}");
        }
    }

    #[test]
    fn non_ascii_and_control_input_is_refused() {
        for tag in ["en-ü", "ünn", "en\u{9}US", "en-US\u{0}"] {
            assert!(!is_well_formed(tag), "{tag:?} must refuse");
        }
        assert!(is_well_formed("en-US"), "the ASCII neighbour still accepts");
    }
}
