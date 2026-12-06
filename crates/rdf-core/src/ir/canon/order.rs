// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The order of canonical lines, decided over ranks of symbols instead of text.
//!
//! A canonical document is the set of its lines, sorted bytewise and
//! deduplicated. Holding one `String` per line is what this module replaces: a
//! line is kept as the sequence of its *symbols*, and the symbols are ranked once.
//!
//! A symbol is a leaf's text followed by a space, or one of the fixed
//! `<<( `, `)>> ` and `.\n`. A symbol is *aligned* when it is exactly one token
//! of the tokenizer below, which reads a quoted literal up to its closing quote
//! and then, like every other symbol, up to the first space or newline. Tokens of
//! that tokenizer are prefix-free by construction, because each stop depends only
//! on the bytes already read. Hence the bytewise order of two lines made only of
//! aligned symbols is the lexicographic order of their symbol sequences: at the
//! first differing symbol neither is a prefix of the other, so the first
//! differing byte lies inside both and decides, and if one sequence is a prefix of
//! the other the shorter line is a byte prefix of the longer one. Equal lines
//! have equal sequences. Alignment is decided per distinct leaf from its rendered
//! bytes, never from its kind, so equal text is never split across the two
//! classes.
//!
//! The only leaves that are not aligned hold a space or a newline in a language
//! tag, which no frozen dataset admits and an out-of-tree view may present.
//! Lines containing such a symbol are *irregular*: they are ordered by their
//! bytes and merged into the regular order by byte comparison, so every input
//! yields the bytes a plain sort of the rendered lines would.
//!
//! Ranking sorts by a head key first: the first [`HEAD`] bytes of a symbol's
//! spelling, padded with zero bytes, read when ranking begins. The key is monotone in the bytewise order
//! of the full spelling: if `a` is below `b` then `key(a) <= key(b)`, because a
//! first difference within the head is kept by both keys, and otherwise the keys
//! agree on the bytes of `a` while each zero of its padding is at most the byte
//! of `b` in the same place. So sorting by key and then ordering each run of
//! equal keys by the full spelling gives the full order, and two different keys
//! are never two equal spellings.

use std::cmp::Ordering;

use purrdf_lex::allocation::{Admission, Memory, StorageError, bounded_growth_capacity};
use purrdf_lex::walk::{WorkList, try_dedup_by, try_sort_unstable_by};

use crate::hash::table::HashTable;

/// `<<( `, opening a triple term.
pub(super) const OPEN: u32 = 0;
/// `)>> `, closing a triple term.
pub(super) const CLOSE: u32 = 1;
/// `.\n`, ending every line.
pub(super) const TERM: u32 = 2;
/// The overlay's reifier sentinel IRI, with its trailing space.
pub(super) const SENTINEL_REIFIES: u32 = 3;
/// `rdf:reifies`, spelled as text by the flat presentation.
pub(super) const REIFIES: u32 = 4;
/// The overlay's annotation-graph sentinel IRI.
pub(super) const SENTINEL_ANNOTATION: u32 = 5;
/// The first symbol number that names a leaf.
pub(super) const FIRST_LEAF: u32 = 6;

/// How many leading bytes of a spelling its head key holds.
pub(super) const HEAD: usize = 32;

/// A symbol's head key and the symbol.
pub(super) type Head = ([u8; HEAD], u32);

/// The head key of a whole spelling: its first [`HEAD`] bytes, padded with
/// zero bytes.
pub(super) fn head_key(spelling: &[u8]) -> [u8; HEAD] {
    let mut key = [0; HEAD];
    let len = spelling.len().min(HEAD);
    key[..len].copy_from_slice(&spelling[..len]);
    key
}

/// The head key of a clean IRI's spelling, `<`, the IRI, `>` and a space,
/// without writing it.
pub(super) fn bracketed_head_key(iri: &[u8]) -> [u8; HEAD] {
    let mut key = [0; HEAD];
    key[0] = b'<';
    let len = iri.len().min(HEAD - 1);
    key[1..=len].copy_from_slice(&iri[..len]);
    for (at, byte) in [(iri.len() + 1, b'>'), (iri.len() + 2, b' ')] {
        if let Some(slot) = key.get_mut(at) {
            *slot = byte;
        }
    }
    key
}

/// [`HEAD`] bytes of a clean IRI's spelling, `<`, the IRI, `>` and a space,
/// starting `offset` bytes in and padded with zero bytes past its end,
/// without writing it.
///
/// The spelling never holds a `>` before its last two bytes, so no spelling is
/// a proper prefix of another, and the padded key orders as the spelling does.
pub(super) fn bracketed_key_at(iri: &[u8], offset: usize) -> [u8; HEAD] {
    if offset == 0 {
        return bracketed_head_key(iri);
    }
    let mut key = [0; HEAD];
    let total = iri.len() + 3;
    let end = offset.saturating_add(HEAD).min(total);
    if offset >= end {
        return key;
    }
    // Spelling byte `at` is `<` at 0, `iri[at - 1]` up to the IRI's end, then
    // `>` and a space.
    let body = (iri.len() + 1).min(end);
    if offset < body {
        key[..body - offset].copy_from_slice(&iri[offset - 1..body - 1]);
    }
    for (at, byte) in [(iri.len() + 1, b'>'), (iri.len() + 2, b' ')] {
        if (offset..end).contains(&at) {
            key[at - offset] = byte;
        }
    }
    key
}

/// Every symbol's head key, read by `key_of` into an array admitted at its
/// exact length, so no growth copy is ever held beside it.
///
/// # Errors
/// The first failure of `key_of` or of admitting the array.
pub(super) fn head_keys<
    Id: Copy + Eq + std::hash::Hash,
    E: From<StorageError>,
    S: Admission + ?Sized,
>(
    symbols: &Symbols<Id>,
    memory: &mut Memory<'_, S>,
    mut key_of: impl FnMut(&Symbols<Id>, &mut Memory<'_, S>, u32) -> Result<[u8; HEAD], E>,
) -> Result<Vec<Head>, E> {
    let mut heads = Vec::new();
    memory.reserve(&mut heads, symbols.count())?;
    for symbol in 0..symbols.count() {
        let symbol = u32::try_from(symbol).map_err(|_| StorageError::SizeOverflow)?;
        heads.push((key_of(symbols, memory, symbol)?, symbol));
    }
    Ok(heads)
}

/// How a symbol is spelled again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Iri,
    Blank,
    Literal,
    /// Punctuation and the sentinel IRIs, which have no view term.
    Fixed,
}

const LEN_BITS: u32 = 27;
/// A stored length of this many bytes or more is kept in the side list.
pub(super) const LONG: u32 = (1 << LEN_BITS) - 1;

/// One symbol's length, kind and flags in 32 bits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Meta(u32);

impl Meta {
    pub(super) fn new(len: usize, kind: Kind, clean: bool, arena: bool, aligned: bool) -> Self {
        let field = u32::try_from(len).map_or(LONG, |len| len.min(LONG));
        let kind = match kind {
            Kind::Iri => 0,
            Kind::Blank => 1,
            Kind::Literal => 2,
            Kind::Fixed => 3,
        };
        Self(
            field
                | (kind << LEN_BITS)
                | (u32::from(clean) << 29)
                | (u32::from(arena) << 30)
                | (u32::from(aligned) << 31),
        )
    }

    pub(super) const fn bits(self) -> u32 {
        self.0
    }

    pub(super) const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// The stored length, or [`LONG`] when the exact length is in the side list.
    pub(super) const fn len_field(self) -> u32 {
        self.0 & LONG
    }

    pub(super) const fn kind(self) -> Kind {
        match (self.0 >> LEN_BITS) & 3 {
            0 => Kind::Iri,
            1 => Kind::Blank,
            2 => Kind::Literal,
            _ => Kind::Fixed,
        }
    }

    /// An IRI whose text is exactly `<` + the IRI + `>`: nothing was escaped.
    pub(super) const fn clean(self) -> bool {
        self.0 & (1 << 29) != 0
    }

    /// The text lives in the arena, because a composite literal was rewritten.
    pub(super) const fn arena(self) -> bool {
        self.0 & (1 << 30) != 0
    }

    pub(super) const fn aligned(self) -> bool {
        self.0 & (1 << 31) != 0
    }
}

/// The symbol number of the `leaves`th distinct leaf.
///
/// # Errors
/// More than 2^32 - 1 distinct symbols cannot be numbered.
pub(super) fn symbol_number(leaves: usize) -> Result<u32, StorageError> {
    usize::try_from(FIRST_LEAF)
        .ok()
        .and_then(|first| first.checked_add(leaves))
        .and_then(|number| u32::try_from(number).ok())
        .ok_or(StorageError::SizeOverflow)
}

/// Where the tokenizer stands after reading some bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scan {
    /// It stopped, and the token is this many bytes long.
    Stopped(usize),
    /// It has not stopped. `quoted` is whether it is inside a quoted literal,
    /// `escaped` whether the last byte was a backslash that takes the next one.
    Open { quoted: bool, escaped: bool },
}

/// Run the tokenizer over `bytes` in one pass.
fn scan(bytes: &[u8]) -> Scan {
    let Some((&first, rest)) = bytes.split_first() else {
        return Scan::Open {
            quoted: false,
            escaped: false,
        };
    };
    let mut quoted = first == b'"';
    if first == b'\n' || (!quoted && first == b' ') {
        return Scan::Stopped(1);
    }
    let mut escaped = false;
    for (at, &byte) in rest.iter().enumerate() {
        if escaped {
            escaped = false;
        } else if quoted {
            match byte {
                b'\\' => escaped = true,
                b'"' => quoted = false,
                b'\n' => return Scan::Stopped(at + 2),
                _ => {}
            }
        } else if byte == b' ' || byte == b'\n' {
            return Scan::Stopped(at + 2);
        }
    }
    Scan::Open { quoted, escaped }
}

/// Whether `bytes` are exactly one token.
pub(super) fn is_one_token(bytes: &[u8]) -> bool {
    scan(bytes) == Scan::Stopped(bytes.len())
}

/// Whether a leaf's `text` followed by its space is exactly one token, without
/// writing the space: the tokenizer must not stop inside `text` and must stand
/// outside a quoted literal at its end, where the space then stops it. An empty
/// `text` leaves a lone space, which is one token.
fn leaf_is_one_token(text: &[u8]) -> bool {
    scan(text)
        == Scan::Open {
            quoted: false,
            escaped: false,
        }
}

/// Whether a leaf symbol is aligned. A clean IRI is aligned by construction:
/// its text is `<`, the IRI and `>` with nothing escaped, and the IRI escape set
/// holds every byte up to and including the space, so the tokenizer, which
/// starts outside a quote at `<`, first stops at the trailing space.
fn leaf_aligned(kind: Kind, clean: bool, text: &str) -> bool {
    (kind == Kind::Iri && clean) || leaf_is_one_token(text.as_bytes())
}

/// The tokenizer as it was first written, over an iterator that is counted
/// and then read again; kept as the oracle for the one-pass [`scan`].
#[cfg(test)]
fn reference_token_len(mut bytes: impl Iterator<Item = u8>) -> Option<usize> {
    let first = bytes.next()?;
    let mut quoted = first == b'"';
    if first == b'\n' || (!quoted && first == b' ') {
        return Some(1);
    }
    let mut read = 1;
    while let Some(byte) = bytes.next() {
        read += 1;
        if quoted {
            match byte {
                b'\\' => {
                    bytes.next()?;
                    read += 1;
                }
                b'"' => quoted = false,
                b'\n' => return Some(read),
                _ => {}
            }
        } else if byte == b' ' || byte == b'\n' {
            return Some(read);
        }
    }
    None
}

/// Whether `bytes` are exactly one token, by [`reference_token_len`].
#[cfg(test)]
pub(super) fn reference_is_one_token(bytes: &[u8]) -> bool {
    reference_token_len(bytes.iter().copied()) == Some(bytes.len())
}

/// The bytewise order of `x` followed by `>` and `y` followed by `>`, without
/// writing either bracket: the common length decides when it differs, and
/// otherwise the shorter side's `>` meets the other side's next byte. Equal
/// bytes there leave the shorter side's text a prefix of the other's, which
/// orders it first.
pub(super) fn cmp_bracketed(x: &[u8], y: &[u8]) -> Ordering {
    let common = x.len().min(y.len());
    x[..common]
        .cmp(&y[..common])
        .then_with(|| match x.len().cmp(&y.len()) {
            Ordering::Equal => Ordering::Equal,
            Ordering::Less => b'>'.cmp(&y[common]).then(Ordering::Less),
            Ordering::Greater => x[common].cmp(&b'>').then(Ordering::Greater),
        })
}

/// The distinct symbols of a run and the data needed to spell each again.
pub(super) struct Symbols<Id> {
    text: SymbolText<Id>,
    /// Packed [`Meta`] per symbol; replaced by the symbol's rank while ranking.
    meta: Vec<u32>,
    table: HashTable<u32>,
    max_len: usize,
}

/// What spelling a symbol again needs beyond its [`Meta`].
pub(super) struct SymbolText<Id> {
    /// The view term of each leaf symbol, from [`FIRST_LEAF`].
    reps: Vec<Id>,
    /// Exact lengths of the symbols whose length field is [`LONG`].
    long_lens: Vec<(u32, u64)>,
    /// Rendered text of the symbols whose literal was rewritten.
    arena: String,
    /// `(symbol, end offset in the arena)`, in symbol order.
    arena_index: Vec<(u32, u64)>,
}

impl<Id: Copy> SymbolText<Id> {
    const fn new() -> Self {
        Self {
            reps: Vec::new(),
            long_lens: Vec::new(),
            arena: String::new(),
            arena_index: Vec::new(),
        }
    }

    pub(super) fn spelling(&self) -> Spelling<'_, Id> {
        Spelling {
            reps: &self.reps,
            long_lens: &self.long_lens,
            arena: &self.arena,
            arena_index: &self.arena_index,
        }
    }

    /// A copy at exact lengths in `memory`'s account.
    fn copy_exact<S: Admission + ?Sized>(
        &self,
        memory: &mut Memory<'_, S>,
    ) -> Result<Self, StorageError> {
        let mut arena = String::new();
        memory.reserve_string(&mut arena, self.arena.len())?;
        memory.push_str(&mut arena, &self.arena)?;
        Ok(Self {
            reps: memory.collect(self.reps.iter().copied())?,
            long_lens: memory.collect(self.long_lens.iter().copied())?,
            arena,
            arena_index: memory.collect(self.arena_index.iter().copied())?,
        })
    }

    fn release<S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), StorageError> {
        memory.release_vec(self.reps)?;
        memory.release_vec(self.long_lens)?;
        memory.release_vec(self.arena_index)?;
        memory.release_string(self.arena)
    }
}

/// A borrow of what is needed to spell a symbol again.
pub(super) struct Spelling<'a, Id> {
    reps: &'a [Id],
    long_lens: &'a [(u32, u64)],
    arena: &'a str,
    arena_index: &'a [(u32, u64)],
}

impl<Id: Copy> Spelling<'_, Id> {
    /// The view term of a leaf symbol.
    pub(super) fn rep(&self, symbol: u32) -> Id {
        self.reps[(symbol - FIRST_LEAF) as usize]
    }

    /// The length of the symbol's text, without the trailing space of a leaf.
    pub(super) fn len(&self, symbol: u32, meta: Meta) -> usize {
        if meta.len_field() < LONG {
            return meta.len_field() as usize;
        }
        let at = self
            .long_lens
            .binary_search_by_key(&symbol, |entry| entry.0)
            .expect("a symbol with the long length marker has a recorded length");
        usize::try_from(self.long_lens[at].1).expect("a recorded length was a usize")
    }

    /// The text of an arena symbol.
    pub(super) fn arena_text(&self, symbol: u32) -> &str {
        let at = self
            .arena_index
            .binary_search_by_key(&symbol, |entry| entry.0)
            .expect("an arena symbol has recorded text");
        let start = if at == 0 {
            0
        } else {
            usize::try_from(self.arena_index[at - 1].1).expect("an arena offset was a usize")
        };
        let end = usize::try_from(self.arena_index[at].1).expect("an arena offset was a usize");
        &self.arena[start..end]
    }
}

/// The numbered symbols of a run and the lines written in their numbers.
pub(super) type Discovered<Id> = (Symbols<Id>, Lines);

/// The class of a symbol's first byte, in byte order: `"` (a literal), `)`
/// (`CLOSE`), `.` (`TERM`), `<` (an IRI, `OPEN` or a sentinel) and `_` (a
/// blank node). Two symbols of different classes differ at their first byte,
/// so their order is the order of their classes and neither is read.
///
/// `meta` is the symbol's packed meta, which is only valid before it is ranked.
pub(super) const fn first_byte_class(symbol: u32, meta: Meta) -> u8 {
    match meta.kind() {
        Kind::Literal => 0,
        Kind::Fixed if symbol == CLOSE => 1,
        Kind::Fixed if symbol == TERM => 2,
        Kind::Fixed | Kind::Iri => 3,
        Kind::Blank => 4,
    }
}

/// Grow a vector of a dataset's size by a quarter, admitting the layout first.
pub(super) fn push_bounded<T, S: Admission + ?Sized>(
    memory: &mut Memory<'_, S>,
    values: &mut Vec<T>,
    value: T,
) -> Result<(), StorageError> {
    if values.len() == values.capacity() {
        let required = values
            .len()
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)?;
        let capacity = bounded_growth_capacity::<T>(values.capacity(), required)?;
        memory.reserve(values, capacity)?;
    }
    values.push(value);
    Ok(())
}

impl<Id: Copy + Eq + std::hash::Hash> Symbols<Id> {
    pub(super) fn new() -> Self {
        Self {
            text: SymbolText::new(),
            meta: Vec::new(),
            table: HashTable::new(),
            max_len: 0,
        }
    }

    /// The largest symbol text seen, including a leaf's trailing space.
    pub(super) const fn max_len(&self) -> usize {
        self.max_len
    }

    /// How many symbols exist, fixed ones included.
    pub(super) fn count(&self) -> usize {
        self.meta.len()
    }

    pub(super) fn meta_of(&self, symbol: u32) -> Meta {
        Meta(self.meta[symbol as usize])
    }

    /// The rank of `symbol`; valid only after [`rank`].
    pub(super) fn rank_of(&self, symbol: u32) -> u32 {
        self.meta[symbol as usize]
    }

    pub(super) fn spelling(&self) -> Spelling<'_, Id> {
        self.text.spelling()
    }

    /// The symbol already standing for view term `id`.
    pub(super) fn find(&self, id: Id) -> Option<u32> {
        self.table
            .find(crate::hash::hash_of(&id), |&symbol| {
                self.text.reps[(symbol - FIRST_LEAF) as usize] == id
            })
            .copied()
    }

    /// Number the next fixed symbol; fixed symbols come first, in order.
    pub(super) fn push_fixed<S: Admission + ?Sized>(
        &mut self,
        len: usize,
        clean: bool,
        aligned: bool,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), StorageError> {
        self.max_len = self.max_len.max(len);
        let meta = Meta::new(len, Kind::Fixed, clean, false, aligned);
        push_bounded(memory, &mut self.meta, meta.bits())
    }

    /// Number a newly seen leaf and record how to spell it again. `text` is the
    /// leaf's bytes without the trailing space; `rewritten` text is kept.
    pub(super) fn push_leaf<S: Admission + ?Sized>(
        &mut self,
        id: Id,
        kind: Kind,
        clean: bool,
        rewritten: bool,
        text: &str,
        memory: &mut Memory<'_, S>,
    ) -> Result<(u32, Meta), StorageError> {
        let aligned = leaf_aligned(kind, clean, text);
        self.push_numbered(
            id,
            kind,
            clean,
            rewritten,
            text,
            text.len(),
            aligned,
            memory,
        )
    }

    /// Number a newly seen clean IRI of `iri_len` bytes without its spelling in
    /// hand: nothing in it is escaped, so it is `<`, the IRI and `>`, it is
    /// aligned, and none of it is kept.
    pub(super) fn push_clean_iri<S: Admission + ?Sized>(
        &mut self,
        id: Id,
        iri_len: usize,
        memory: &mut Memory<'_, S>,
    ) -> Result<(u32, Meta), StorageError> {
        let len = iri_len.checked_add(2).ok_or(StorageError::SizeOverflow)?;
        self.push_numbered(id, Kind::Iri, true, false, "", len, true, memory)
    }

    /// The one body of numbering a leaf, whether or not its text is in hand:
    /// `len` is the spelling's length, and `text` is kept only when `rewritten`.
    #[allow(
        clippy::too_many_arguments,
        reason = "one body behind two entry points"
    )]
    fn push_numbered<S: Admission + ?Sized>(
        &mut self,
        id: Id,
        kind: Kind,
        clean: bool,
        rewritten: bool,
        text: &str,
        len: usize,
        aligned: bool,
        memory: &mut Memory<'_, S>,
    ) -> Result<(u32, Meta), StorageError> {
        let symbol = symbol_number(self.text.reps.len())?;
        let meta = Meta::new(len, kind, clean, rewritten, aligned);
        self.max_len = self.max_len.max(len + 1);
        if meta.len_field() == LONG {
            let len = u64::try_from(len).map_err(|_| StorageError::SizeOverflow)?;
            push_bounded(memory, &mut self.text.long_lens, (symbol, len))?;
        }
        if rewritten {
            memory.push_str(&mut self.text.arena, text)?;
            let end =
                u64::try_from(self.text.arena.len()).map_err(|_| StorageError::SizeOverflow)?;
            push_bounded(memory, &mut self.text.arena_index, (symbol, end))?;
        }
        push_bounded(memory, &mut self.text.reps, id)?;
        push_bounded(memory, &mut self.meta, meta.bits())?;

        let required = self
            .table
            .len()
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)?;
        let reps = &self.text.reps;
        let hash = |&symbol: &u32| crate::hash::hash_of(&reps[(symbol - FIRST_LEAF) as usize]);
        crate::hash::reserve_table_with_memory(&mut self.table, required, hash, memory)?;
        self.table
            .insert_unique(crate::hash::hash_of(&id), symbol, hash);
        Ok((symbol, meta))
    }

    /// Free the lookup table once discovery is over.
    pub(super) fn release_table<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), StorageError> {
        let table = std::mem::replace(&mut self.table, HashTable::new());
        let bytes =
            crate::hash::hash_table_retained_bound(&table).ok_or(StorageError::SizeOverflow)?;
        drop(table);
        memory.release_bytes(bytes)
    }

    /// Free the per-symbol ranks after every line sequence is remapped.
    pub(super) fn release_meta<S: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), StorageError> {
        memory.release_vec(std::mem::take(&mut self.meta))
    }

    /// Free everything that remains.
    pub(super) fn release<S: Admission + ?Sized>(
        mut self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), StorageError> {
        self.release_table(memory)?;
        self.release_meta(memory)?;
        self.text.release(memory)
    }
}

/// The distinct ranks, each with the symbol that stands for it and that symbol's
/// packed [`Meta`], read before ranks replaced it.
pub(super) struct Ranked {
    pub(super) symbols: Vec<u32>,
    pub(super) meta: Vec<u32>,
}

impl Ranked {
    pub(super) fn release<S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), StorageError> {
        memory.release_vec(self.symbols)?;
        memory.release_vec(self.meta)
    }

    /// The table a line is spelled from, with `term`, the rank of `.\n`.
    pub(super) fn table(&self, term: u32) -> RankTable<'_> {
        RankTable {
            symbols: &self.symbols,
            meta: &self.meta,
            term,
        }
    }
}

/// The symbol and packed [`Meta`] standing for each rank, and the rank of
/// `.\n`, which ends every line's rank sequence.
#[derive(Clone, Copy)]
pub(super) struct RankTable<'a> {
    pub(super) symbols: &'a [u32],
    pub(super) meta: &'a [u32],
    pub(super) term: u32,
}

/// Give `render` each symbol of the line whose rank sequence starts at `start`
/// of `seq`, through its terminator, and return the index after it.
///
/// # Errors
/// The first failure of `render`.
#[inline]
pub(super) fn spell_line<E>(
    table: RankTable<'_>,
    seq: &[u32],
    start: usize,
    mut render: impl FnMut(u32, Meta) -> Result<(), E>,
) -> Result<usize, E> {
    let mut at = start;
    loop {
        let rank = seq[at];
        render(
            table.symbols[rank as usize],
            Meta::from_bits(table.meta[rank as usize]),
        )?;
        at += 1;
        if rank == table.term {
            return Ok(at);
        }
    }
}

/// Every line of a run ranked, in final order and measured, before any line
/// is spelled for output, with the two line buffers the ordering used.
pub(super) struct Ordered<Id> {
    pub(super) symbols: Symbols<Id>,
    pub(super) ranked: Ranked,
    pub(super) lines: Lines,
    /// The rank of `.\n`.
    pub(super) term: u32,
    /// The document's length in bytes.
    pub(super) total: usize,
    /// The longest line in bytes.
    pub(super) longest: usize,
    pub(super) buffers: [String; 2],
}

impl<Id: Copy + Eq + std::hash::Hash> Ordered<Id> {
    pub(super) fn release<S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), StorageError> {
        for buffer in self.buffers {
            memory.release_string(buffer)?;
        }
        self.lines.release(memory)?;
        self.ranked.release(memory)?;
        self.symbols.release(memory)
    }
}

/// What spelling an ordered document again needs, kept after its run: the
/// symbol data, the rank table and every line as its rank sequence, back to
/// back in document order with irregular lines already placed. No text of the
/// document is kept except the rewritten literals the symbol data holds.
///
/// Every vector is reserved at its exact length, so its bytes are
/// `4W + (I + 8)S + 16(G + R) + A` for `W` rank words, `S` symbols, `I` the
/// size of `Id`, `G` symbols of [`LONG`] bytes or more, `R` rewritten
/// literals and `A` bytes of their text.
pub(super) struct Retained<Id> {
    text: SymbolText<Id>,
    rank_symbols: Vec<u32>,
    rank_meta: Vec<u32>,
    ranks: Vec<u32>,
    term: u32,
    total: usize,
    longest: usize,
    lines: usize,
}

impl<Id: Copy> Retained<Id> {
    /// No lines and no symbols: the canonical form of an empty selection.
    pub(super) const fn empty() -> Self {
        Self {
            text: SymbolText::new(),
            rank_symbols: Vec::new(),
            rank_meta: Vec::new(),
            ranks: Vec::new(),
            term: 0,
            total: 0,
            longest: 0,
            lines: 0,
        }
    }

    /// Copy what spelling `ordered` again needs into `memory`'s account.
    ///
    /// # Errors
    /// The first admission or allocation refusal; what was copied is dropped
    /// and its admission is not returned, so the account is dropped with it.
    pub(super) fn capture<S: Admission + ?Sized>(
        ordered: &Ordered<Id>,
        memory: &mut Memory<'_, S>,
    ) -> Result<Self, StorageError> {
        let Ordered {
            symbols,
            ranked,
            lines: ordered_lines,
            term,
            total,
            longest,
            ..
        } = ordered;
        let seq = &ordered_lines.seq;
        let line_end = |start: usize| {
            let mut at = start;
            while seq[at] != *term {
                at += 1;
            }
            at + 1
        };
        let mut words = 0usize;
        let mut lines = 0usize;
        for start in ordered_lines.merged() {
            words = words
                .checked_add(line_end(start) - start)
                .ok_or(StorageError::SizeOverflow)?;
            lines += 1;
        }
        let mut ranks = Vec::new();
        memory.reserve(&mut ranks, words)?;
        for start in ordered_lines.merged() {
            // Exactly `words` were reserved, so no push below grows the buffer.
            ranks.extend_from_slice(&seq[start..line_end(start)]);
        }
        Ok(Self {
            text: symbols.text.copy_exact(memory)?,
            rank_symbols: memory.collect(ranked.symbols.iter().copied())?,
            rank_meta: memory.collect(ranked.meta.iter().copied())?,
            ranks,
            term: *term,
            total: *total,
            longest: *longest,
            lines,
        })
    }

    /// The symbol data a line is spelled from.
    pub(super) fn spelling(&self) -> Spelling<'_, Id> {
        self.text.spelling()
    }

    pub(super) fn table(&self) -> RankTable<'_> {
        RankTable {
            symbols: &self.rank_symbols,
            meta: &self.rank_meta,
            term: self.term,
        }
    }

    /// Every line's rank sequence in document order, each ending in the
    /// terminator rank.
    pub(super) fn ranks(&self) -> &[u32] {
        &self.ranks
    }

    /// The canonical document's length in bytes.
    pub(super) const fn total(&self) -> usize {
        self.total
    }

    /// The longest canonical line in bytes.
    pub(super) const fn longest(&self) -> usize {
        self.longest
    }

    /// The number of canonical lines.
    pub(super) const fn lines(&self) -> usize {
        self.lines
    }
}

/// A tied run of at most this many symbols is settled by the comparator; a
/// longer one is offered to the refinement first.
const REFINE_RUN: usize = 8;

/// A run this short is ordered by insertion; a longer one by a radix pass.
const RADIX_RUN: usize = 64;

/// Order `heads` by their keys, bytewise, in place.
///
/// An in-place most-significant-byte radix sort (an "American flag" sort): each
/// pass counts the byte at one depth of a range, moves every entry to its
/// bucket by cycles of swaps, and leaves each bucket to be ordered by the next
/// byte. A byte every entry of a range agrees on is skipped without moving
/// anything, which is the common case for spellings that share a long prefix,
/// and a short range is ordered by insertion. A pass costs a count and a move
/// per entry instead of `log n` comparisons of keys. Entries with equal keys end
/// in no particular order, as with any unstable sort, and the caller orders them
/// by what the key does not hold.
///
/// Pending ranges are held in a work list, not on the machine stack, so the
/// keys of an input cannot deepen the stack; past the inline entries, the list
/// is admitted through `memory` and released before this returns, whether it
/// succeeds or is refused.
///
/// # Errors
/// The refusal to admit the pending ranges.
fn sort_heads<S: Admission + ?Sized>(
    heads: &mut [Head],
    memory: &mut Memory<'_, S>,
) -> Result<(), StorageError> {
    let mut pending: WorkList<(usize, usize, usize), 128> = WorkList::new();
    let mut next_range = Some((0, heads.len(), 0));
    while let Some((start, len, mut depth)) = next_range.take().or_else(|| pending.pop()) {
        let range = &mut heads[start..start + len];
        // Skip the bytes every entry agrees on.
        let counts = loop {
            if depth >= HEAD || range.len() < 2 {
                break None;
            }
            if range.len() <= RADIX_RUN {
                for at in 1..range.len() {
                    let mut to = at;
                    while to > 0 && range[to - 1].0[depth..] > range[to].0[depth..] {
                        range.swap(to - 1, to);
                        to -= 1;
                    }
                }
                break None;
            }
            let mut counts = [0_usize; 256];
            for head in &*range {
                counts[usize::from(head.0[depth])] += 1;
            }
            if counts[usize::from(range[0].0[depth])] == range.len() {
                depth += 1;
                continue;
            }
            break Some(counts);
        };
        let Some(counts) = counts else {
            continue;
        };
        let mut starts = [0_usize; 256];
        let mut total = 0;
        for (bucket_start, count) in starts.iter_mut().zip(&counts) {
            *bucket_start = total;
            total += count;
        }
        let mut next = starts;
        for bucket in 0..256 {
            let end = starts[bucket] + counts[bucket];
            while next[bucket] < end {
                let target = usize::from(range[next[bucket]].0[depth]);
                if target == bucket {
                    next[bucket] += 1;
                } else {
                    range.swap(next[bucket], next[target]);
                    next[target] += 1;
                }
            }
        }
        for bucket in 0..256 {
            if counts[bucket] > 1 {
                let range = (start + starts[bucket], counts[bucket], depth + 1);
                if let Err(refused) = pending.try_push_admitted(range, memory) {
                    pending.release_admitted(memory)?;
                    return Err(refused);
                }
            }
        }
    }
    pending.release_admitted(memory)
}

/// How many leading heads share the first one's key.
fn equal_key_run(heads: &[Head]) -> usize {
    let key = heads[0].0;
    heads.iter().take_while(|head| head.0 == key).count()
}

/// Order a run of symbols whose keys tie by `compare`, which may fail.
fn sort_tied<Id: Copy + Eq + std::hash::Hash, E, S: Admission + ?Sized>(
    symbols: &Symbols<Id>,
    memory: &mut Memory<'_, S>,
    run: &mut [Head],
    compare: &mut impl FnMut(&Symbols<Id>, &mut Memory<'_, S>, u32, u32) -> Result<Ordering, E>,
) -> Result<(), E> {
    match run {
        [] | [_] => return Ok(()),
        // The common tie is one pair: one comparison and a swap.
        [first, second] => {
            if first.1 != second.1
                && compare(symbols, memory, first.1, second.1)? == Ordering::Greater
            {
                std::mem::swap(first, second);
            }
            return Ok(());
        }
        _ => {}
    }
    try_sort_unstable_by(run, |a, b| {
        if a.1 == b.1 {
            return Ok(Ordering::Equal);
        }
        compare(symbols, memory, a.1, b.1)
    })
}

/// Order all symbols by their text and give equal text one dense rank.
///
/// `heads` holds every symbol's head key (see [`head_keys`]). They are ordered
/// by key with the radix sort of [`sort_heads`], which sees only that total,
/// infallible order. Each run of equal keys is then ordered by `compare`, which
/// orders two symbols by their full text and may fail, through the fallible
/// sort, so a failure is returned as it was met. Only two symbols
/// of equal keys are compared again when equal text is grouped. The head keys
/// are released before this returns.
///
/// A run of more than [`REFINE_RUN`] tied keys is first offered to `refine`,
/// which may replace the keys of the run, in place, by keys that order it
/// further and returns whether it did; what still ties afterwards is ordered by
/// `compare`.
///
/// On return each symbol's
/// entry in `symbols` is its rank, and the result lists, per rank, the symbol that
/// stands for it. The order of writes matters: a symbol's packed metadata is read
/// by `compare` until the comparison of that symbol with its successor has
/// returned, so a rank is written only after that comparison. A symbol that
/// `compare` reads is therefore never one that already holds a rank.
///
/// # Errors
/// The first failure of `compare` or of admitting the working arrays.
pub(super) fn rank<
    Id: Copy + Eq + std::hash::Hash,
    E: From<StorageError>,
    S: Admission + ?Sized,
>(
    symbols: &mut Symbols<Id>,
    memory: &mut Memory<'_, S>,
    mut heads: Vec<Head>,
    mut compare: impl FnMut(&Symbols<Id>, &mut Memory<'_, S>, u32, u32) -> Result<Ordering, E>,
    mut refine: impl FnMut(&Symbols<Id>, &mut Memory<'_, S>, &mut [Head]) -> Result<bool, E>,
) -> Result<Ranked, E> {
    let count = symbols.count();
    debug_assert_eq!(heads.len(), count, "every symbol has a head key");
    sort_heads(&mut heads, memory)?;
    let mut start = 0;
    while start < heads.len() {
        let end = start + equal_key_run(&heads[start..]);
        if end - start > REFINE_RUN && refine(symbols, memory, &mut heads[start..end])? {
            // The run shares its head, so `refine` replaced each key by one that
            // orders the run; what still ties is settled by `compare` below.
            sort_heads(&mut heads[start..end], memory)?;
            let mut at = start;
            while at < end {
                let stop = at + equal_key_run(&heads[at..end]);
                sort_tied(symbols, memory, &mut heads[at..stop], &mut compare)?;
                at = stop;
            }
        } else {
            sort_tied(symbols, memory, &mut heads[start..end], &mut compare)?;
        }
        start = end;
    }
    let mut order: Vec<u32> = Vec::new();
    memory.reserve(&mut order, count)?;
    let mut meta: Vec<u32> = Vec::new();
    memory.reserve(&mut meta, count)?;
    let mut rank = 0usize;
    let mut starts_group = true;
    for at in 0..heads.len() {
        let (key, symbol) = heads[at];
        if starts_group {
            meta.push(symbols.meta[symbol as usize]);
            order.push(symbol);
        }
        // Different keys are different spellings; only equal keys are read.
        let same_as_next = match heads.get(at + 1) {
            Some(&(next_key, next)) if next_key == key => {
                compare(symbols, memory, symbol, next)? == Ordering::Equal
            }
            _ => false,
        };
        symbols.meta[symbol as usize] =
            u32::try_from(rank).map_err(|_| StorageError::SizeOverflow)?;
        starts_group = !same_as_next;
        if !same_as_next {
            rank += 1;
        }
    }
    memory.release_vec(heads)?;
    Ok(Ranked {
        symbols: order,
        meta,
    })
}

/// Every line of the run as a sequence of symbols, each line ending in [`TERM`].
pub(super) struct Lines {
    /// All symbol sequences, back to back; ranks after [`Self::remap`].
    pub(super) seq: Vec<u32>,
    /// Where each regular line starts in `seq`.
    pub(super) starts: Vec<usize>,
    /// Where each irregular line starts in `seq`, and the index of the regular
    /// line it precedes once placed.
    pub(super) irregular: Vec<(usize, usize)>,
}

impl Lines {
    pub(super) const fn new() -> Self {
        Self {
            seq: Vec::new(),
            starts: Vec::new(),
            irregular: Vec::new(),
        }
    }

    /// Replace each symbol by its rank.
    pub(super) fn remap<Id>(&mut self, symbols: &Symbols<Id>) {
        for entry in &mut self.seq {
            *entry = symbols.meta[*entry as usize];
        }
    }

    /// Sort the regular lines by rank sequence and drop duplicates. Ranks tie
    /// exactly for equal text, so this is the byte order of the lines.
    pub(super) fn order_regular(&mut self, term: u32) {
        let seq = &self.seq;
        self.starts
            .sort_unstable_by(|&a, &b| compare_ranks(seq, a, b, term));
        self.starts
            .dedup_by(|b, a| compare_ranks(seq, *a, *b, term) == Ordering::Equal);
    }

    /// The bytes of every line, summed over the regular lines and the placed
    /// irregular ones, with the longest line.
    pub(super) fn measure(
        &self,
        term: u32,
        mut len_of: impl FnMut(u32) -> usize,
    ) -> Result<(usize, usize), StorageError> {
        let mut total = 0usize;
        let mut longest = 0usize;
        let starts = self.starts.iter().copied();
        let irregular = self.irregular.iter().map(|&(start, _)| start);
        for start in starts.chain(irregular) {
            let mut bytes = 0usize;
            let mut at = start;
            loop {
                let rank = self.seq[at];
                bytes = bytes
                    .checked_add(len_of(rank))
                    .ok_or(StorageError::SizeOverflow)?;
                if rank == term {
                    break;
                }
                at += 1;
            }
            total = total.checked_add(bytes).ok_or(StorageError::SizeOverflow)?;
            longest = longest.max(bytes);
        }
        Ok((total, longest))
    }

    /// Order the irregular lines by their bytes, drop duplicates, and place each
    /// among the regular lines: a line byte-equal to a regular one is dropped,
    /// every other records the index of the regular line it precedes.
    ///
    /// `render` writes one line's bytes at the end of the buffer it is given.
    ///
    /// # Errors
    /// The first failure of `render`.
    pub(super) fn place_irregular<E>(
        &mut self,
        first: &mut String,
        second: &mut String,
        mut render: impl FnMut(&[u32], usize, &mut String) -> Result<(), E>,
    ) -> Result<(), E> {
        let seq = &self.seq;
        let mut same = |a: &(usize, usize), b: &(usize, usize)| -> Result<Ordering, E> {
            first.clear();
            second.clear();
            render(seq, a.0, first)?;
            render(seq, b.0, second)?;
            Ok(first.as_bytes().cmp(second.as_bytes()))
        };
        try_sort_unstable_by(&mut self.irregular, &mut same)?;
        try_dedup_by(&mut self.irregular, |a, b| {
            same(a, b).map(|order| order == Ordering::Equal)
        })?;
        let mut kept = 0;
        for read in 0..self.irregular.len() {
            let line = self.irregular[read];
            let (mut low, mut high) = (0, self.starts.len());
            let mut equal = false;
            while low < high {
                let mid = low + (high - low) / 2;
                same(&(self.starts[mid], 0), &line).map(|order| match order {
                    Ordering::Less => low = mid + 1,
                    Ordering::Greater => high = mid,
                    Ordering::Equal => {
                        equal = true;
                        high = low;
                    }
                })?;
            }
            if !equal {
                self.irregular[kept] = (line.0, low);
                kept += 1;
            }
        }
        self.irregular.truncate(kept);
        Ok(())
    }

    /// The line starts in document order: each irregular line before the regular
    /// line it was placed ahead of.
    pub(super) fn merged(&self) -> impl Iterator<Item = usize> + '_ {
        let mut irregular = self.irregular.iter().peekable();
        let mut index = 0;
        std::iter::from_fn(move || {
            if let Some(&&(start, before)) = irregular.peek()
                && before <= index
            {
                irregular.next();
                return Some(start);
            }
            let start = self.starts.get(index).copied()?;
            index += 1;
            Some(start)
        })
    }

    pub(super) fn release<S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
    ) -> Result<(), StorageError> {
        memory.release_vec(self.seq)?;
        memory.release_vec(self.starts)?;
        memory.release_vec(self.irregular)
    }
}

/// Compare two rank sequences that each end at the `term` rank.
fn compare_ranks(seq: &[u32], a: usize, b: usize, term: u32) -> Ordering {
    let (mut left, mut right) = (a, b);
    loop {
        let (x, y) = (seq[left], seq[right]);
        if x != y {
            return x.cmp(&y);
        }
        if x == term {
            return Ordering::Equal;
        }
        left += 1;
        right += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_keeps_every_field_and_marks_a_long_length_at_the_boundary() {
        for (len, long) in [(0, false), (5, false), (LONG as usize - 1, false)] {
            let meta = Meta::new(len, Kind::Literal, true, false, true);
            assert_eq!(meta.len_field() as usize, len);
            assert_eq!(meta.len_field() == LONG, long);
            assert_eq!(meta.kind(), Kind::Literal);
            assert!(meta.clean() && !meta.arena() && meta.aligned());
        }
        for len in [LONG as usize, LONG as usize + 1, usize::MAX] {
            let meta = Meta::new(len, Kind::Iri, false, true, false);
            assert_eq!(meta.len_field(), LONG, "length {len} is kept aside");
            assert_eq!(meta.kind(), Kind::Iri);
            assert!(!meta.clean() && meta.arena() && !meta.aligned());
        }
    }

    #[test]
    fn symbols_beyond_thirty_two_bits_are_refused_and_the_last_one_is_numbered() {
        let last = usize::try_from(u32::MAX - FIRST_LEAF).unwrap();
        assert_eq!(symbol_number(0), Ok(FIRST_LEAF));
        assert_eq!(symbol_number(last), Ok(u32::MAX));
        assert_eq!(symbol_number(last + 1), Err(StorageError::SizeOverflow));
    }

    fn one_token(text: &str) -> bool {
        is_one_token(text.as_bytes())
    }

    /// The one-pass alignment checks equal the reference tokenizer on every byte
    /// string up to six bytes over the bytes that steer it (quote, backslash,
    /// space, newline) and two ordinary ones, both for a whole symbol and for a
    /// leaf whose space is implied. It protects the alignment bit, which decides
    /// whether a line is ordered by ranks or by its bytes.
    #[test]
    fn the_one_pass_alignment_check_equals_the_reference_tokenizer() {
        const ALPHABET: [u8; 6] = *b"\"\\ \na@";
        let mut checked = 0;
        for len in 0..=6_u32 {
            for mut code in 0..ALPHABET.len().pow(len) {
                let mut bytes = Vec::new();
                for _ in 0..len {
                    bytes.push(ALPHABET[code % ALPHABET.len()]);
                    code /= ALPHABET.len();
                }
                assert_eq!(
                    is_one_token(&bytes),
                    reference_is_one_token(&bytes),
                    "{bytes:?}"
                );
                let mut spaced = bytes.clone();
                spaced.push(b' ');
                assert_eq!(
                    leaf_is_one_token(&bytes),
                    reference_is_one_token(&spaced),
                    "{bytes:?} and its space"
                );
                checked += 1;
            }
        }
        assert_eq!(checked, (0..=6).map(|len| 6_usize.pow(len)).sum::<usize>());
    }

    #[test]
    fn a_symbol_is_one_token_unless_a_tag_holds_a_space_or_newline() {
        assert!(one_token("<http://e/a> "));
        assert!(one_token("\"x\"@en "));
        assert!(one_token("\"x\"@ "));
        assert!(one_token("\"a b\"^^<http://e/d> "));
        assert!(one_token("\"x\\\" y\" "));
        assert!(one_token(".\n"));
        assert!(one_token("<<( "));
        assert!(!one_token("\"x\"@en US "));
        assert!(!one_token("\"x\"@en <http://e/g> "));
        assert!(!one_token("\"x\"@en.\n "));
        // A stray quote in a tag cannot make the tokenizer span the next symbol.
        assert!(one_token("\"x\"@a\"b "));
    }
    /// The bracketed comparison equals comparing `x + ">"` with `y + ">"` byte
    /// by byte, on every pair of strings up to four bytes over bytes on both
    /// sides of `>` and `>` itself, so pairs share prefixes and one is often a
    /// prefix of the other. It protects the order of clean IRIs, which are
    /// compared without writing their closing brackets.
    #[test]
    fn the_bracketed_comparison_equals_comparing_with_the_bracket_written() {
        const ALPHABET: [u8; 5] = *b"/=>?a";
        let mut strings = Vec::new();
        for len in 0..=4_u32 {
            for mut code in 0..ALPHABET.len().pow(len) {
                let mut bytes = Vec::new();
                for _ in 0..len {
                    bytes.push(ALPHABET[code % ALPHABET.len()]);
                    code /= ALPHABET.len();
                }
                strings.push(bytes);
            }
        }
        let (mut prefixes, mut pairs) = (0, 0);
        for x in &strings {
            for y in &strings {
                let written = |bytes: &[u8]| [bytes, b">"].concat();
                assert_eq!(
                    cmp_bracketed(x, y),
                    written(x).cmp(&written(y)),
                    "{x:?} {y:?}"
                );
                prefixes += usize::from(x.len() < y.len() && y.starts_with(x));
                pairs += 1;
            }
        }
        assert_eq!(pairs, 781 * 781);
        assert!(prefixes > 1000, "proper prefixes are compared ({prefixes})");
    }

    /// A clean IRI's key, built without writing the brackets and the space, is
    /// the key of its written spelling for every length around the head, so
    /// the closing bracket and the space land where the spelling puts them.
    #[test]
    fn a_clean_iri_key_equals_the_key_of_its_written_spelling() {
        for len in 0..=HEAD + 2 {
            let iri = "i".repeat(len);
            let spelled = format!("<{iri}> ");
            assert_eq!(
                bracketed_head_key(iri.as_bytes()),
                head_key(spelled.as_bytes()),
                "an IRI of {len} bytes"
            );
        }
    }

    /// A key taken `offset` bytes into a clean IRI's spelling equals the key of
    /// that spelling's remainder, for every length and offset around the head
    /// and past the spelling's end, so a refined run is ordered as the written
    /// spellings are.
    #[test]
    fn a_clean_iri_key_at_an_offset_equals_the_key_of_the_written_remainder() {
        for len in 0..=2 * HEAD + 4 {
            let iri: String = (0..len)
                .map(|at| char::from(b'a' + (at % 26) as u8))
                .collect();
            let spelled = format!("<{iri}> ");
            for offset in 0..=spelled.len() + HEAD {
                let rest = spelled.as_bytes().get(offset..).unwrap_or_default();
                assert_eq!(
                    bracketed_key_at(iri.as_bytes(), offset),
                    head_key(rest),
                    "an IRI of {len} bytes at offset {offset}"
                );
            }
        }
    }

    /// The radix ordering of head keys equals the bytewise order of the keys and
    /// keeps every entry, on runs below and above the insertion cutoff, keys that
    /// share a long prefix or differ only in their last byte, and heavy
    /// duplication. It protects the order every rank is built on.
    #[test]
    fn the_radix_ordering_of_head_keys_equals_the_bytewise_order() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for (count, shared, alphabet) in [
            (0, 0, 2),
            (1, 0, 2),
            (RADIX_RUN, 5, 3),
            (RADIX_RUN + 1, 5, 3),
            (5_000, 0, 256),
            (5_000, 23, 10),
            (5_000, 31, 2),
            (5_000, 32, 2),
            (20_000, 9, 4),
        ] {
            let mut heads: Vec<Head> = (0..count)
                .map(|symbol| {
                    let mut key = [b'p'; HEAD];
                    for byte in &mut key[shared..] {
                        *byte = u8::try_from(next() % alphabet).unwrap();
                    }
                    (key, u32::try_from(symbol).unwrap())
                })
                .collect();
            let mut expected: Vec<[u8; HEAD]> = heads.iter().map(|head| head.0).collect();
            expected.sort_unstable();
            let mut resident = purrdf_lex::allocation::Resident;
            sort_heads(&mut heads, &mut Memory::new(&mut resident)).unwrap();
            assert_eq!(
                heads.iter().map(|head| head.0).collect::<Vec<_>>(),
                expected,
                "{count} keys sharing {shared} bytes over {alphabet} values"
            );
            let mut symbols: Vec<u32> = heads.iter().map(|head| head.1).collect();
            symbols.sort_unstable();
            assert!(
                symbols.iter().copied().eq(0..u32::try_from(count).unwrap()),
                "every entry is kept once"
            );
        }
    }

    /// Rank `leaves` (each spelled with its trailing space) after the six fixed
    /// symbols, comparing full spellings; the ranks in symbol order, and how
    /// many comparisons ranking made.
    fn rank_spellings(leaves: &[&[u8]]) -> (Vec<u32>, usize) {
        let fixed: [&[u8]; 6] = [b"<<( ", b")>> ", b".\n", b"<r> ", b"<s> ", b"<t> "];
        let mut spellings: Vec<Vec<u8>> = fixed.iter().map(|text| text.to_vec()).collect();
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = Memory::new(&mut resident);
        let mut symbols = Symbols::<u32>::new();
        for text in fixed {
            symbols
                .push_fixed(text.len(), false, true, &mut memory)
                .unwrap();
        }
        for (at, text) in leaves.iter().enumerate() {
            let body = std::str::from_utf8(text).unwrap();
            let id = u32::try_from(at).unwrap();
            symbols
                .push_leaf(id, Kind::Literal, false, false, body, &mut memory)
                .unwrap();
            spellings.push([*text, b" "].concat());
        }
        let heads = head_keys::<u32, StorageError, _>(&symbols, &mut memory, |_, _, symbol| {
            Ok(head_key(&spellings[symbol as usize]))
        })
        .unwrap();
        let mut compares = 0;
        rank::<u32, StorageError, _>(
            &mut symbols,
            &mut memory,
            heads,
            |_, _, a, b| {
                compares += 1;
                Ok(spellings[a as usize].cmp(&spellings[b as usize]))
            },
            |_, _, _| Ok(false),
        )
        .unwrap();
        let ranks = (0..u32::try_from(spellings.len()).unwrap())
            .map(|symbol| symbols.rank_of(symbol))
            .collect();
        let mut distinct = spellings.clone();
        distinct.sort_unstable();
        distinct.dedup();
        for (symbol, spelling) in spellings.iter().enumerate() {
            let rank = symbols.rank_of(u32::try_from(symbol).unwrap());
            assert_eq!(
                &distinct[rank as usize], spelling,
                "symbol {symbol} ranks where its spelling sorts"
            );
        }
        (ranks, compares)
    }

    /// When every leaf shares its first 40 bytes, every head key ties and the
    /// refinement by full spelling decides the whole order; the result is still
    /// the bytewise order of the spellings. It protects ranking on data whose
    /// symbols differ only past the head.
    #[test]
    fn ranking_equals_the_text_order_when_every_head_key_ties() {
        let shared = "\"".to_owned() + &"p".repeat(40);
        let mut leaves: Vec<Vec<u8>> = Vec::new();
        for tail in [
            "\"", "a\"", "\" ", "\"@en", "b\"", "a\"", "\"^^<x>", "\\\"\"",
        ] {
            leaves.push(format!("{shared}{tail}").into_bytes());
        }
        let borrowed: Vec<&[u8]> = leaves.iter().map(Vec::as_slice).collect();
        let (_, compares) = rank_spellings(&borrowed);
        assert!(
            compares >= leaves.len() - 1,
            "the refinement compares the tied leaves ({compares})"
        );
    }

    /// Spellings shorter than the head, one a prefix of another and one holding
    /// a zero byte beside the padding, rank in bytewise order with no comparison:
    /// different keys already decide them. It protects the zero padding.
    #[test]
    fn short_spellings_rank_by_their_padded_keys() {
        let leaves: [&[u8]; 8] = [b"<a", b"<ab", b"x", b"x ", b"x\0", b"", b"<a>", b"\"x\""];
        let (ranks, compares) = rank_spellings(&leaves);
        assert_eq!(compares, 0, "no two of these keys tie");
        let mut sorted = ranks.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), ranks.len(), "every spelling is distinct");
    }

    /// Ranking is dense and never lets the comparison read a rank as if it were
    /// packed meta: equal texts of different view terms share one rank, ranks
    /// follow the text order with no gaps, and each rank keeps the meta of the
    /// symbols it stands for. It protects the shared meta array that holds a
    /// symbol's packed bits before its rank and its rank afterwards.
    #[test]
    fn ranking_is_dense_and_the_comparison_only_reads_unranked_meta() {
        let texts = [
            "<<( ",
            ")>> ",
            ".\n",
            "<r> ",
            "<r> ",
            "<a> ",
            "<a> ",
            "<b c> ",
            "\"x\" ",
            "\"x\"@en ",
            "<a> ",
            "_:c14n1 ",
            "<b> ",
        ];
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = Memory::new(&mut resident);
        let mut symbols = Symbols::<u32>::new();
        let mut original = Vec::new();
        for (at, text) in texts.iter().enumerate() {
            let clean = (text.starts_with('<') && !text.contains(' ')) || at < 6;
            if at < usize::try_from(FIRST_LEAF).unwrap() {
                symbols
                    .push_fixed(text.len(), clean, true, &mut memory)
                    .unwrap();
                original.push(symbols.meta_of(u32::try_from(at).unwrap()).bits());
            } else {
                let id = u32::try_from(at).unwrap();
                let body = &text[..text.len() - 1];
                let kind = if body.starts_with('<') {
                    Kind::Iri
                } else {
                    Kind::Literal
                };
                let (symbol, meta) = symbols
                    .push_leaf(id, kind, clean, false, body, &mut memory)
                    .unwrap();
                assert_eq!(symbol as usize, at);
                original.push(meta.bits());
            }
        }
        let mut ranked_reads = 0_usize;
        let heads = head_keys::<u32, StorageError, _>(&symbols, &mut memory, |_, _, symbol| {
            Ok(head_key(texts[symbol as usize].as_bytes()))
        })
        .unwrap();
        let ranked = rank::<u32, StorageError, _>(
            &mut symbols,
            &mut memory,
            heads,
            |s, _, a, b| {
                for symbol in [a, b] {
                    assert_eq!(
                        s.meta_of(symbol).bits(),
                        original[symbol as usize],
                        "symbol {symbol} was compared after its rank was written"
                    );
                    ranked_reads += 1;
                }
                Ok(texts[a as usize].cmp(texts[b as usize]))
            },
            |_, _, _| Ok(false),
        )
        .unwrap();
        assert!(ranked_reads > 0);
        let mut distinct: Vec<&str> = texts.to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(ranked.symbols.len(), distinct.len(), "ranks are dense");
        assert_eq!(ranked.meta.len(), distinct.len());
        for (at, text) in texts.iter().enumerate() {
            let rank = symbols.rank_of(u32::try_from(at).unwrap()) as usize;
            assert_eq!(distinct[rank], *text, "rank order is text order");
            assert_eq!(
                ranked.meta[rank], original[ranked.symbols[rank] as usize],
                "a rank keeps the meta of the symbols it stands for"
            );
        }
    }
}
