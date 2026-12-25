// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! BLAKE3 hashing, keyed hashing, key derivation and extendable output (§2.1–2.6).
//!
//! PurRDF's content identities use unkeyed mode and its first 32 output bytes.
//! Input is limited by the specification to fewer than 2^64 bytes. Tree
//! storage is bounded; neither streaming nor one-shot hashing allocates.

use crate::dispatch::Backend as _;

pub(crate) const IV: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];
/// Execution paths used by conformance tests and performance measurements.
/// Every path implements the same three BLAKE3 modes and output stream.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// Scalar 32-bit arithmetic, including 32-bit and baseline wasm targets.
    Portable,
    /// Four chunks and four quarter rounds on baseline x86-64 SSE2.
    Sse2,
    /// SSE2 chunk batching and SSSE3 byte rotations for single blocks.
    Ssse3,
    /// Eight chunks in AVX2 lanes, without requiring AVX-512.
    Avx2,
    /// Sixteen chunks with AVX-512F, and single blocks with AVX-512F/VL.
    Avx512,
    /// Four chunks on little-endian `AArch64` NEON.
    Neon,
    /// Four chunks on wasm SIMD128.
    Wasm128,
}
impl crate::dispatch::Backend for Backend {
    const ALL: &'static [Self] = &[
        Self::Avx512,
        Self::Avx2,
        Self::Ssse3,
        Self::Sse2,
        Self::Neon,
        Self::Wasm128,
        Self::Portable,
    ];

    fn is_available(self) -> bool {
        match self {
            Self::Portable => true,
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            Self::Sse2 => std::is_x86_feature_detected!("sse2"),
            #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
            Self::Sse2 => false,
            Self::Neon => cfg!(all(
                target_arch = "aarch64",
                target_feature = "neon",
                target_endian = "little"
            )),
            Self::Wasm128 => cfg!(all(target_arch = "wasm32", target_feature = "simd128")),
            #[cfg(target_arch = "x86_64")]
            Self::Ssse3 => std::is_x86_feature_detected!("ssse3"),
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => std::is_x86_feature_detected!("avx2"),
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => {
                std::is_x86_feature_detected!("avx512f")
                    && std::is_x86_feature_detected!("avx512vl")
            }
            #[cfg(not(target_arch = "x86_64"))]
            Self::Ssse3 | Self::Avx2 | Self::Avx512 => false,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Portable => "portable",
            Self::Sse2 => "sse2",
            Self::Ssse3 => "ssse3",
            Self::Avx2 => "avx2",
            Self::Avx512 => "avx512",
            Self::Neon => "neon",
            Self::Wasm128 => "simd128",
        }
    }
}

impl Backend {
    /// Hash on this path, or return `None` if the path cannot execute here.
    #[inline]
    pub fn hash(self, data: &[u8]) -> Option<Hash> {
        self.is_available().then(|| hash_on(data, self, Mode::HASH))
    }
    /// A stream pinned to this backend, if available.
    pub fn hasher(self) -> Option<Hasher> {
        self.is_available().then(|| Streaming::on(self))
    }
    /// A compact record stream pinned to this backend, if available.
    pub fn record_hasher(self) -> Option<RecordHasher> {
        self.is_available().then(|| Streaming::on(self))
    }
    /// A stream with the specified buffer size, pinned to this backend.
    pub fn streaming<const BUFFER: usize>(self) -> Option<Streaming<BUFFER>> {
        self.is_available().then(|| Streaming::on(self))
    }
    /// A keyed stream pinned to this backend, if available.
    pub fn keyed_streaming<const BUFFER: usize>(self, key: &[u8; 32]) -> Option<Streaming<BUFFER>> {
        self.streaming().map(|mut stream| {
            stream.mode = Mode::keyed(key, KEYED_HASH);
            stream
        })
    }
    /// A key-derivation stream pinned to this backend, including context hashing.
    pub fn derive_key_streaming<const BUFFER: usize>(
        self,
        context: &str,
    ) -> Option<Streaming<BUFFER>> {
        self.streaming().map(|mut stream| {
            stream.mode = Mode::derive(context, Some(self));
            stream
        })
    }
    #[inline]
    fn compress<const OUTPUT: usize>(
        self,
        cv: [u32; 8],
        words: &[u32; 16],
        counter: u64,
        length: u32,
        flags: u32,
    ) -> [u32; OUTPUT] {
        if self == Self::Portable {
            compress_portable(cv, words, counter, length, flags)
        } else {
            crate::arch::blake3_compress_on(self, cv, words, counter, length, flags)
                .expect("backend availability was checked at construction")
        }
    }
}

/// The initial chaining value and domain for every compression in a mode.
#[derive(Clone, Copy)]
pub(crate) struct Mode {
    pub(crate) key: [u32; 8],
    pub(crate) flags: u32,
}
impl Mode {
    const HASH: Self = Self { key: IV, flags: 0 };
    fn keyed(key: &[u8; 32], flags: u32) -> Self {
        Self {
            key: cv_words(key),
            flags,
        }
    }
    fn derive(context: &str, forced_backend: Option<Backend>) -> Self {
        let context_mode = Self {
            key: IV,
            flags: DERIVE_KEY_CONTEXT,
        };
        // Default contexts use the ordinary one-shot dispatcher. Explicit
        // backend streams keep their named kernel for every context block.
        let context_key = match forced_backend {
            Some(backend) => hash_on(context.as_bytes(), backend, context_mode),
            None => hash_mode(context.as_bytes(), &context_mode),
        };
        Self::keyed(context_key.as_bytes(), DERIVE_KEY_MATERIAL)
    }
}

pub(crate) const START: u32 = 1;
pub(crate) const END: u32 = 2;
pub(crate) const PARENT: u32 = 4;
pub(crate) const ROOT: u32 = 8;
pub(crate) const CHUNK: usize = 1024;
const KEYED_HASH: u32 = 16;
const DERIVE_KEY_CONTEXT: u32 = 32;
const DERIVE_KEY_MATERIAL: u32 = 64;

const fn schedules() -> [[usize; 16]; 7] {
    let permutation = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];
    let mut out = [[0; 16]; 7];
    let mut i = 0;
    while i < 16 {
        out[0][i] = i;
        i += 1;
    }
    let mut round = 1;
    while round < 7 {
        i = 0;
        while i < 16 {
            out[round][i] = out[round - 1][permutation[i]];
            i += 1;
        }
        round += 1;
    }
    out
}
pub(crate) const SCHEDULE: [[usize; 16]; 7] = schedules();

#[inline]
fn rotate<const N: u32>(value: u32) -> u32 {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        crate::arch::blake3_x86::rotate::<N>(value)
    }
    #[cfg(not(all(target_arch = "x86_64", not(miri))))]
    {
        value.rotate_right(N)
    }
}

pub(crate) fn compress_portable<const OUTPUT: usize>(
    cv: [u32; 8],
    words: &[u32; 16],
    counter: u64,
    length: u32,
    flags: u32,
) -> [u32; OUTPUT] {
    const {
        assert!(OUTPUT == 8 || OUTPUT == 16);
    }
    let mut v = [0; 16];
    v[..8].copy_from_slice(&cv);
    v[8..12].copy_from_slice(&IV[..4]);
    v[12] = counter as u32;
    v[13] = (counter >> 32) as u32;
    v[14] = length;
    v[15] = flags;
    macro_rules! mix {
        ($a:expr,$b:expr,$c:expr,$d:expr,$x:expr,$y:expr) => {{
            v[$a] = v[$a].wrapping_add(v[$b]).wrapping_add($x);
            v[$d] = rotate::<16>(v[$d] ^ v[$a]);
            v[$c] = v[$c].wrapping_add(v[$d]);
            v[$b] = rotate::<12>(v[$b] ^ v[$c]);
            v[$a] = v[$a].wrapping_add(v[$b]).wrapping_add($y);
            v[$d] = rotate::<8>(v[$d] ^ v[$a]);
            v[$c] = v[$c].wrapping_add(v[$d]);
            v[$b] = rotate::<7>(v[$b] ^ v[$c]);
        }};
    }
    // Expand the schedule here: outlining round functions prevents constant
    // message indices and causes repeated array traffic on smaller CPUs.
    macro_rules! round {
        ($r:expr) => {{
            let s = SCHEDULE[$r];
            mix!(0, 4, 8, 12, words[s[0]], words[s[1]]);
            mix!(1, 5, 9, 13, words[s[2]], words[s[3]]);
            mix!(2, 6, 10, 14, words[s[4]], words[s[5]]);
            mix!(3, 7, 11, 15, words[s[6]], words[s[7]]);
            mix!(0, 5, 10, 15, words[s[8]], words[s[9]]);
            mix!(1, 6, 11, 12, words[s[10]], words[s[11]]);
            mix!(2, 7, 8, 13, words[s[12]], words[s[13]]);
            mix!(3, 4, 9, 14, words[s[14]], words[s[15]]);
        }};
    }
    round!(0);
    round!(1);
    round!(2);
    round!(3);
    round!(4);
    round!(5);
    round!(6);
    core::array::from_fn(|i| {
        if i < 8 {
            v[i] ^ v[i + 8]
        } else {
            v[i] ^ cv[i - 8]
        }
    })
}

fn words(block: &[u8]) -> [u32; 16] {
    let mut padded = [0; 64];
    padded[..block.len()].copy_from_slice(block);
    core::array::from_fn(|i| {
        u32::from_le_bytes(*padded[i * 4..].first_chunk().expect("four bytes"))
    })
}

#[derive(Clone, Copy)]
struct Output {
    cv: [u32; 8],
    words: [u32; 16],
    counter: u64,
    length: u32,
    flags: u32,
}
impl Output {
    #[inline]
    fn chaining(self, backend: Backend) -> [u32; 8] {
        backend.compress(self.cv, &self.words, self.counter, self.length, self.flags)
    }
    #[inline]
    fn root(self, backend: Backend) -> Hash {
        let cv: [u32; 8] =
            backend.compress(self.cv, &self.words, 0, self.length, self.flags | ROOT);
        Hash::from_cv(cv)
    }
}
#[inline]
fn parent(left: [u32; 8], right: [u32; 8], mode: Mode) -> Output {
    let mut words = [0; 16];
    words[..8].copy_from_slice(&left);
    words[8..].copy_from_slice(&right);
    Output {
        cv: mode.key,
        words,
        counter: 0,
        length: 64,
        flags: PARENT | mode.flags,
    }
}
fn chunk(bytes: &[u8], counter: u64, backend: Backend, mode: Mode) -> Output {
    debug_assert!(bytes.len() <= CHUNK);
    let mut cv = mode.key;
    let mut offset = 0;
    while bytes.len() - offset > 64 {
        cv = backend.compress(
            cv,
            &words(&bytes[offset..offset + 64]),
            counter,
            64,
            mode.flags | if offset == 0 { START } else { 0 },
        );
        offset += 64;
    }
    Output {
        cv,
        words: words(&bytes[offset..]),
        counter,
        length: (bytes.len() - offset) as u32,
        flags: END | mode.flags | if offset == 0 { START } else { 0 },
    }
}

/// An owned, allocation-free BLAKE3 output stream. Cloning copies its position.
/// It retains root compression inputs; filling and seeking never rehash input.
/// Debug output excludes the root state, which can contain secret material.
#[derive(Clone)]
pub struct OutputReader {
    output: Output,
    backend: Backend,
    position: u64,
}
impl OutputReader {
    /// Current byte position in the output stream.
    #[must_use]
    pub const fn position(&self) -> u64 {
        self.position
    }

    /// Seek to an absolute byte position. The maximum position is end of stream.
    pub const fn set_position(&mut self, position: u64) {
        self.position = position;
    }

    /// Fill the complete caller buffer, advancing the position.
    ///
    /// # Panics
    /// If the end position exceeds BLAKE3's output limit of 2^64 - 1 bytes.
    /// The range is checked before changing either the buffer or position.
    pub fn fill(&mut self, mut out: &mut [u8]) {
        let end = self
            .position
            .checked_add(u64::try_from(out.len()).expect("output length fits u64"))
            .expect("BLAKE3 output exceeds 2^64 - 1 bytes");
        while !out.is_empty() {
            let offset = (self.position % 64) as usize;
            let words: [u32; 16] = self.backend.compress(
                self.output.cv,
                &self.output.words,
                self.position / 64,
                self.output.length,
                self.output.flags | ROOT,
            );
            let mut block = [0; 64];
            for (dest, word) in block.as_chunks_mut::<4>().0.iter_mut().zip(words) {
                dest.copy_from_slice(&word.to_le_bytes());
            }
            let count = out.len().min(64 - offset);
            out[..count].copy_from_slice(&block[offset..offset + count]);
            self.position += count as u64;
            out = &mut out[count..];
        }
        debug_assert_eq!(self.position, end);
    }
}
impl core::fmt::Debug for OutputReader {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Blake3Output")
            .field("position", &self.position)
            .finish_non_exhaustive()
    }
}
impl std::io::Read for OutputReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let count = out
            .len()
            .min(usize::try_from(u64::MAX - self.position).unwrap_or(usize::MAX));
        self.fill(&mut out[..count]);
        Ok(count)
    }
}

/// A 256-bit content digest, in BLAKE3's little-endian output order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hash([u8; 32]);
impl Hash {
    /// Zero bytes for initializing caller-owned batch output, not the empty-message hash.
    pub const ZERO: Self = Self([0; 32]);

    #[inline]
    pub(crate) fn from_cv(cv: [u32; 8]) -> Self {
        let mut bytes = [0; 32];
        for (dest, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(cv) {
            dest.copy_from_slice(&word.to_le_bytes());
        }
        Self(bytes)
    }

    /// The digest bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Streaming BLAKE3 optimized for file, codec and index streams. Its 16 KiB
/// buffer batches tiny writes across SIMD lanes. Reuse it with `reset` when
/// hashing successive messages to amortize state initialization.
pub type Hasher = Streaming<16384>;

/// Compact streaming state for short, framed record identities. Uses a 1 KiB
/// buffer; long byte streams should use [`Hasher`] to retain SIMD batching.
/// The buffer size never changes the digest.
pub type RecordHasher = Streaming<1024>;

/// The shared bounded streaming engine. Prefer [`Hasher`] or [`RecordHasher`].
/// The two supported buffer sizes are 1024 and 16384 bytes.
#[derive(Clone)]
pub struct Streaming<const BUFFER: usize> {
    backend: Backend,
    short_backend: Backend,
    mode: Mode,
    buffer: [u8; BUFFER],
    filled: usize,
    pending: Option<(Output, u32)>,
    chunks: u64,
    // At most 54 complete subtree roots precede the final chunk in a
    // message shorter than 2^64 bytes (2^54 chunks).
    stack: [[u32; 8]; 54],
    depth: usize,
    length: u64,
}
/// Refusal to absorb a complete input or to admit its next bounded extent.
#[derive(Debug)]
pub enum UpdateError<E> {
    /// The whole input would exceed BLAKE3's maximum message length.
    LengthOverflow {
        /// Previously accepted message bytes.
        before: u64,
        /// Bytes requested by this update.
        added: usize,
    },
    /// Original progress callback refusal, retained without conversion.
    Progress(E),
}

impl<E: core::fmt::Display> core::fmt::Display for UpdateError<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::LengthOverflow { before, added } => {
                write!(f, "BLAKE3 input length overflow: {before} + {added} bytes")
            }
            Self::Progress(error) => error.fmt(f),
        }
    }
}
impl<E: core::error::Error + 'static> core::error::Error for UpdateError<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::LengthOverflow { .. } => None,
            Self::Progress(error) => Some(error),
        }
    }
}
impl<E: thin_rust_error::StructuredError> thin_rust_error::StructuredError for UpdateError<E> {
    thin_rust_error::error_visit! {
        LengthOverflow { before, added } => "blake3-length-overflow" {
            "before" => Unsigned(u128::from(*before)), "added" => Unsigned(*added as u128)
        },
        Progress(cause) => "blake3-progress" { "cause" => Cause(cause) },
    }
}

impl<const BUFFER: usize> Streaming<BUFFER> {
    /// An empty message.
    #[must_use]
    pub fn new() -> Self {
        let mut stream = Self::on(Backend::selected());
        // Preserve the stream's existing tail policy. One-shot selection is
        // measured separately, and forced streams retain the requested kernel.
        stream.short_backend = short_backend(stream.backend);
        stream
    }

    /// Start keyed hashing with a 256-bit key (§2.3).
    #[must_use]
    pub fn new_keyed(key: &[u8; 32]) -> Self {
        let mut stream = Self::new();
        stream.mode = Mode::keyed(key, KEYED_HASH);
        stream
    }

    /// Start context-separated key derivation (§2.3).
    /// Use a unique, application-specific context string, not a password salt.
    #[must_use]
    pub fn new_derive_key(context: &str) -> Self {
        let mut stream = Self::new();
        stream.mode = Mode::derive(context, None);
        stream
    }

    fn on(backend: Backend) -> Self {
        const {
            assert!(
                BUFFER == 1024 || BUFFER == 16384,
                "BLAKE3 stream buffer must be 1024 or 16384 bytes"
            );
        }
        Self {
            backend,
            short_backend: backend,
            mode: Mode::HASH,
            buffer: [0; BUFFER],
            filled: 0,
            pending: None,
            chunks: 0,
            stack: [[0; 8]; 54],
            depth: 0,
            length: 0,
        }
    }
    fn push_subtree(&mut self, mut cv: [u32; 8], height: u32) {
        self.chunks += 1 << height;
        let mut count = self.chunks >> height;
        while count & 1 == 0 {
            self.depth -= 1;
            cv = parent(self.stack[self.depth], cv, self.mode).chaining(self.short_backend);
            count >>= 1;
        }
        self.stack[self.depth] = cv;
        self.depth += 1;
    }
    /// Absorb bytes, retaining final compression inputs for root domain separation.
    ///
    /// # Panics
    /// If the total input length exceeds BLAKE3's limit of 2^64 - 1 bytes.
    pub fn update(&mut self, mut data: &[u8]) -> &mut Self {
        self.length = self
            .length
            .checked_add(u64::try_from(data.len()).expect("input length fits u64"))
            .expect("BLAKE3 input exceeds 2^64 - 1 bytes");
        if data.is_empty() {
            return self;
        }
        if let Some((output, height)) = self.pending.take() {
            self.push_subtree(output.chaining(self.short_backend), height);
        }
        if self.filled != 0 {
            let count = data.len().min(BUFFER - self.filled);
            self.buffer[self.filled..self.filled + count].copy_from_slice(&data[..count]);
            self.filled += count;
            data = &data[count..];
            if data.is_empty() {
                return self;
            }
            self.push_subtree(
                tree_cv(&self.buffer, self.chunks, self.backend, self.mode),
                (BUFFER / CHUNK).ilog2(),
            );
            self.filled = 0;
        }
        while data.len() >= BUFFER {
            // Consume the largest aligned complete subtree directly from the
            // caller. Retain its Output when it ends the update: that keeps
            // ROOT information without copying a full SIMD batch into storage.
            let available_height = (data.len() / CHUNK).ilog2();
            let height = available_height.min(self.chunks.trailing_zeros());
            let bytes = CHUNK << height;
            if bytes == data.len() {
                self.pending = Some((
                    tree_output(data, self.chunks, self.backend, self.mode),
                    height,
                ));
                return self;
            }
            self.push_subtree(
                tree_cv(&data[..bytes], self.chunks, self.backend, self.mode),
                height,
            );
            data = &data[bytes..];
        }
        self.buffer[..data.len()].copy_from_slice(data);
        self.filled = data.len();
        self
    }
    /// Absorb bytes through bounded calls to the original streaming kernel.
    ///
    /// The callback admits each extent of at most the stream's buffer size in
    /// bytes before it is absorbed. Each extent also performs at most 54 tree
    /// reductions. Only accepted extents change the stream. Callers requiring
    /// an all-or-nothing record must discard the stream after a refusal.
    ///
    /// # Errors
    /// Rejects whole-input length overflow before any callback or mutation;
    /// otherwise returns the original callback refusal at the first stopped
    /// extent. No later extent is visited.
    ///
    /// ```
    /// use purrdf_hash::blake3::{RecordHasher, UpdateError};
    /// let mut stream = RecordHasher::new();
    /// stream.try_update(b"record", |_| Ok::<_, ()>(())).unwrap();
    /// assert_eq!(stream.finalize(), purrdf_hash::blake3::hash(b"record"));
    /// let stopped = stream.try_update(b"tail", |_| Err("stopped"));
    /// assert!(matches!(stopped, Err(UpdateError::Progress("stopped"))));
    /// ```
    pub fn try_update<E>(
        &mut self,
        data: &[u8],
        mut checkpoint: impl FnMut(u64) -> Result<(), E>,
    ) -> Result<&mut Self, UpdateError<E>> {
        if u64::try_from(data.len())
            .ok()
            .and_then(|added| self.length.checked_add(added))
            .is_none()
        {
            return Err(UpdateError::LengthOverflow {
                before: self.length,
                added: data.len(),
            });
        }
        for extent in data.chunks(BUFFER) {
            checkpoint(extent.len() as u64).map_err(UpdateError::Progress)?;
            self.update(extent);
        }
        Ok(self)
    }

    /// Admit bounded final-buffer compression and at most 54 tree reductions.
    /// The original finalizer does not mutate this stream.
    ///
    /// # Errors
    /// Returns the original callback refusal before producing a digest.
    ///
    /// ```
    /// let stream = purrdf_hash::blake3::RecordHasher::new();
    /// assert_eq!(stream.try_finalize(|_| Ok::<_, ()>(())).unwrap(), stream.finalize());
    /// ```
    pub fn try_finalize<E>(
        &self,
        mut checkpoint: impl FnMut(u64) -> Result<(), E>,
    ) -> Result<Hash, E> {
        // Charge buffered bytes plus a fixed compression unit for each retained
        // tree level and the root, including the empty-message compression.
        checkpoint(self.filled as u64 + (self.depth as u64 + 1) * 64)?;
        Ok(self.finalize())
    }

    /// Start a new message, reusing the buffer and tree storage.
    /// Previously written bytes are inaccessible to the new message; this
    /// method is not a secure erasure operation.
    pub const fn reset(&mut self) {
        self.filled = 0;
        self.pending = None;
        self.chunks = 0;
        self.depth = 0;
        self.length = 0;
    }

    /// The digest so far, without consuming or altering the state.
    #[must_use]
    pub fn finalize(&self) -> Hash {
        // Preserve the existing direct compression path for short records.
        if self.pending.is_none() && self.chunks == 0 && self.filled <= 64 {
            return hash_on(&self.buffer[..self.filled], self.short_backend, self.mode);
        }
        self.output().root(self.short_backend)
    }

    /// Read arbitrarily long output without consuming or changing this stream.
    #[must_use]
    pub fn finalize_xof(&self) -> OutputReader {
        OutputReader {
            output: self.output(),
            backend: self.short_backend,
            position: 0,
        }
    }

    fn output(&self) -> Output {
        if self.pending.is_none() && self.chunks == 0 {
            let backend = if self.filled <= CHUNK {
                self.short_backend
            } else {
                self.backend
            };
            return tree_output(&self.buffer[..self.filled], 0, backend, self.mode);
        }
        let tail_backend = if self.filled <= CHUNK {
            self.short_backend
        } else {
            self.backend
        };
        let mut output = self.pending.map_or_else(
            || {
                tree_output(
                    &self.buffer[..self.filled],
                    self.chunks,
                    tail_backend,
                    self.mode,
                )
            },
            |(output, _)| output,
        );
        for left in self.stack[..self.depth].iter().rev() {
            output = parent(*left, output.chaining(self.short_backend), self.mode);
        }
        output
    }
}
crate::default_from_new!([const BUFFER: usize] Streaming<BUFFER>);
impl<const BUFFER: usize> core::fmt::Debug for Streaming<BUFFER> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Blake3")
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}
impl<const BUFFER: usize> std::io::Write for Streaming<BUFFER> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let length = u64::try_from(data.len()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
        if self.length.checked_add(length).is_none() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        self.update(data);
        Ok(data.len())
    }
    // All accepted bytes are already part of the digest state. Flushing must
    // neither force a partial chunk nor finalize/reset the message.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<const BUFFER: usize> crate::Digest for Streaming<BUFFER> {
    fn output_len(&self) -> usize {
        32
    }
    fn update(&mut self, data: &[u8]) {
        Self::update(self, data);
    }
    fn finalize_reset(&mut self, out: &mut [u8]) -> usize {
        out[..32].copy_from_slice(self.finalize().as_bytes());
        self.reset();
        32
    }
    fn reset(&mut self) {
        Self::reset(self);
    }
}

/// Hash a contiguous message with the unkeyed BLAKE3-256 function.
#[must_use]
#[inline]
pub fn hash(data: &[u8]) -> Hash {
    hash_mode(data, &Mode::HASH)
}

fn short_backend(backend: Backend) -> Backend {
    if cfg!(any(target_arch = "x86", target_arch = "x86_64")) {
        Backend::Portable
    } else {
        backend
    }
}

fn hash_mode(data: &[u8], mode: &Mode) -> Hash {
    let backend = Backend::selected();
    let one_shot = one_shot_backend(backend, data.len());
    if data.len() <= MAX_BATCH_MESSAGE {
        hash_on(data, one_shot, *mode)
    } else {
        tree_output(data, 0, one_shot, *mode).root(short_backend(backend))
    }
}

/// x86-64 instruction counts favor the AVX2 block kernel for one chunk and
/// the AVX-512 complete tree for two through four. With AVX2 but no AVX-512,
/// the four-lane chunk path avoids padding to eight for those small trees.
/// Other architectures keep the detected backend for one-shot hashing.
fn one_shot_backend(backend: Backend, len: usize) -> Backend {
    if cfg!(target_arch = "x86_64") {
        if len <= CHUNK && backend == Backend::Avx512 && Backend::Avx2.is_available() {
            return Backend::Avx2;
        }
        if len > CHUNK && len <= MAX_BATCH_MESSAGE && backend == Backend::Avx2 {
            return Backend::Sse2;
        }
    }
    backend
}

#[inline]
fn hash_on(data: &[u8], backend: Backend, mode: Mode) -> Hash {
    if data.len() <= 64 {
        let cv: [u32; 8] = backend.compress(
            mode.key,
            &words(data),
            0,
            data.len() as u32,
            mode.flags | START | END | ROOT,
        );
        return Hash::from_cv(cv);
    }
    #[cfg(target_arch = "x86")]
    if backend == Backend::Sse2 && (CHUNK + 1..=2 * CHUNK).contains(&data.len()) {
        // Two real chunks cost less than padding them to four parallel lanes.
        let (left, right) = data.split_at(CHUNK);
        let left = chunk(left, 0, backend, mode).chaining(backend);
        let right = chunk(right, 1, backend, mode).chaining(backend);
        return parent(left, right, mode).root(backend);
    }
    tree_output(data, 0, backend, mode).root(backend)
}

/// Authenticate bytes with a 256-bit BLAKE3 key.
#[must_use]
pub fn keyed_hash(key: &[u8; 32], data: &[u8]) -> Hash {
    hash_mode(data, &Mode::keyed(key, KEYED_HASH))
}

/// Derive 32 key bytes using an application-specific context and key material.
/// This hashes the context on each call. Use [`DeriveKeyContext`] for reuse.
#[must_use]
pub fn derive_key(context: &str, key_material: &[u8]) -> [u8; 32] {
    DeriveKeyContext::new(context).derive(key_material)
}

mod batch;
pub use batch::{BatchError, DeriveKeyContext, MAX_BATCH_MESSAGE, hash_batch, keyed_hash_batch};

/// Fill caller storage with the unkeyed BLAKE3 output prefix.
pub fn hash_xof(data: &[u8], out: &mut [u8]) {
    mode_xof(data, out, Mode::HASH);
}

/// Fill caller storage with the keyed BLAKE3 output prefix.
pub fn keyed_hash_xof(key: &[u8; 32], data: &[u8], out: &mut [u8]) {
    mode_xof(data, out, Mode::keyed(key, KEYED_HASH));
}

/// Fill caller storage with context-separated derived key bytes.
pub fn derive_key_xof(context: &str, key_material: &[u8], out: &mut [u8]) {
    mode_xof(key_material, out, Mode::derive(context, None));
}

fn mode_xof(data: &[u8], out: &mut [u8], mode: Mode) {
    let backend = Backend::selected();
    let short = short_backend(backend);
    let output = tree_output(
        data,
        0,
        if data.len() <= CHUNK { short } else { backend },
        mode,
    );
    OutputReader {
        output,
        backend: short,
        position: 0,
    }
    .fill(out);
}

/// Caller-owned scheduling for independent BLAKE3 subtrees.
///
/// Implementations may run both closures inline or concurrently. The hashing
/// crate owns counters, canonical tree shape and root domain separation; the
/// caller owns the pool and scheduling policy. No threads are created here.
pub trait Join: Sync {
    /// Execute both closures and return their results in left/right order.
    fn join<A: Send, B: Send>(
        &self,
        left: impl FnOnce() -> A + Send,
        right: impl FnOnce() -> B + Send,
    ) -> (A, B);
}

/// Hash using a caller-supplied scheduler for inputs at least
/// `minimum_parallel_bytes` long. Smaller subtrees use ordinary SIMD hashing.
/// Values below two chunks are clamped to two chunks. Scheduling never changes
/// bytes, and the caller may implement [`Join`] sequentially on threadless hosts.
#[must_use]
pub fn hash_with_join(data: &[u8], minimum_parallel_bytes: usize, join: &impl Join) -> Hash {
    if data.len() <= CHUNK {
        return hash(data);
    }
    let backend = Backend::selected();
    joined_output(
        data,
        0,
        backend,
        minimum_parallel_bytes.max(2 * CHUNK),
        join,
    )
    .root(backend)
}

fn joined_output(
    data: &[u8],
    counter: u64,
    backend: Backend,
    minimum: usize,
    join: &impl Join,
) -> Output {
    if data.len() < minimum {
        return tree_output(data, counter, backend, Mode::HASH);
    }
    let left_chunks = 1usize << ((data.len() - 1) / CHUNK).ilog2();
    let split = left_chunks * CHUNK;
    let (left, right) = join.join(
        || joined_output(&data[..split], counter, backend, minimum, join).chaining(backend),
        || {
            joined_output(
                &data[split..],
                counter + left_chunks as u64,
                backend,
                minimum,
                join,
            )
            .chaining(backend)
        },
    );
    parent(left, right, Mode::HASH)
}

fn tree_output(data: &[u8], counter: u64, backend: Backend, mode: Mode) -> Output {
    #[cfg(target_arch = "x86_64")]
    if backend == Backend::Avx512 && data.len() == 4096 {
        let parents = crate::arch::blake3_subtree_four(
            data.try_into().expect("four complete chunks"),
            counter,
            mode,
        )
        .expect("available four-chunk backend");
        return parent(parents[0], parents[1], mode);
    }
    if data.len() <= CHUNK {
        return chunk(data, counter, backend, mode);
    }
    if backend == Backend::Avx512 && data.len() <= 4096 {
        return narrow_output::<4>(data, counter, backend, mode);
    }
    #[cfg(target_arch = "x86_64")]
    if backend == Backend::Avx512
        && let Some(words) = crate::arch::blake3_x86::small_output(data, counter, mode)
    {
        return Output {
            cv: mode.key,
            words,
            counter: 0,
            length: 64,
            flags: PARENT | mode.flags,
        };
    }
    // Reducing 256 chunk CVs together fills sixteen parent lanes across
    // neighbouring chunk batches instead of repeatedly leaving most idle.
    if backend == Backend::Avx512 && data.len() <= 262_144 && data.len().is_multiple_of(16_384) {
        return narrow_output::<256>(data, counter, backend, mode);
    }
    if data.len() <= 65536 && backend != Backend::Portable && backend != Backend::Avx512 {
        return narrow_output::<64>(data, counter, backend, mode);
    }
    let left_chunks = 1usize << ((data.len() - 1) / CHUNK).ilog2();
    let split = left_chunks * CHUNK;
    let left = tree_cv(&data[..split], counter, backend, mode);
    let right = tree_cv(&data[split..], counter + left_chunks as u64, backend, mode);
    parent(left, right, mode)
}
fn tree_cv(data: &[u8], counter: u64, backend: Backend, mode: Mode) -> [u32; 8] {
    #[cfg(target_arch = "x86_64")]
    if backend == Backend::Avx512
        && data.len() == 16 * CHUNK
        && let Some(cv) = crate::arch::blake3_x86::subtree(data, counter, 4, mode)
    {
        return cv;
    }
    tree_output(data, counter, backend, mode).chaining(backend)
}

fn narrow_output<const CAPACITY: usize>(
    data: &[u8],
    counter: u64,
    backend: Backend,
    mode: Mode,
) -> Output {
    let lanes = match backend {
        Backend::Avx512 if data.len() <= 4096 => 4,
        Backend::Avx512 => 16,
        Backend::Avx2 => 8,
        _ => 4,
    };
    let mut cvs = [[0; 8]; CAPACITY];
    for (group, bytes) in data.chunks(lanes * CHUNK).enumerate() {
        let start = group * lanes;
        let count = bytes.len().div_ceil(CHUNK);
        #[cfg(target_arch = "x86_64")]
        if lanes == 16 {
            let batch = crate::arch::blake3_x86::chunks16(bytes, counter + start as u64, mode)
                .expect("complete supported batch");
            cvs[start..start + count].copy_from_slice(&batch[..count]);
            continue;
        }
        #[cfg(target_arch = "x86_64")]
        if backend == Backend::Avx512 {
            let batch = crate::arch::blake3_four_avx512(bytes, counter + start as u64, mode)
                .expect("available four-lane backend");
            cvs[start..start + count].copy_from_slice(&batch[..count]);
            continue;
        }
        if lanes == 8 {
            let batch = crate::arch::blake3_eight(bytes, counter + start as u64, mode)
                .expect("available backend");
            cvs[start..start + count].copy_from_slice(&batch[..count]);
        } else {
            let batch = crate::arch::blake3_four(bytes, counter + start as u64, mode)
                .expect("available backend");
            cvs[start..start + count].copy_from_slice(&batch[..count]);
        }
    }
    let lanes = lanes.min(8);
    let mut count = data.len().div_ceil(CHUNK);
    while count > 2 {
        let pairs = count / 2;
        let mut i = 0;
        #[cfg(target_arch = "x86_64")]
        if backend == Backend::Avx512 {
            while i + 16 <= pairs {
                let parents = crate::arch::blake3_x86::parents16(
                    cvs[2 * i..2 * i + 32].try_into().expect("32 child CVs"),
                    mode,
                )
                .expect("available backend");
                cvs[i..i + 16].copy_from_slice(&parents);
                i += 16;
            }
        }
        while i + lanes <= pairs {
            if lanes == 8 {
                let children = cvs[2 * i..2 * i + 16]
                    .try_into()
                    .expect("sixteen child CVs");
                let parents =
                    crate::arch::blake3_parents8(children, mode).expect("available backend");
                cvs[i..i + 8].copy_from_slice(&parents);
            } else {
                let children = cvs[2 * i..2 * i + 8].try_into().expect("eight child CVs");
                let parents =
                    crate::arch::blake3_parents4(children, mode).expect("available backend");
                cvs[i..i + 4].copy_from_slice(&parents);
            }
            i += lanes;
        }
        // The next tree level may fill four lanes after an eight-lane
        // reduction. Use the narrower batch before falling back to individual
        // parent compressions.
        while i + 4 <= pairs {
            let children = cvs[2 * i..2 * i + 8].try_into().expect("eight child CVs");
            #[cfg(target_arch = "x86_64")]
            let wide = if backend == Backend::Avx512 {
                crate::arch::blake3_parents4_avx512(children, mode)
            } else {
                None
            };
            #[cfg(not(target_arch = "x86_64"))]
            let wide = None;
            let parents = wide
                .or_else(|| crate::arch::blake3_parents4(children, mode))
                .expect("available backend");
            cvs[i..i + 4].copy_from_slice(&parents);
            i += 4;
        }
        #[cfg(target_arch = "x86_64")]
        if backend == Backend::Avx512 && i + 2 <= pairs {
            let children = cvs[2 * i..2 * i + 4].try_into().expect("four child CVs");
            let parents =
                crate::arch::blake3_parents2_avx512(children, mode).expect("available backend");
            cvs[i..i + 2].copy_from_slice(&parents);
            i += 2;
        }
        while i < pairs {
            let short = if cfg!(any(target_arch = "x86", target_arch = "x86_64")) {
                Backend::Portable
            } else {
                backend
            };
            cvs[i] = parent(cvs[2 * i], cvs[2 * i + 1], mode).chaining(short);
            i += 1;
        }
        if !count.is_multiple_of(2) {
            cvs[pairs] = cvs[count - 1];
        }
        count = count.div_ceil(2);
    }
    parent(cvs[0], cvs[1], mode)
}

/// A subtree's chaining value: the non-root output of a complete BLAKE3 subtree
/// (specification §2.5), as its 32 little-endian bytes.
///
/// BLAKE3 is a Merkle tree over 1 KiB chunks, and the hash of an input is the root of
/// that tree. Chaining values are its interior nodes, so a piece of an input can be
/// proved to belong to an identifier by the chaining values of its siblings alone: verified
/// streaming, verified range reads, and erasure shards checked against the identity of the
/// artifact they belong to. The functions here are the same primitives as the `blake3`
/// crate's `hazmat` module, with the same rules, so the two can be checked against each
/// other.
pub type ChainingValue = [u8; 32];

/// The length of the left subtree of an input `input_len` bytes long, which must exceed
/// one chunk: the largest power-of-two number of whole chunks that leaves the right
/// subtree non-empty.
///
/// # Panics
///
/// If `input_len` is at most one chunk (1024 bytes): such an input has no subtrees.
#[must_use]
pub fn left_subtree_len(input_len: u64) -> u64 {
    assert!(
        input_len > CHUNK as u64,
        "an input of at most one chunk has no subtrees"
    );
    (1u64 << ((input_len - 1) / CHUNK as u64).ilog2()) * CHUNK as u64
}

/// The chaining value of `data`, a complete subtree starting `input_offset` bytes into the
/// input it belongs to.
///
/// `data` is a whole subtree: one chunk, a power-of-two number of chunks, or the final
/// subtree of the input (any length), exactly as [`left_subtree_len`] splits an input.
/// Its chaining value is never the input's hash, even when it covers the whole input; the
/// hash is the root, produced by [`merge_subtrees_root`] or [`hash`].
///
/// # Panics
///
/// If `data` is empty, or `input_offset` is not a multiple of the chunk size and of the
/// subtree's own size rounded up to a power of two chunks. A subtree at a misaligned
/// offset has a chaining value no input produces, so it is refused rather than computed.
#[must_use]
pub fn subtree_chaining_value(data: &[u8], input_offset: u64) -> ChainingValue {
    assert!(!data.is_empty(), "a subtree holds at least one byte");
    assert!(
        subtree_aligned(data, input_offset),
        "a subtree starts at a multiple of its own size"
    );
    subtree_cv(data, input_offset, Mode::HASH)
}

const fn subtree_aligned(data: &[u8], input_offset: u64) -> bool {
    let chunks = (data.len() as u64).div_ceil(CHUNK as u64);
    let span = chunks.next_power_of_two() * CHUNK as u64;
    input_offset.is_multiple_of(span)
}

fn subtree_cv(data: &[u8], input_offset: u64, mode: Mode) -> ChainingValue {
    let backend = Backend::selected();
    cv_bytes(tree_output(data, input_offset / CHUNK as u64, backend, mode).chaining(backend))
}

/// The chaining value of the parent of two adjacent subtrees, when that parent is not the
/// root of the tree.
#[must_use]
pub fn merge_subtrees_non_root(left: &ChainingValue, right: &ChainingValue) -> ChainingValue {
    merged_cv(left, right, Mode::HASH)
}

fn merged_cv(left: &ChainingValue, right: &ChainingValue, mode: Mode) -> ChainingValue {
    let backend = Backend::selected();
    cv_bytes(parent(cv_words(left), cv_words(right), mode).chaining(backend))
}

/// The hash of an input whose two top-level subtrees have chaining values `left` and
/// `right`: the tree's root.
#[must_use]
pub fn merge_subtrees_root(left: &ChainingValue, right: &ChainingValue) -> Hash {
    merged_root(left, right, Mode::HASH)
}

fn merged_root(left: &ChainingValue, right: &ChainingValue, mode: Mode) -> Hash {
    parent(cv_words(left), cv_words(right), mode).root(Backend::selected())
}

fn cv_bytes(words: [u32; 8]) -> ChainingValue {
    let mut bytes = [0; 32];
    for (dest, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        dest.copy_from_slice(&word.to_le_bytes());
    }
    bytes
}

fn cv_words(bytes: &ChainingValue) -> [u32; 8] {
    let mut words = [0; 8];
    for (word, source) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*source);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(panic = "unwind")]
    #[test]
    fn xof_overflow_refuses_before_mutation() {
        let mut stream = RecordHasher::new_keyed(&[0xa5; 32]);
        stream.update(b"root input");
        let mut reader = stream.finalize_xof();
        reader.set_position(u64::MAX - 1);
        let mut destination = [0xa5; 2];
        let refusal = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            reader.fill(&mut destination);
        }));
        assert!(refusal.is_err());
        assert_eq!(reader.position(), u64::MAX - 1);
        assert_eq!(destination, [0xa5; 2]);
    }

    /// The hash, rebuilt from the chaining values of its two top-level subtrees.
    fn rebuilt(data: &[u8]) -> Hash {
        let left = left_subtree_len(data.len() as u64) as usize;
        merge_subtrees_root(
            &subtree_chaining_value(&data[..left], 0),
            &subtree_chaining_value(&data[left..], left as u64),
        )
    }

    #[test]
    fn subtree_chaining_values_rebuild_the_hash() {
        let context = DeriveKeyContext::new("directory");
        assert_eq!(context.subtree_chaining_value(&[], 0), None);
        assert_eq!(context.subtree_chaining_value(&[0; 2048], 1024), None);
        // Every length class the tree code special-cases: just past one chunk, exact
        // powers of two, the four-chunk subtree, a 64 KiB narrow tree, and a ragged
        // final subtree.
        for len in [
            1025, 2048, 2049, 4096, 4097, 16_384, 65_536, 65_537, 300_001,
        ] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            assert_eq!(rebuilt(&data), hash(&data), "length {len}");
            let split = left_subtree_len(data.len() as u64) as usize;
            let (left, right) = data.split_at(split);
            let a = context.subtree_chaining_value(left, 0).unwrap();
            let b = context.subtree_chaining_value(right, split as u64).unwrap();
            assert_eq!(
                context.merge_subtrees_root(&a, &b).as_bytes(),
                &context.derive(&data)
            );
        }
    }

    #[test]
    fn four_kilobyte_shards_fold_to_the_hash() {
        // The use this exists for: an input cut into 4 KiB pieces, each proved by its own
        // chaining value and its siblings', folds back to the input's hash.
        let data: Vec<u8> = (0..64 * 1024).map(|i: usize| (i * 7 % 253) as u8).collect();
        let mut level: Vec<ChainingValue> = data
            .chunks(4096)
            .enumerate()
            .map(|(index, shard)| subtree_chaining_value(shard, index as u64 * 4096))
            .collect();
        while level.len() > 2 {
            level = level
                .chunks(2)
                .map(|pair| merge_subtrees_non_root(&pair[0], &pair[1]))
                .collect();
        }
        assert_eq!(merge_subtrees_root(&level[0], &level[1]), hash(&data));
    }

    #[test]
    #[should_panic(expected = "a subtree starts at a multiple of its own size")]
    fn a_misaligned_subtree_is_refused() {
        let _ = subtree_chaining_value(&[0u8; 2048], 1024);
    }

    #[test]
    fn writer_rejects_length_overflow_without_mutation() {
        use std::io::Write as _;
        let mut stream = Hasher::new();
        stream.update(b"prefix");
        stream.length = u64::MAX;
        assert_eq!(
            stream.write(b"x").expect_err("length overflow").kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(stream.filled, 6);
        assert_eq!(&stream.buffer[..6], b"prefix");
        assert_eq!(stream.length, u64::MAX);
        assert_eq!(stream.write(&[]).expect("empty update fits"), 0);
        let mut called = false;
        let error = stream.try_update(b"overflow", |_| {
            called = true;
            Ok::<_, ()>(())
        });
        assert!(matches!(
            error,
            Err(UpdateError::LengthOverflow {
                before: u64::MAX,
                added: 8
            })
        ));
        assert!(!called);
        assert_eq!(stream.length, u64::MAX);
        assert_eq!(stream.filled, 6);

        // A stopped extent preserves only its accepted prefix and its original
        // opaque cause. Finalization refusal leaves that prefix unchanged.
        struct Cause(Box<usize>);
        let bytes = vec![0x5a; 3 * CHUNK + 1];
        let mut record = RecordHasher::new();
        let mut extents = 0;
        let cause = Box::new(17);
        let original = core::ptr::from_ref(cause.as_ref());
        let mut cause = Some(Cause(cause));
        let stopped = record.try_update(&bytes, |units| {
            assert!(units <= CHUNK as u64);
            extents += 1;
            if extents == 3 {
                Err(cause.take().unwrap())
            } else {
                Ok(())
            }
        });
        match stopped {
            Err(UpdateError::Progress(cause)) => {
                assert_eq!(core::ptr::from_ref(cause.0.as_ref()), original);
            }
            _ => panic!("original progress cause"),
        }
        assert_eq!(extents, 3);
        assert_eq!(record.length, (2 * CHUNK) as u64);
        let expected = hash(&bytes[..2 * CHUNK]);
        assert_eq!(record.finalize(), expected);
        let mut polls = 0;
        assert!(matches!(
            record.try_finalize(|_| {
                polls += 1;
                Err(17)
            }),
            Err(17)
        ));
        assert_eq!(polls, 1);
        assert_eq!(record.finalize(), expected);
    }

    #[test]
    fn narrow_single_blocks_match_portable_arithmetic() {
        for counter in [0, 1, u64::from(u32::MAX), (1u64 << 54) - 1] {
            for len in 0..=64 {
                for flags in [
                    0,
                    START,
                    END,
                    START | END,
                    START | END | ROOT,
                    PARENT,
                    PARENT | ROOT,
                ] {
                    let cv = core::array::from_fn(|i| IV[i] ^ (len * 0x10203));
                    let words =
                        core::array::from_fn(|i| (i as u32).wrapping_mul(0x9e37_79b9) ^ len);
                    if let Some(actual) =
                        crate::arch::blake3_compress4::<16>(cv, &words, counter, len, flags)
                    {
                        assert_eq!(actual, compress_portable(cv, &words, counter, len, flags));
                    }
                }
            }
        }
    }

    #[test]
    fn narrow_simd_lanes_preserve_counters_and_tails() {
        let data: Vec<u8> = (0..8256).map(|i| ((i * 13 + i / 17) % 251) as u8).collect();
        for counter in [
            0,
            1,
            u64::from(u32::MAX) - 1,
            u64::from(u32::MAX),
            (1u64 << 54) - 16,
        ] {
            for offset in 0..32 {
                for len in [
                    1, 63, 64, 65, 1023, 1024, 1025, 2047, 2048, 2049, 3072, 4095, 4096, 4097,
                    8191, 8192,
                ] {
                    let bytes = &data[offset..offset + len];
                    let expected: Vec<_> = bytes
                        .chunks(CHUNK)
                        .enumerate()
                        .map(|(i, b)| {
                            chunk(b, counter + i as u64, Backend::Portable, Mode::HASH)
                                .chaining(Backend::Portable)
                        })
                        .collect();
                    if let Some(cvs) = crate::arch::blake3_four(bytes, counter, Mode::HASH) {
                        assert_eq!(
                            &cvs[..expected.len()],
                            expected.as_slice(),
                            "four lanes counter={counter}, offset={offset}, len={len}"
                        );
                    }
                    #[cfg(target_arch = "x86_64")]
                    if let Ok(full) = <&[u8; 4096]>::try_from(bytes)
                        && let Some(parents) =
                            crate::arch::blake3_subtree_four(full, counter, Mode::HASH)
                    {
                        assert_eq!(
                            parents,
                            [
                                parent(expected[0], expected[1], Mode::HASH)
                                    .chaining(Backend::Portable),
                                parent(expected[2], expected[3], Mode::HASH)
                                    .chaining(Backend::Portable),
                            ],
                            "four-chunk parents counter={counter}, offset={offset}"
                        );
                    }
                    if let Some(cvs) = crate::arch::blake3_eight(bytes, counter, Mode::HASH) {
                        assert_eq!(
                            &cvs[..expected.len()],
                            expected.as_slice(),
                            "eight lanes counter={counter}, offset={offset}, len={len}"
                        );
                    }
                }
            }
        }
    }
}
