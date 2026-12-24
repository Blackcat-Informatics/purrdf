// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed lines, their admission and their one byte encoding.
//!
//! A caller hands the labelling a set of [`Line`]s over [`Term`]s. Admission
//! interns every constant leaf (an IRI or a literal) by its encoding and every
//! blank node by its source identifier, and stores each line as a sequence of
//! [`Tok`]ens in walk order: the structural tags, the annotation count, the
//! interned constants and the blank leaves. Every encoding the definition
//! orders (a masked line, an entry, a canonical line) is a function of those
//! tokens and of what each blank leaf is replaced by, so nothing is ever spelt
//! as text and nothing is parsed back.

use std::cmp::Ordering;

use crate::FastSet;
use crate::hash::{hash_of, table::HashTable};

/// The tag of an IRI leaf.
pub(crate) const TAG_IRI: u8 = 0x01;
/// The tag of a literal leaf.
pub(crate) const TAG_LITERAL: u8 = 0x02;
/// The tag of a triple term.
pub(crate) const TAG_TRIPLE: u8 = 0x03;
/// The tag of a free blank leaf.
pub(crate) const TAG_FREE: u8 = 0x04;
/// The tag of a fixed blank leaf, followed by its eight-byte position.
pub(crate) const TAG_FIXED: u8 = 0x05;
/// The tag of an absent option.
pub(crate) const TAG_ABSENT: u8 = 0x20;
/// The tag of a present option, followed by its value.
pub(crate) const TAG_PRESENT: u8 = 0x21;
/// The tag of the left-to-right base direction.
pub(crate) const TAG_LTR: u8 = 0x30;
/// The tag of the right-to-left base direction.
pub(crate) const TAG_RTL: u8 = 0x31;

/// The base direction of a directional literal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Direction {
    /// Left to right.
    Ltr,
    /// Right to left.
    Rtl,
}

/// A term of a line: one of the four variants of the definition. Absence is
/// always `None`, never an empty byte string.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Term {
    /// An IRI, by its bytes.
    Iri(Box<[u8]>),
    /// A literal with its datatype and its optional language and direction.
    Literal {
        /// The lexical form.
        lexical: Box<[u8]>,
        /// The datatype IRI's bytes.
        datatype: Box<[u8]>,
        /// The language tag, compared as bytes.
        language: Option<Box<[u8]>>,
        /// The base direction.
        direction: Option<Direction>,
    },
    /// A blank node, by its opaque source identifier.
    Blank(Box<[u8]>),
    /// A triple term of three terms, nesting allowed.
    Triple(Box<[Self; 3]>),
}

impl Term {
    /// An IRI term.
    #[must_use]
    pub fn iri(bytes: &[u8]) -> Self {
        Self::Iri(bytes.into())
    }

    /// A blank node term.
    #[must_use]
    pub fn blank(source: &[u8]) -> Self {
        Self::Blank(source.into())
    }

    /// A literal with a datatype and no language or direction.
    #[must_use]
    pub fn typed(lexical: &[u8], datatype: &[u8]) -> Self {
        Self::Literal {
            lexical: lexical.into(),
            datatype: datatype.into(),
            language: None,
            direction: None,
        }
    }

    /// A triple term.
    #[must_use]
    pub fn triple(s: Self, p: Self, o: Self) -> Self {
        Self::Triple(Box::new([s, p, o]))
    }

    /// The code of the term's variant in the `graph` refusal.
    pub(crate) const fn variant(&self) -> GraphTerm {
        match self {
            Self::Iri(_) => GraphTerm::Iri,
            Self::Literal { .. } => GraphTerm::Literal,
            Self::Blank(_) => GraphTerm::Blank,
            Self::Triple(_) => GraphTerm::Triple,
        }
    }
}

/// A line: one of the five kinds. A graph slot of `None` is the default graph.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Line {
    /// One statement.
    Quad {
        /// Subject.
        subject: Term,
        /// Predicate; admits only an IRI.
        predicate: Term,
        /// Object.
        object: Term,
        /// The graph that holds the statement.
        graph: Option<Term>,
    },
    /// A reifier standing for a triple term.
    ReifierBinding {
        /// The reifier.
        reifier: Term,
        /// The triple term; admits only a triple.
        triple: Term,
        /// The graph that holds the binding.
        graph: Option<Term>,
    },
    /// One property of a reifier, with the multiplicity a format carries it.
    Annotation {
        /// The multiplicity, at least one.
        count: u64,
        /// The reifier.
        reifier: Term,
        /// Predicate; admits only an IRI.
        predicate: Term,
        /// Object.
        object: Term,
        /// The graph that holds the annotation.
        graph: Option<Term>,
    },
    /// The named graph of this name is in the dataset and is empty.
    EmptyGraph(Term),
    /// A caller's record: an opaque payload, compared whole and never read,
    /// and an ordered list of terms whose blank leaves are occurrences like
    /// any other. It denotes nothing in RDF: no graph slot, no part in W5.
    Record {
        /// The payload; may be empty.
        payload: Box<[u8]>,
        /// The terms, in order; may be empty.
        terms: Vec<Term>,
    },
}

/// The kind tags of the definition's closed list of lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    /// `quad`.
    Quad = 0x40,
    /// `reifier-binding`.
    ReifierBinding = 0x41,
    /// `annotation`.
    Annotation = 0x42,
    /// `empty-graph`.
    EmptyGraph = 0x43,
    /// `record`.
    Record = 0x44,
}

/// The variant of a term held by an `empty-graph` line and carried by another
/// line, with the blank node's source identifier as the diagnostic field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GraphTerm {
    /// An IRI (code 0).
    Iri,
    /// A literal (code 1).
    Literal,
    /// A blank node (code 2) and its source identifier.
    Blank,
    /// A triple term (code 3).
    Triple,
}

impl GraphTerm {
    /// The variant's code.
    #[must_use]
    pub const fn code(&self) -> u8 {
        match self {
            Self::Iri => 0,
            Self::Literal => 1,
            Self::Blank => 2,
            Self::Triple => 3,
        }
    }
}

/// Why an input is not well formed (`input` refusal reasons, by code).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum InputReason {
    /// A slot holds a variant it does not admit (code 0).
    Slot = 0,
    /// An annotation count is zero (code 1).
    Count = 1,
    /// Two lines agree in every field other than the count (code 2).
    Repeated = 2,
    /// A kind tag outside the closed list (code 3). Typed lines cannot carry
    /// one; the variant completes the closed list for interfaces that receive
    /// a kind as a number.
    Kind = 3,
}

/// The quantity whose value would not fit in 64 bits (`width` refusal).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Quantity {
    /// Blank nodes (code 0).
    Nodes = 0,
    /// Lines (code 1).
    Lines = 1,
    /// Incidences (code 2).
    Incidences = 2,
    /// Occurrences (code 3).
    Occurrences = 3,
    /// The length of a byte string or an encoding (code 4).
    Length = 4,
    /// A count (code 5).
    Count = 5,
    /// A counter of units the engine forms (code 6); the allowance saturates
    /// instead and is never a quantity.
    Units = 6,
}

/// One element of a stored line, in walk order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Tok {
    /// A structural tag byte: the kind, a triple term, an option.
    Tag(u8),
    /// The annotation count.
    Count(u64),
    /// The number of terms of a record. Not the annotation count: W3, which
    /// ignores the count, compares it like any field.
    Len(u64),
    /// An interned constant leaf, by index into the constant table.
    Const(usize),
    /// A blank leaf, by node index.
    Blank(usize),
}

/// What a blank leaf becomes in an encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Leaf {
    /// `free`.
    Free,
    /// `fixed(q)`.
    Fixed(u64),
}

/// An admitted, well-formed set of typed lines.
#[derive(Clone, Debug, Default)]
pub struct LineSet {
    /// The encodings of the distinct constant leaves.
    pub(crate) consts: Vec<Box<[u8]>>,
    /// The source identifiers of the blank nodes, by node index.
    pub(crate) nodes: Vec<Box<[u8]>>,
    /// The lines as tokens.
    pub(crate) lines: Vec<Box<[Tok]>>,
}

impl LineSet {
    /// The number of lines.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Whether the set holds no line.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// The number of blank nodes.
    #[must_use]
    pub fn blank_nodes(&self) -> usize {
        self.nodes.len()
    }

    /// The source identifier of node `node`.
    #[must_use]
    pub fn source(&self, node: usize) -> &[u8] {
        &self.nodes[node]
    }

    /// The blank occurrences of line `line` in walk order.
    pub(crate) fn occurrences(&self, line: usize) -> impl Iterator<Item = usize> + '_ {
        self.lines[line].iter().filter_map(|t| match t {
            Tok::Blank(b) => Some(*b),
            _ => None,
        })
    }

    /// The encoding of line `line` with every blank leaf replaced by `leaf`.
    pub(crate) fn encode(&self, line: usize, leaf: impl FnMut(usize) -> Leaf, out: &mut Vec<u8>) {
        encode_tokens(&self.consts, &self.lines[line], leaf, out);
    }

    /// Length of the fixed encoding, independent of every leaf's position.
    pub(super) fn fixed_len(&self, line: usize) -> Option<usize> {
        self.lines[line].iter().try_fold(0usize, |len, &token| {
            len.checked_add(
                encoded_token(&self.consts, token, &mut |_| Leaf::Fixed(0))
                    .as_bytes()
                    .len(),
            )
        })
    }

    /// Compare the complete fixed encodings without building either line.
    pub(super) fn cmp_fixed(
        &self,
        left: usize,
        right: usize,
        position: impl Fn(usize) -> u64 + Copy,
    ) -> Ordering {
        self.cmp_encoded(left, right, |node| Leaf::Fixed(position(node)))
    }

    /// Compare the encodings with every leaf free without building either
    /// line.
    pub(super) fn cmp_free(&self, left: usize, right: usize) -> Ordering {
        self.cmp_encoded(left, right, |_| Leaf::Free)
    }

    /// Compare the encodings of two lines under `leaf` as their bytes compare,
    /// without building either line.
    fn cmp_encoded(
        &self,
        left: usize,
        right: usize,
        leaf: impl Fn(usize) -> Leaf + Copy,
    ) -> Ordering {
        let mut left = self.lines[left].as_ref();
        let mut right = self.lines[right].as_ref();
        // Equal tokens end at the same byte boundary, and so do two blank
        // leaves that `leaf` encodes alike. The common case of different
        // interned leaves compares their bytes in that same slot.
        while let (Some((&a, a_tail)), Some((&b, b_tail))) =
            (left.split_first(), right.split_first())
        {
            if a != b {
                match (a, b) {
                    (Tok::Const(a), Tok::Const(b)) => {
                        let (a, b) = (&self.consts[a], &self.consts[b]);
                        let prefix = a.len().min(b.len());
                        match a[..prefix].cmp(&b[..prefix]) {
                            Ordering::Equal if a.len() == b.len() => {}
                            Ordering::Equal => break,
                            order => return order,
                        }
                    }
                    (Tok::Blank(a), Tok::Blank(b)) if leaf(a) == leaf(b) => {}
                    _ => break,
                }
            }
            left = a_tail;
            right = b_tail;
        }
        // A strict token prefix does not decide the order of the full
        // sequences. Compare the remaining bytes across chunk boundaries.
        let chunk = |&token: &Tok| {
            let mut leaf = leaf;
            encoded_token(&self.consts, token, &mut leaf)
        };
        compare_chunks(left.iter().map(chunk), right.iter().map(chunk))
    }

    /// The bytes the set holds on the heap: constants, source identifiers and
    /// tokens, `None` when the sum passes the word.
    pub(crate) fn footprint_bytes(&self) -> Option<usize> {
        let mut total = 0usize;
        for bytes in self.consts.iter().chain(&self.nodes) {
            total = total.checked_add(bytes.len())?;
        }
        for line in &self.lines {
            total = total.checked_add(line.len().checked_mul(size_of::<Tok>())?)?;
        }
        total
            .checked_add(self.consts.len().checked_mul(size_of::<Box<[u8]>>())?)?
            .checked_add(self.nodes.len().checked_mul(size_of::<Box<[u8]>>())?)?
            .checked_add(self.lines.len().checked_mul(size_of::<Box<[Tok]>>())?)
    }

    /// The length of the encoding of line `line` with every leaf free.
    pub(crate) fn free_len(&self, line: usize) -> u64 {
        self.lines[line]
            .iter()
            .map(|t| match t {
                Tok::Tag(_) => 1,
                Tok::Count(_) | Tok::Len(_) => 8,
                Tok::Const(c) => self.consts[*c].len() as u64,
                Tok::Blank(_) => 1,
            })
            .sum()
    }
}

/// Append the encoding of `tokens` to `out`.
pub(crate) fn encode_tokens(
    consts: &[Box<[u8]>],
    tokens: &[Tok],
    mut leaf: impl FnMut(usize) -> Leaf,
    out: &mut Vec<u8>,
) {
    for &token in tokens {
        match encoded_token(consts, token, &mut leaf) {
            EncodedToken::Byte(byte) => out.push(byte),
            bytes => out.extend_from_slice(bytes.as_bytes()),
        }
    }
}

/// The exact bytes of one token. Constant leaves borrow their admitted encoding.
enum EncodedToken<'a> {
    Byte(u8),
    Word([u8; 8]),
    Fixed([u8; 9]),
    Borrowed(&'a [u8]),
}

impl EncodedToken<'_> {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Byte(byte) => std::slice::from_ref(byte),
            Self::Word(bytes) => bytes,
            Self::Fixed(bytes) => bytes,
            Self::Borrowed(bytes) => bytes,
        }
    }
}

/// Order the flattened byte sequences even when their chunk boundaries differ.
fn compare_chunks<'a>(
    mut left: impl Iterator<Item = EncodedToken<'a>>,
    mut right: impl Iterator<Item = EncodedToken<'a>>,
) -> Ordering {
    let mut a = EncodedToken::Borrowed(&[]);
    let mut b = EncodedToken::Borrowed(&[]);
    let (mut i, mut j) = (0, 0);
    loop {
        while i == a.as_bytes().len() {
            let Some(chunk) = left.next() else {
                return if j < b.as_bytes().len() || right.any(|chunk| !chunk.as_bytes().is_empty())
                {
                    Ordering::Less
                } else {
                    Ordering::Equal
                };
            };
            a = chunk;
            i = 0;
        }
        while j == b.as_bytes().len() {
            let Some(chunk) = right.next() else {
                return Ordering::Greater;
            };
            b = chunk;
            j = 0;
        }
        let a_bytes = &a.as_bytes()[i..];
        let b_bytes = &b.as_bytes()[j..];
        let len = a_bytes.len().min(b_bytes.len());
        match a_bytes[..len].cmp(&b_bytes[..len]) {
            Ordering::Equal => (i, j) = (i + len, j + len),
            unequal => return unequal,
        }
    }
}

#[cfg(test)]
#[test]
fn fixed_order_compares_flattened_bytes_across_chunk_boundaries() {
    let mut set = LineSet::default();
    let mut push = |pieces: &[&[u8]]| {
        let line = pieces
            .iter()
            .map(|bytes| {
                let index = set.consts.len();
                set.consts.push(Box::from(*bytes));
                Tok::Const(index)
            })
            .collect();
        let index = set.lines.len();
        set.lines.push(line);
        index
    };
    let abc = push(&[b"ab", b"c"]);
    let differently_chunked = push(&[b"a", b"bc", b""]);
    let abcd = push(&[b"a", b"bcd"]);
    let abd = push(&[b"abd"]);
    let abx = push(&[b"ab", b"x"]);
    let az = push(&[b"a", b"z"]);
    let compare = |a, b| set.cmp_fixed(a, b, |_| 0);
    assert_eq!(compare(abc, differently_chunked), Ordering::Equal);
    assert_eq!(compare(abc, abcd), Ordering::Less);
    assert_eq!(compare(abd, differently_chunked), Ordering::Greater);
    assert_eq!(compare(abx, az), Ordering::Less);
}

#[cfg(test)]
#[test]
fn free_order_is_the_order_of_the_built_encodings() {
    let consts: [&[u8]; 6] = [b"a", b"ab", b"b", b"", &[TAG_FREE], &[TAG_FREE, 0]];
    // Lines that differ only in their blank nodes, a constant whose bytes are
    // the free tag, a line that is a prefix of another, an empty constant and
    // the two word tokens.
    let lines: [&[Tok]; 11] = [
        &[Tok::Tag(1), Tok::Blank(0), Tok::Const(0)],
        &[Tok::Tag(1), Tok::Blank(1), Tok::Const(0)],
        &[Tok::Tag(1), Tok::Blank(1), Tok::Const(1)],
        &[Tok::Tag(1), Tok::Const(4), Tok::Const(0)],
        &[Tok::Tag(1), Tok::Const(5), Tok::Blank(0)],
        &[Tok::Tag(1), Tok::Blank(0), Tok::Count(0)],
        &[Tok::Tag(1), Tok::Blank(0)],
        &[Tok::Tag(1), Tok::Blank(1), Tok::Const(3)],
        &[Tok::Tag(1), Tok::Const(2), Tok::Blank(0)],
        &[Tok::Tag(2), Tok::Len(1), Tok::Blank(1)],
        &[Tok::Tag(2), Tok::Count(1), Tok::Blank(0)],
    ];
    let set = LineSet {
        consts: consts.iter().map(|bytes| Box::from(*bytes)).collect(),
        nodes: vec![Box::from(&b"x"[..]), Box::from(&b"y"[..])],
        lines: lines.iter().map(|line| Box::from(*line)).collect(),
    };
    let built: Vec<Vec<u8>> = (0..lines.len())
        .map(|line| {
            let mut out = Vec::new();
            set.encode(line, |_| Leaf::Free, &mut out);
            out
        })
        .collect();
    for a in 0..lines.len() {
        for b in 0..lines.len() {
            assert_eq!(
                set.cmp_free(a, b),
                built[a].cmp(&built[b]),
                "lines {a} and {b}"
            );
        }
    }
}

fn encoded_token<'a>(
    consts: &'a [Box<[u8]>],
    token: Tok,
    leaf: &mut impl FnMut(usize) -> Leaf,
) -> EncodedToken<'a> {
    match token {
        Tok::Tag(tag) => EncodedToken::Byte(tag),
        Tok::Count(n) | Tok::Len(n) => EncodedToken::Word(n.to_be_bytes()),
        Tok::Const(index) => EncodedToken::Borrowed(&consts[index]),
        Tok::Blank(index) => match leaf(index) {
            Leaf::Free => EncodedToken::Byte(TAG_FREE),
            Leaf::Fixed(position) => {
                let mut bytes = [TAG_FIXED; 9];
                bytes[1..].copy_from_slice(&position.to_be_bytes());
                EncodedToken::Fixed(bytes)
            }
        },
    }
}

/// `bytes(b)` of the line encoding: the length of `b` as eight BIG-endian
/// bytes, then `b`. The definition fixes the order (its 3.7: every integer is
/// `u64(n)`, big-endian, so integers inside an encoding compare numerically
/// bytewise); the workspace frame of `purrdf_hash::frame` is little-endian
/// and would change every published encoding, identity and digest.
pub(crate) fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// The encoding of an IRI leaf.
pub(crate) fn iri_encoding(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    iri_encoding_into(value, &mut out);
    out
}

/// Replace the contents of `out` with the encoding of an IRI leaf. A caller
/// that encodes many leaves keeps one buffer.
pub(crate) fn iri_encoding_into(value: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(9 + value.len());
    out.push(TAG_IRI);
    push_bytes(out, value);
}

/// The encoding of a literal leaf.
pub(crate) fn literal_encoding(
    lexical: &[u8],
    datatype: &[u8],
    language: Option<&[u8]>,
    direction: Option<Direction>,
) -> Vec<u8> {
    let mut out = Vec::new();
    literal_encoding_into(lexical, datatype, language, direction, &mut out);
    out
}

/// Replace the contents of `out` with the encoding of a literal leaf. A
/// caller that encodes many leaves keeps one buffer.
pub(crate) fn literal_encoding_into(
    lexical: &[u8],
    datatype: &[u8],
    language: Option<&[u8]>,
    direction: Option<Direction>,
    out: &mut Vec<u8>,
) {
    out.clear();
    out.reserve(
        19 + lexical.len()
            + datatype.len()
            + language.map_or(0, |s| 8 + s.len())
            + usize::from(direction.is_some()),
    );
    out.push(TAG_LITERAL);
    push_bytes(out, lexical);
    push_bytes(out, datatype);
    match language {
        None => out.push(TAG_ABSENT),
        Some(language) => {
            out.push(TAG_PRESENT);
            push_bytes(out, language);
        }
    }
    match direction {
        None => out.push(TAG_ABSENT),
        Some(direction) => {
            out.push(TAG_PRESENT);
            out.push(match direction {
                Direction::Ltr => TAG_LTR,
                Direction::Rtl => TAG_RTL,
            });
        }
    }
}

/// Interns constants and blank nodes while lines are admitted.
#[derive(Default)]
pub(crate) struct Interner {
    pub(crate) set: LineSet,
    const_index: ByteIndex,
    node_index: ByteIndex,
}

/// Only the line set owns bytes. Term nodes are absent from these tables,
/// so their deferred source assignment cannot change any indexed hash.
#[derive(Default)]
struct ByteIndex(HashTable<usize>);

impl ByteIndex {
    fn find(&self, bytes: &[u8], values: &[Box<[u8]>]) -> Option<usize> {
        self.0
            .find(hash_of(bytes), |&i| &*values[i] == bytes)
            .copied()
    }

    fn intern(&mut self, bytes: &[u8], values: &mut Vec<Box<[u8]>>) -> usize {
        let hash = hash_of(bytes);
        if let Some(&i) = self.0.find(hash, |&i| &*values[i] == bytes) {
            return i;
        }
        let i = values.len();
        values.push(bytes.into());
        self.0.insert_unique(hash, i, |&i| hash_of(&*values[i]));
        i
    }
}

impl Interner {
    pub(crate) fn has_constant(&self, encoding: &[u8]) -> bool {
        self.const_index.find(encoding, &self.set.consts).is_some()
    }

    pub(crate) fn has_node(&self, source: &[u8]) -> bool {
        self.node_index.find(source, &self.set.nodes).is_some()
    }

    pub(crate) fn constant(&mut self, encoding: &[u8]) -> usize {
        self.const_index.intern(encoding, &mut self.set.consts)
    }

    pub(crate) fn node(&mut self, source: &[u8]) -> usize {
        self.node_index.intern(source, &mut self.set.nodes)
    }

    /// The index of a new term node, whose source identifier the lowering
    /// sets once the digests of the nested terms are formed. A term node is
    /// never looked up by its source.
    pub(crate) fn term_node(&mut self) -> usize {
        let b = self.set.nodes.len();
        self.set.nodes.push(Box::default());
        b
    }

    /// The tokens of `term` in walk order (`s`, `p`, `o` inside a triple
    /// term), over a heap work list so that nesting depth costs no stack.
    pub(crate) fn term(&mut self, term: &Term, out: &mut Vec<Tok>) {
        let mut pending = vec![term];
        while let Some(term) = pending.pop() {
            match term {
                Term::Blank(source) => out.push(Tok::Blank(self.node(source))),
                Term::Triple(parts) => {
                    out.push(Tok::Tag(TAG_TRIPLE));
                    pending.extend(parts.iter().rev());
                }
                Term::Iri(value) => {
                    let c = self.constant(&iri_encoding(value));
                    out.push(Tok::Const(c));
                }
                Term::Literal {
                    lexical,
                    datatype,
                    language,
                    direction,
                } => {
                    let encoding =
                        literal_encoding(lexical, datatype, language.as_deref(), *direction);
                    out.push(Tok::Const(self.constant(&encoding)));
                }
            }
        }
    }

    fn graph(&mut self, graph: Option<&Term>, out: &mut Vec<Tok>) {
        match graph {
            None => out.push(Tok::Tag(TAG_ABSENT)),
            Some(term) => {
                out.push(Tok::Tag(TAG_PRESENT));
                self.term(term, out);
            }
        }
    }

    /// The tokens of a record up to its terms: the kind, the payload and the
    /// number of terms.
    pub(crate) fn record_head(&mut self, payload: &[u8], terms: usize, out: &mut Vec<Tok>) {
        out.push(Tok::Tag(Kind::Record as u8));
        // The payload is one constant whose encoding is `bytes(payload)`; only
        // the tokens of a record's payload slot ever hold it, so it is never
        // compared with a leaf.
        let mut encoding = Vec::with_capacity(8 + payload.len());
        push_bytes(&mut encoding, payload);
        out.push(Tok::Const(self.constant(&encoding)));
        out.push(Tok::Len(terms as u64));
    }

    /// Append the tokens of `line` to `out`.
    pub(crate) fn line(&mut self, line: &Line, out: &mut Vec<Tok>) {
        match line {
            Line::Quad {
                subject,
                predicate,
                object,
                graph,
            } => {
                out.push(Tok::Tag(Kind::Quad as u8));
                self.term(subject, out);
                self.term(predicate, out);
                self.term(object, out);
                self.graph(graph.as_ref(), out);
            }
            Line::ReifierBinding {
                reifier,
                triple,
                graph,
            } => {
                out.push(Tok::Tag(Kind::ReifierBinding as u8));
                self.term(reifier, out);
                self.term(triple, out);
                self.graph(graph.as_ref(), out);
            }
            Line::Annotation {
                count,
                reifier,
                predicate,
                object,
                graph,
            } => {
                out.push(Tok::Tag(Kind::Annotation as u8));
                out.push(Tok::Count(*count));
                self.term(reifier, out);
                self.term(predicate, out);
                self.term(object, out);
                self.graph(graph.as_ref(), out);
            }
            Line::EmptyGraph(term) => {
                out.push(Tok::Tag(Kind::EmptyGraph as u8));
                self.term(term, out);
            }
            Line::Record { payload, terms } => {
                self.record_head(payload, terms.len(), out);
                for term in terms {
                    self.term(term, out);
                }
            }
        }
    }
}

/// The refusal reasons of the input conditions W1 to W5, each the smallest
/// that applies, and the admitted set when none applies.
pub(crate) struct Admission {
    pub(crate) set: LineSet,
    pub(crate) input: Option<InputReason>,
    pub(crate) graph: Option<(GraphTerm, Option<Box<[u8]>>)>,
}

impl Admission {
    /// The admitted set, or the refusal of the smallest code that applies.
    pub(crate) fn into_result(self) -> Result<LineSet, super::Refusal> {
        if let Some(reason) = self.input {
            return Err(super::Refusal::Input { reason });
        }
        if let Some((term, source)) = self.graph {
            return Err(super::Refusal::Graph { term, source });
        }
        Ok(self.set)
    }
}

/// The tokens of a graph term and its variant.
pub(crate) type GraphTokens<'a> = (&'a [Tok], GraphTerm);

/// What the conditions W1 to W5 need to know of one stored line. The graph
/// terms borrow the caller's tokens; the admitter copies what it keeps.
#[derive(Clone, Copy)]
pub(crate) struct Facts<'a> {
    /// Whether every slot holds a variant it admits (W1).
    pub(crate) slots_ok: bool,
    /// Whether the line is an annotation of count zero (W2).
    pub(crate) zero_count: bool,
    /// The graph term the line carries, as tokens (W5).
    pub(crate) carried: Option<&'a [Tok]>,
    /// The graph term the line holds as an empty graph, as tokens (W5).
    pub(crate) held: Option<GraphTokens<'a>>,
}

/// Collects the stored lines of one input and checks W1 to W5 over them: the
/// one place the conditions are decided, whether the lines were typed by a
/// caller or lowered from a dataset view.
#[derive(Default)]
pub(crate) struct Admitter {
    pub(crate) interner: Interner,
    input: Option<InputReason>,
    /// Lines by their tokens without the count (W3).
    seen: HashTable<(u64, usize)>,
    /// The distinct graph terms carried by statement lines. W5 reads
    /// membership only, so each is stored once.
    carried: FastSet<Box<[Tok]>>,
    /// The graph terms held by empty-graph lines.
    empties: Vec<(Box<[Tok]>, GraphTerm)>,
}

impl Admitter {
    fn note(&mut self, reason: InputReason) {
        self.input = Some(self.input.map_or(reason, |r| r.min(reason)));
    }

    /// Store `tokens` as the next line, in one allocation of their length. A
    /// caller that lowers many lines keeps one token buffer.
    pub(crate) fn push(&mut self, tokens: &[Tok], facts: Facts<'_>) {
        if !facts.slots_ok {
            self.note(InputReason::Slot);
        }
        if facts.zero_count {
            self.note(InputReason::Count);
        }
        fn uncounted(tokens: &[Tok]) -> impl Iterator<Item = &Tok> {
            tokens.iter().filter(|t| !matches!(t, Tok::Count(_)))
        }
        use std::hash::{BuildHasher as _, Hash as _, Hasher as _};
        let mut hasher = crate::hash::FastHasher::new().build_hasher();
        for token in uncounted(tokens) {
            token.hash(&mut hasher);
        }
        let hash = hasher.finish();
        let lines = &self.interner.set.lines;
        if self
            .seen
            .find(hash, |&(h, i)| {
                h == hash && uncounted(&lines[i]).eq(uncounted(tokens))
            })
            .is_some()
        {
            self.note(InputReason::Repeated);
        } else {
            self.seen
                .insert_unique(hash, (hash, lines.len()), |entry| entry.0);
        }
        if let Some(carried) = facts.carried
            && !self.carried.contains(carried)
        {
            self.carried.insert(carried.into());
        }
        if let Some((held, variant)) = facts.held {
            self.empties.push((held.into(), variant));
        }
        self.interner.set.lines.push(tokens.into());
    }

    /// The refusal reasons of W1 to W5 and the admitted set.
    pub(crate) fn finish(self) -> Admission {
        let Self {
            interner,
            input,
            carried,
            empties,
            ..
        } = self;
        // W5: the smallest term code, and for a blank the smallest source.
        let mut graph: Option<(GraphTerm, Option<Box<[u8]>>)> = None;
        for (tokens, variant) in empties {
            if !carried.contains(&tokens) {
                continue;
            }
            let source = match (&variant, &*tokens) {
                (GraphTerm::Blank, [Tok::Blank(b)]) => Some(interner.set.nodes[*b].clone()),
                _ => None,
            };
            let better = graph.as_ref().is_none_or(|(v, s)| {
                (variant.code(), source.as_deref()) < (v.code(), s.as_deref())
            });
            if better {
                graph = Some((variant, source));
            }
        }
        Admission {
            set: interner.set,
            input,
            graph,
        }
    }
}

/// Admit `lines`: intern them and check W1 to W5.
pub(crate) fn admit<'a>(lines: impl IntoIterator<Item = &'a Line>) -> Admission {
    let mut admitter = Admitter::default();
    let mut tokens = Vec::new();
    let mut graph_tokens = Vec::new();
    for line in lines {
        let iri = |t: &Term| matches!(t, Term::Iri(_));
        let slots_ok = match line {
            Line::Quad { predicate, .. } | Line::Annotation { predicate, .. } => iri(predicate),
            Line::ReifierBinding { triple, .. } => matches!(triple, Term::Triple(_)),
            // Every term of a record's list admits every variant.
            Line::EmptyGraph(_) | Line::Record { .. } => true,
        };
        let zero_count = matches!(line, Line::Annotation { count: 0, .. });
        tokens.clear();
        admitter.interner.line(line, &mut tokens);
        // The graph term of the line by itself, as the tokens W5 compares.
        graph_tokens.clear();
        let (carried, held) = match line {
            Line::Quad { graph: Some(g), .. }
            | Line::ReifierBinding { graph: Some(g), .. }
            | Line::Annotation { graph: Some(g), .. } => {
                admitter.interner.term(g, &mut graph_tokens);
                (Some(graph_tokens.as_slice()), None)
            }
            Line::EmptyGraph(g) => {
                admitter.interner.term(g, &mut graph_tokens);
                (None, Some((graph_tokens.as_slice(), g.variant())))
            }
            // No graph slot, or the default graph; a record denotes nothing
            // and takes no part in W5.
            Line::Quad { graph: None, .. }
            | Line::ReifierBinding { graph: None, .. }
            | Line::Annotation { graph: None, .. }
            | Line::Record { .. } => (None, None),
        };
        admitter.push(
            &tokens,
            Facts {
                slots_ok,
                zero_count,
                carried,
                held,
            },
        );
    }
    admitter.finish()
}
