// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The GTS transform catalog (§8) — mirror of `src/purrdf_tools/gts/codec.py`.
//!
//! Each catalog entry is a codec with a canonical `name` and a `cls` of
//! `encode`, `compress` or `encrypt`. The baseline implements the core
//! `identity`/`gzip`/`zstd` codecs; an unknown codec or an `encrypt` codec
//! (no keys in the baseline) degrades to an opaque node (§7.6, §8.3).

use std::borrow::Cow;
mod error;
pub use error::{CodecError, CodecFailure, CodecUnavailable};

mod stream;
pub use stream::decode_chain_reader;
pub(crate) use stream::decode_chain_reader_with_work_limit;

use purrdf_zstd::decoding::{ContentChecksum, FrameDecoder, errors::FrameDecoderError};
use purrdf_zstd::encoding::{
    CompressionLevel, CompressionParameters, FrameCompressor, MatchGeneratorDriver,
    compress_slice_to_vec,
};

/// The one-shot, dictionary-primed encoder context type. `FrameCompressor`'s
/// source/drain type parameters are unused on the `compress_independent_frame`
/// path, so they are pinned to a concrete never-read reader/writer.
type DictCompressor = FrameCompressor<std::io::Empty, std::io::Sink, MatchGeneratorDriver>;

/// A catalog entry (§5, §8.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Codec {
    /// Canonical codec name from the registry (e.g. `"gzip"`, `"zstd"`).
    pub name: String,
    /// `"encode"` | `"compress"` | `"encrypt"`.
    pub cls: String,
    /// Resolved raw dictionary bytes for a `zstd`/`zstd-rsyncable`/`lzma2`
    /// `dct` codec (header `"dct"` map value the catalog entry's `"dct"` name
    /// resolved to); `None` for non-dict codecs (§5, §8.5).
    pub dct: Option<Vec<u8>>,
    /// The declared compression `level` parameter (§8.5 `zstd`/`zstd-rsyncable`
    /// `level?`). Decoding never needs it — zstd is self-describing — but
    /// declaring it on the wire makes the authoring level an OBSERVABLE fact a
    /// downstream policy can gate on, instead of an unverifiable claim.
    pub level: Option<i32>,
}

impl Codec {
    /// Build a non-dict, no-declared-level catalog entry.
    pub fn new(name: impl Into<String>, cls: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            cls: cls.into(),
            dct: None,
            level: None,
        }
    }
}

const DEFAULT_ZSTD_LEVEL: CompressionLevel = CompressionLevel::Fastest;

/// Encoder options for transform chains.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncodeOptions<'a> {
    /// Optional per-frame zstd compression level used by `zstd` and by each
    /// independent `zstd-rsyncable` block. `None` preserves the previous Rust
    /// writer default, roughly zstd level 1.
    pub zstd_level: Option<i32>,
    /// Optional raw dictionary bytes priming the zstd-family transform (§5
    /// header `"dct"`, §8.5 `zstd`/`zstd-rsyncable` `dct` parameter).
    ///
    /// `zstd` primes its single frame with the dictionary; `zstd-rsyncable`
    /// primes EACH independent block with the SAME dictionary, so the blocks
    /// stay mutually independent and the block-boundary/delta property is
    /// preserved exactly (§8.4, §8.5). A dictionary paired with a chain that
    /// carries no zstd-family transform is a hard error — there is nothing to
    /// prime, and silently ignoring it would be a capability lie.
    pub dict: Option<&'a [u8]>,
}

fn zstd_level(level: Option<i32>) -> CompressionLevel {
    level.map_or(DEFAULT_ZSTD_LEVEL, CompressionLevel::Level)
}

/// Decode one transform. `identity` borrows its input (no copy of the whole
/// payload); every real codec produces an owned buffer.
fn decode_one<'a>(
    codec: &Codec,
    data: &'a [u8],
    limit: usize,
) -> Result<Cow<'a, [u8]>, CodecError> {
    if codec.cls == "encrypt" {
        return Err(CodecError::Unavailable {
            reason: "missing-key",
            detail: CodecUnavailable::MissingKey(codec.name.clone()),
        });
    }
    match codec.name.as_str() {
        "identity" if data.len() <= limit => Ok(Cow::Borrowed(data)),
        "identity" => Err(decoded_limit(limit)),
        "gzip" => {
            // Every member is decoded and verified; bytes after the last member
            // that do not begin another are refused. The limit counts decoded
            // bytes, so a bomb stops at `limit + 1` without being materialised.
            let bound = u64::try_from(limit).unwrap_or(u64::MAX);
            match purrdf_deflate::gzip::decompress_with_limit(data, bound) {
                Ok(out) => Ok(Cow::Owned(out)),
                Err(purrdf_deflate::Error::LimitExceeded { .. }) => Err(decoded_limit(limit)),
                Err(e) => Err(CodecError::Failed(CodecFailure::Gzip(e))),
            }
        }
        "zstd" | "zstd-rsyncable" => {
            let mut decoder = FrameDecoder::new();
            decoder.set_content_checksum(ContentChecksum::Verify);
            if let Some(dict) = codec.dct.as_deref() {
                decoder
                    .add_dict_from_bytes(dict)
                    .map_err(|e| CodecError::Failed(CodecFailure::ZstdDecodeDictionary(e)))?;
            }
            // Start with a generous expansion factor and grow until the frame fits.
            let mut capacity = data.len().saturating_mul(4).max(4096).min(limit);
            loop {
                let mut out = Vec::new();
                out.try_reserve_exact(capacity).map_err(|e| {
                    CodecError::Failed(CodecFailure::ZstdAllocation { capacity, cause: e })
                })?;
                match decoder.decode_all_to_vec(data, &mut out) {
                    Ok(()) => return Ok(Cow::Owned(out)),
                    Err(FrameDecoderError::TargetTooSmall) => {
                        if capacity == limit {
                            return Err(decoded_limit(limit));
                        }
                        capacity = capacity.saturating_mul(2).max(1).min(limit);
                    }
                    Err(e) => {
                        return Err(CodecError::Failed(CodecFailure::ZstdDecode(e)));
                    }
                }
            }
        }
        other => Err(CodecError::Unavailable {
            reason: "unknown-codec",
            detail: CodecUnavailable::UnknownCodec(other.to_owned()),
        }),
    }
}

/// The unit size of a `zstd-rsyncable` payload when no layout is chosen.
const RSYNCABLE_BLOCK_SIZE: usize = 65_536;

/// The largest window log a reader accepts: the decoder refuses a frame whose
/// window exceeds 2^27 bytes and that limit is not configurable.
const MAX_RSYNCABLE_WINDOW_LOG: u32 = 27;

/// The smallest window log zstd accepts.
const MIN_WINDOW_LOG: u32 = 10;

fn window_log_refusal(window_log: u32) -> CodecError {
    CodecError::Failed(CodecFailure::RsyncableWindowLog {
        window_log,
        min: MIN_WINDOW_LOG,
        max: MAX_RSYNCABLE_WINDOW_LOG,
    })
}

/// How a writer cuts and windows a `zstd-rsyncable` payload.
///
/// A payload is a concatenation of independent zstd frames. The unit size is
/// the number of uncompressed bytes each frame covers (the last frame may be
/// shorter), and the window log bounds how far back a match may reach inside
/// one frame. Both are writer-side choices: a reader decodes concatenated frames
/// without knowing either, so every layout decodes through the same reader.
///
/// The default is 65,536-byte units at the encoder's own window, and its output
/// is byte-identical to the encoder that has no layout. A larger unit trades
/// delta-transfer granularity for density; a larger window lets matches in a
/// large unit reach across it.
///
/// These settings are NOT declared in the codec catalog entry: the catalog
/// carries no `block_size` or `window` key, so a reader cannot recover them
/// from the container, only observe them with [`zstd_block_layout`].
/// The window log is capped at 27 because a reader refuses a frame with a
/// larger window.
///
/// ```
/// use purrdf_gts::codec::RsyncableLayout;
///
/// let layout = RsyncableLayout::default()
///     .with_unit(1 << 20)
///     .and_then(|layout| layout.with_window_log(27))
///     .expect("valid layout");
/// assert_eq!(layout.unit(), 1 << 20);
/// assert!(RsyncableLayout::default().with_window_log(28).is_err());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RsyncableLayout {
    unit: usize,
    window_log: Option<u32>,
}

impl Default for RsyncableLayout {
    fn default() -> Self {
        Self {
            unit: RSYNCABLE_BLOCK_SIZE,
            window_log: None,
        }
    }
}

impl RsyncableLayout {
    /// This layout with `unit` uncompressed bytes per frame.
    ///
    /// # Errors
    /// Returns [`CodecFailure::RsyncableUnit`] when `unit` is zero: a frame
    /// that covers no bytes cuts nothing.
    pub fn with_unit(self, unit: usize) -> Result<Self, CodecError> {
        if unit == 0 {
            return Err(CodecError::Failed(CodecFailure::RsyncableUnit { unit }));
        }
        Ok(Self { unit, ..self })
    }

    /// This layout with every frame's window set to `2^window_log` bytes.
    ///
    /// # Errors
    /// Returns [`CodecFailure::RsyncableWindowLog`] when `window_log` is below
    /// the zstd minimum (10) or above 27, the largest window a reader accepts.
    pub fn with_window_log(self, window_log: u32) -> Result<Self, CodecError> {
        if !(MIN_WINDOW_LOG..=MAX_RSYNCABLE_WINDOW_LOG).contains(&window_log) {
            return Err(window_log_refusal(window_log));
        }
        Ok(Self {
            window_log: Some(window_log),
            ..self
        })
    }

    /// Uncompressed bytes covered by each frame.
    #[must_use]
    pub const fn unit(&self) -> usize {
        self.unit
    }

    /// The chosen window log, or `None` for the encoder's own window.
    #[must_use]
    pub const fn window_log(&self) -> Option<u32> {
        self.window_log
    }
}

fn encode_zstd(data: &[u8], level: Option<i32>) -> Vec<u8> {
    compress_slice_to_vec(data, zstd_level(level))
}

/// A dictionary-primed encoder context, reused across every block of one
/// rsyncable payload (the dictionary parse and table setup are paid once).
fn dict_compressor(level: Option<i32>, dict: &[u8]) -> Result<DictCompressor, CodecError> {
    let mut cctx: DictCompressor = FrameCompressor::new(zstd_level(level));
    cctx.set_dictionary_from_bytes(dict)
        .map_err(|e| CodecError::Failed(CodecFailure::ZstdEncodeDictionary(e)))?;
    Ok(cctx)
}

fn encode_zstd_with_dict(
    data: &[u8],
    level: Option<i32>,
    dict: &[u8],
) -> Result<Vec<u8>, CodecError> {
    Ok(dict_compressor(level, dict)?.compress_independent_frame(data))
}

/// Encode `data` as independent zstd frames of `layout.unit()` bytes (§8.4).
///
/// When `dict` is present EVERY block is primed with the SAME dictionary —
/// priming is history the encoder sees *before* the block, never state carried
/// *between* blocks, so the blocks remain mutually independent and the cut
/// points stay at exactly the same uncompressed offsets as the undicted
/// encoding. That is the whole point: the dictionary buys density without
/// costing the delta-transfer property.
fn encode_zstd_rsyncable(
    data: &[u8],
    level: Option<i32>,
    dict: Option<&[u8]>,
    layout: RsyncableLayout,
) -> Result<Vec<u8>, CodecError> {
    // Hold compressed frames, not a second raw payload.
    let mut out = Vec::new();
    if dict.is_none() && layout.window_log.is_none() {
        for block in data.chunks(layout.unit) {
            out.extend(encode_zstd(block, level));
        }
        return Ok(out);
    }
    // One encoder context primes the dictionary once and emits an
    // INDEPENDENT frame per block; nothing carries across blocks.
    let mut cctx: DictCompressor = match dict {
        Some(dict) => dict_compressor(level, dict)?,
        None => FrameCompressor::new(zstd_level(level)),
    };
    if let Some(window_log) = layout.window_log {
        let params = CompressionParameters::builder(zstd_level(level))
            .window_log(window_log)
            .build()
            .map_err(|_| window_log_refusal(window_log))?;
        cctx.set_parameters(&params);
    }
    let mut block_out = Vec::new();
    for block in data.chunks(layout.unit) {
        // `compress_independent_frame_into` replaces the buffer today,
        // but make the frame-isolation requirement explicit at this
        // call site instead of depending on that reuse contract.
        block_out.clear();
        cctx.compress_independent_frame_into(block, &mut block_out);
        out.extend_from_slice(&block_out);
    }
    Ok(out)
}

/// Encode one transform. `identity` borrows its input (no copy of the whole
/// payload); every real codec produces an owned buffer.
fn encode_one<'a>(
    name: &str,
    data: &'a [u8],
    options: EncodeOptions<'_>,
    layout: RsyncableLayout,
) -> Result<Cow<'a, [u8]>, CodecError> {
    match name {
        "identity" => Ok(Cow::Borrowed(data)),
        // Deterministic: MTIME 0, XFL 0, OS 255, and bytes that depend only on
        // the payload.
        "gzip" => Ok(Cow::Owned(purrdf_deflate::gzip::compress(
            data,
            purrdf_deflate::Level::DEFAULT,
        ))),
        "zstd" => match options.dict {
            Some(dict) => encode_zstd_with_dict(data, options.zstd_level, dict).map(Cow::Owned),
            None => Ok(Cow::Owned(encode_zstd(data, options.zstd_level))),
        },
        "zstd-rsyncable" => {
            encode_zstd_rsyncable(data, options.zstd_level, options.dict, layout).map(Cow::Owned)
        }
        other => Err(CodecError::Unavailable {
            reason: "unknown-codec",
            detail: CodecUnavailable::WriterCodec(other.to_owned()),
        }),
    }
}

/// Encode `data` through codec names in array order with explicit options (§8.2).
pub fn encode_chain_with_options(
    chain: &[String],
    data: &[u8],
    options: EncodeOptions<'_>,
) -> Result<Vec<u8>, CodecError> {
    encode_chain_source(
        chain,
        Cow::Borrowed(data),
        options,
        RsyncableLayout::default(),
    )
}

/// Encode `data` through codec names in array order with explicit options and
/// a chosen [`RsyncableLayout`] for every `zstd-rsyncable` transform (§8.2).
///
/// With [`RsyncableLayout::default`] the output is byte-identical to
/// [`encode_chain_with_options`]. The layout is not declared in the catalog.
///
/// # Errors
/// As [`encode_chain_with_options`].
pub fn encode_chain_with_layout(
    chain: &[String],
    data: &[u8],
    options: EncodeOptions<'_>,
    layout: RsyncableLayout,
) -> Result<Vec<u8>, CodecError> {
    encode_chain_source(chain, Cow::Borrowed(data), options, layout)
}

pub(crate) fn encode_chain_source(
    chain: &[String],
    mut current: Cow<'_, [u8]>,
    options: EncodeOptions<'_>,
    layout: RsyncableLayout,
) -> Result<Vec<u8>, CodecError> {
    if let Some(level) = options.zstd_level
        && !chain
            .iter()
            .any(|name| matches!(name.as_str(), "zstd" | "zstd-rsyncable"))
    {
        return Err(CodecError::Failed(CodecFailure::UnusedLevel { level }));
    }
    if let Some(dict) = options.dict
        && !chain
            .iter()
            .any(|name| matches!(name.as_str(), "zstd" | "zstd-rsyncable"))
    {
        return Err(CodecError::Failed(CodecFailure::UnusedDictionary {
            bytes: dict.len(),
        }));
    }
    for name in chain {
        // An `identity` step hands back a borrow of `current`: keep `current`
        // as it is rather than copying the payload once per identity step.
        if let Cow::Owned(encoded) = encode_one(name, current.as_ref(), options, layout)? {
            current = Cow::Owned(encoded);
        }
    }
    Ok(current.into_owned())
}

/// Encode `data` through codec names in array order (§8.2).
pub fn encode_chain(chain: &[String], data: &[u8]) -> Result<Vec<u8>, CodecError> {
    encode_chain_with_options(chain, data, EncodeOptions::default())
}

/// One `zstd-rsyncable` block (or the single frame of a plain `zstd` payload)
/// as observed on the wire, without decompressing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZstdBlockInfo {
    /// Declared uncompressed length of the block (§8.4 cut point).
    pub content_len: u64,
    /// Compressed length of this frame in the payload byte stream.
    pub compressed_len: usize,
    /// `Dictionary_ID` named by the frame header, `None` when the block was
    /// encoded without a dictionary.
    pub dictionary_id: Option<u32>,
}

/// Walk an encoded `zstd`/`zstd-rsyncable` payload frame by frame, reporting
/// each block's declared cut point and priming dictionary WITHOUT decompressing.
///
/// This is the observation surface behind the rsyncable guarantee: a policy can
/// check that a payload's cut points sit on the declared `block_size` grid and
/// that every block names the pack's pinned dictionary (§8.4, §8.5).
///
/// # Errors
/// Returns [`CodecError::Failed`] when the byte stream is not an exact sequence
/// of zstd frames, or a frame omits its `Frame_Content_Size`.
pub fn zstd_block_layout(payload: &[u8]) -> Result<Vec<ZstdBlockInfo>, CodecError> {
    use purrdf_zstd::decoding::{
        FrameContentSize, find_frame_compressed_size, read_frame_header_info,
    };

    let mut out = Vec::new();
    let mut rest = payload;
    while !rest.is_empty() {
        let header = read_frame_header_info(rest, false)
            .map_err(|e| CodecError::Failed(CodecFailure::ZstdHeader(e)))?;
        let compressed_len = find_frame_compressed_size(rest)
            .map_err(|e| CodecError::Failed(CodecFailure::ZstdTruncated(e)))?;
        if compressed_len == 0 || compressed_len > rest.len() {
            return Err(CodecError::Failed(CodecFailure::CompressedLength {
                compressed_len,
                remaining: rest.len(),
            }));
        }
        let FrameContentSize::Known(content_len) = header.content_size else {
            return Err(CodecError::Failed(CodecFailure::MissingContentSize));
        };
        out.push(ZstdBlockInfo {
            content_len,
            compressed_len,
            dictionary_id: header.dictionary_id,
        });
        rest = &rest[compressed_len..];
    }
    Ok(out)
}

/// Check the wire bytes of a transformed payload against the structure of the
/// first transform that would decode them, without decoding any block body.
///
/// Folding a blob whose digest is declared stores its wire bytes undecoded, so a
/// payload that cannot be a stream of its declared codec would otherwise fold as
/// sound and fail only when its bytes are first requested. This is the cheap
/// part of that decision, sized by the number of frames or blocks and never by
/// the decoded length:
///
/// * `zstd` and `zstd-rsyncable`: every frame header is readable, a skippable
///   frame is skipped whole, the block headers of every frame reach a last block
///   inside the payload, a content checksum is present when declared, and a
///   dictionary id named by a header is the id of the codec's dictionary.
/// * `gzip`: the payload is not empty, begins with the gzip magic, and is long
///   enough for a header and trailer.
///
/// A corrupt block body, a bad checksum and a wrong gzip length pass this check
/// and are refused by [`BlobEntry::decode`](crate::model::BlobEntry::decode) on
/// the first request for the bytes or their size. Every other codec has no
/// cheap structural check and is accepted here.
///
/// # Errors
/// The codec error the decoder would report for the same structural fault.
pub fn check_chain_structure(chain: &[Codec], data: &[u8]) -> Result<(), CodecError> {
    let Some(codec) = chain.last() else {
        return Ok(());
    };
    match codec.name.as_str() {
        "gzip" => check_gzip_structure(data),
        "zstd" | "zstd-rsyncable" => check_zstd_structure(codec, data),
        _ => Ok(()),
    }
}

fn check_gzip_structure(data: &[u8]) -> Result<(), CodecError> {
    // RFC 1952: a 10-byte header and an 8-byte trailer around the deflate stream.
    const MINIMUM_MEMBER: usize = 18;
    let fault = if data.is_empty() {
        purrdf_deflate::Error::Empty
    } else if !data.starts_with(&[0x1f, 0x8b]) {
        purrdf_deflate::Error::NotGzip
    } else if data.len() < MINIMUM_MEMBER {
        purrdf_deflate::Error::Truncated
    } else {
        return Ok(());
    };
    Err(CodecError::Failed(CodecFailure::Gzip(fault)))
}

fn check_zstd_structure(codec: &Codec, data: &[u8]) -> Result<(), CodecError> {
    use purrdf_zstd::decoding::{
        Dictionary, errors::ReadFrameHeaderError, find_frame_compressed_size,
        read_frame_header_info,
    };

    let mut dictionary_id = None;
    let mut rest = data;
    while !rest.is_empty() {
        match read_frame_header_info(rest, false) {
            Ok(header) => {
                if let Some(id) = header.dictionary_id.filter(|id| *id != 0) {
                    let held = match dictionary_id {
                        Some(held) => held,
                        None => {
                            let held = match codec.dct.as_deref() {
                                Some(raw) => Some(
                                    Dictionary::decode_dict(raw)
                                        .map_err(|e| {
                                            CodecError::Failed(CodecFailure::ZstdDecodeDictionary(
                                                FrameDecoderError::from(e),
                                            ))
                                        })?
                                        .id,
                                ),
                                None => None,
                            };
                            dictionary_id = Some(held);
                            held
                        }
                    };
                    if held != Some(id) {
                        return Err(CodecError::Failed(CodecFailure::ZstdDecode(
                            FrameDecoderError::DictNotProvided { dict_id: id },
                        )));
                    }
                }
            }
            // A skippable frame carries no blocks; its extent is checked below.
            Err(ReadFrameHeaderError::SkipFrame { .. }) => {}
            Err(e) => return Err(CodecError::Failed(CodecFailure::ZstdHeader(e))),
        }
        let frame_len = find_frame_compressed_size(rest)
            .map_err(|e| CodecError::Failed(CodecFailure::ZstdTruncated(e)))?;
        if frame_len == 0 || frame_len > rest.len() {
            return Err(CodecError::Failed(CodecFailure::CompressedLength {
                compressed_len: frame_len,
                remaining: rest.len(),
            }));
        }
        rest = &rest[frame_len..];
    }
    Ok(())
}

/// Reverse a resolved codec chain, last to first (§6.1, §8.2).
///
/// The baseline carries no keys, so every `encrypt`-class codec degrades to
/// `missing-key` (matching the Python reader with `keys=None`).
pub fn decode_chain(chain: &[Codec], data: &[u8]) -> Result<Vec<u8>, CodecError> {
    decode_chain_with_decrypt(chain, data, None)
}

fn decoded_limit(limit: usize) -> CodecError {
    CodecError::Limit { limit }
}

/// Reverse a codec chain, bounding every decoded intermediate and final buffer.
///
/// `limit` caps decoded bytes per transform before output-buffer growth, including
/// identity and empty chains. Encoded input and codec dictionary bytes belong to
/// the caller and are not counted against this bound. Encryption requires the
/// separate keyed reader API and is refused here, as by [`decode_chain`].
///
/// # Errors
/// Returns a codec error for unavailable transforms, corrupt bytes or an output
/// exceeding `limit`. No oversized decoded buffer is returned or retained.
pub fn decode_chain_bounded(
    chain: &[Codec],
    data: &[u8],
    limit: usize,
) -> Result<Vec<u8>, CodecError> {
    decode_chain_with_decrypt_bounded(chain, data, None, limit)
}

/// A caller-supplied encrypt-class transform resolver.
pub type Decryptor<'a> = dyn Fn(&Codec, &[u8]) -> Result<Vec<u8>, CodecError> + 'a;

type BoundedDecryptor<'a> = dyn Fn(&Codec, &[u8], usize) -> Result<Vec<u8>, CodecError> + 'a;

/// Reverse a resolved codec chain, handing encrypt-class transforms to `decrypt`.
pub fn decode_chain_with_decrypt(
    chain: &[Codec],
    data: &[u8],
    decrypt: Option<&Decryptor<'_>>,
) -> Result<Vec<u8>, CodecError> {
    decode_chain_with_decrypt_bounded(chain, data, decrypt, usize::MAX)
}

/// Reverse a chain with a decryptor that enforces `limit` before allocating output.
///
/// This internal callback contract is stronger than the public unbounded
/// decryptor API. Each decrypted output is checked again before the next transform.
pub(crate) fn decode_chain_with_decrypt_bounded(
    chain: &[Codec],
    data: &[u8],
    decrypt: Option<&Decryptor<'_>>,
    limit: usize,
) -> Result<Vec<u8>, CodecError> {
    let bounded_decrypt = |codec: &Codec, data: &[u8], _limit: usize| match decrypt {
        Some(decrypt) => decrypt(codec, data),
        None => Err(CodecError::Unavailable {
            reason: "missing-key",
            detail: CodecUnavailable::MissingKey(codec.name.clone()),
        }),
    };
    decode_chain_with_decrypt_bounded_observed(
        chain,
        data,
        Some(&bounded_decrypt),
        |_| Ok(limit),
        core::convert::identity,
    )
}

/// Reverse a chain while admitting every owned transform output.
///
/// The limit is read before each transform so a cumulative work limiter can
/// reduce the next stage's ceiling after observing the previous one. The
/// observer runs for every real transform, including the final transform, but
/// not for identity steps that retain the existing buffer.
pub(crate) fn decode_chain_with_decrypt_bounded_observed<E>(
    chain: &[Codec],
    data: &[u8],
    decrypt: Option<&BoundedDecryptor<'_>>,
    mut admit: impl FnMut(Option<usize>) -> Result<usize, E>,
    mut map_error: impl FnMut(CodecError) -> E,
) -> Result<Vec<u8>, E> {
    let mut current = Cow::Borrowed(data);
    let has_real_transform = chain
        .iter()
        .any(|codec| codec.name != "identity" || codec.cls == "encrypt");
    for codec in chain.iter().rev() {
        if codec.name == "identity" && codec.cls != "encrypt" && has_real_transform {
            continue;
        }
        let stage_limit = admit(None)?;
        let produced = if codec.cls == "encrypt" {
            let decoded = match decrypt {
                Some(decrypt) => {
                    decrypt(codec, current.as_ref(), stage_limit).map_err(&mut map_error)?
                }
                None => {
                    return Err(map_error(CodecError::Unavailable {
                        reason: "missing-key",
                        detail: CodecUnavailable::MissingKey(codec.name.clone()),
                    }));
                }
            };
            current = Cow::Owned(decoded);
            true
        } else {
            match decode_one(codec, current.as_ref(), stage_limit).map_err(&mut map_error)? {
                Cow::Owned(decoded) => {
                    current = Cow::Owned(decoded);
                    true
                }
                Cow::Borrowed(_) => false,
            }
        };
        if current.len() > stage_limit {
            return Err(map_error(decoded_limit(stage_limit)));
        }
        if produced {
            admit(Some(current.len()))?;
        }
    }
    if chain.is_empty() {
        let final_limit = admit(None)?;
        if current.len() > final_limit {
            return Err(map_error(decoded_limit(final_limit)));
        }
    }
    Ok(current.into_owned())
}

#[cfg(test)]
mod tests {
    use purrdf_zstd::encoding::compress_to_vec;

    use super::*;

    #[test]
    fn bounded_decode_checks_empty_identity_and_every_chain_intermediate() {
        assert_eq!(decode_chain_bounded(&[], b"", 0).unwrap(), b"");
        assert!(decode_chain_bounded(&[], b"x", 0).is_err());
        assert!(decode_chain_bounded(&[Codec::new("identity", "encode")], b"x", 0).is_err());
        assert_eq!(
            decode_chain_bounded(&[Codec::new("identity", "encode")], b"x", 1).unwrap(),
            b"x"
        );
        let raw = b"x";
        let encoded = encode_chain(&["gzip".into(), "gzip".into()], raw).unwrap();
        // Final output fits; the larger inner gzip stream exceeds this bound.
        assert!(
            decode_chain_bounded(
                &[
                    Codec::new("gzip", "compress"),
                    Codec::new("gzip", "compress")
                ],
                &encoded,
                raw.len()
            )
            .is_err()
        );
        assert_eq!(
            decode_chain_bounded(
                &[
                    Codec::new("gzip", "compress"),
                    Codec::new("gzip", "compress")
                ],
                &encoded,
                1024
            )
            .unwrap(),
            raw
        );
    }

    #[test]
    fn identities_adjacent_to_a_transform_do_not_consume_its_work_boundary() {
        let raw = b"x".to_vec();
        for names in [["identity", "gzip"], ["gzip", "identity"]] {
            let names = names.map(str::to_owned);
            let encoded = encode_chain(&names, &raw).unwrap();
            assert!(encoded.len() > raw.len());
            let codecs = names.map(|name| {
                let cls = if name == "identity" {
                    "encode"
                } else {
                    "compress"
                };
                Codec::new(name, cls)
            });
            let remaining = std::cell::Cell::new(raw.len());
            let decoded = decode_chain_with_decrypt_bounded_observed(
                &codecs,
                &encoded,
                None,
                |produced| {
                    if let Some(bytes) = produced {
                        remaining.set(remaining.get().saturating_sub(bytes));
                    }
                    Ok::<_, CodecError>(remaining.get())
                },
                core::convert::identity,
            )
            .expect("identity is work-neutral beside an admitted real transform");
            assert_eq!(decoded, raw);
            assert_eq!(remaining.get(), 0);
        }
    }

    #[test]
    fn encoded_core_codecs_round_trip() {
        let payload = b"stable payload for writer transform parity".repeat(8);
        for name in ["identity", "gzip", "zstd", "zstd-rsyncable"] {
            let encoded = encode_chain(&[name.to_string()], &payload).expect("encodes");
            let decoded = decode_chain(
                &[Codec::new(
                    name,
                    if name == "identity" {
                        "encode"
                    } else {
                        "compress"
                    },
                )],
                &encoded,
            )
            .expect("decodes");
            assert_eq!(decoded, payload);
        }
    }

    #[test]
    fn gzip_encoding_is_deterministic() {
        let payload = b"stable gzip payload".repeat(16);
        assert_eq!(
            encode_chain(&["gzip".to_string()], &payload).unwrap(),
            encode_chain(&["gzip".to_string()], &payload).unwrap()
        );
    }

    #[test]
    fn zstd_rsyncable_decodes_concatenated_frames() {
        // Build a multi-frame zstd stream that mirrors zstd-rsyncable output.
        let block1 = b"first block of rsyncable data ";
        let block2 = b"second block of rsyncable data";
        let mut encoded = compress_to_vec(&block1[..], CompressionLevel::Uncompressed);
        encoded.extend(compress_to_vec(&block2[..], CompressionLevel::Uncompressed));

        let decoded = decode_one(
            &Codec::new("zstd-rsyncable", "compress"),
            &encoded,
            usize::MAX,
        )
        .expect("multi-frame zstd must decode")
        .into_owned();

        let mut expected = block1.to_vec();
        expected.extend_from_slice(block2);
        assert_eq!(decoded, expected);
    }

    /// A deterministic payload whose rows recur at long distances.
    fn layout_payload(len: usize) -> Vec<u8> {
        use std::fmt::Write as _;

        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut text = String::new();
        while text.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            writeln!(
                text,
                "<https://e/s{}> <https://e/p> \"o{}\" .",
                state % 9_973,
                state % 40_009
            )
            .unwrap();
        }
        text.truncate(len);
        text.into_bytes()
    }

    /// The default layout is byte-identical to the unit-65,536 encoder, with and
    /// without a dictionary, and every chosen layout cuts on its own grid and
    /// decodes through the unchanged reader.
    #[test]
    fn rsyncable_layouts_cut_on_their_grid_and_decode_unchanged() {
        let payload = layout_payload(5 * 1024 * 1024 + 13);
        let chain = vec!["zstd-rsyncable".to_string()];
        let codecs = [Codec::new("zstd-rsyncable", "compress")];

        let reference: Vec<u8> = payload
            .chunks(65_536)
            .flat_map(|block| compress_slice_to_vec(block, CompressionLevel::Fastest))
            .collect();
        let default = encode_chain_with_layout(
            &chain,
            &payload,
            EncodeOptions::default(),
            RsyncableLayout::default(),
        )
        .unwrap();
        assert_eq!(default, reference);
        assert_eq!(
            default,
            encode_chain_with_options(&chain, &payload, EncodeOptions::default()).unwrap()
        );

        let corpus = dict_corpus();
        let samples: Vec<&[u8]> = corpus.iter().map(Vec::as_slice).collect();
        let dictionary = crate::dict::raw_content_dict(&samples, 4096).unwrap();
        let with_dict = EncodeOptions {
            dict: Some(&dictionary),
            ..EncodeOptions::default()
        };
        // Reference: the default layout's 64 KiB primed frames, built directly
        // from one primed compressor with no window setting.
        let mut primed = dict_compressor(None, &dictionary).unwrap();
        let mut reference_dict = Vec::new();
        let mut frame = Vec::new();
        for block in payload.chunks(65_536) {
            frame.clear();
            primed.compress_independent_frame_into(block, &mut frame);
            reference_dict.extend_from_slice(&frame);
        }
        assert_eq!(
            encode_chain_with_layout(&chain, &payload, with_dict, RsyncableLayout::default())
                .unwrap(),
            reference_dict
        );

        for (unit, window_log) in [
            (1 << 20, None),
            (4 << 20, None),
            (65_536, Some(27)),
            (4 << 20, Some(27)),
        ] {
            let mut layout = RsyncableLayout::default().with_unit(unit).unwrap();
            if let Some(window_log) = window_log {
                layout = layout.with_window_log(window_log).unwrap();
            }
            let encoded =
                encode_chain_with_layout(&chain, &payload, EncodeOptions::default(), layout)
                    .unwrap();
            assert_eq!(decode_chain(&codecs, &encoded).unwrap(), payload);
            let blocks = zstd_block_layout(&encoded).unwrap();
            assert_eq!(blocks.len(), payload.len().div_ceil(unit));
            let (last, full) = blocks.split_last().unwrap();
            assert!(full.iter().all(|block| block.content_len == unit as u64));
            assert_eq!(last.content_len, (payload.len() - full.len() * unit) as u64);
        }
    }

    /// A window below the unit size still yields frames the reader accepts.
    ///
    /// A frame's block size may not exceed its window (RFC 8878, section
    /// 3.1.1.2), and a run of one byte compresses to a single block as long as
    /// the unit. Window log 15 with 64 KiB units therefore needs blocks cut to
    /// 32 KiB; window log 16, equal to the unit, must keep working.
    #[test]
    fn rsyncable_window_below_the_unit_decodes() {
        let payload = vec![b'x'; 65_536];
        let chain = vec!["zstd-rsyncable".to_string()];
        let codecs = [Codec::new("zstd-rsyncable", "compress")];
        for window_log in [15, 16] {
            let layout = RsyncableLayout::default()
                .with_window_log(window_log)
                .unwrap();
            let encoded =
                encode_chain_with_layout(&chain, &payload, EncodeOptions::default(), layout)
                    .unwrap();
            assert_eq!(
                decode_chain(&codecs, &encoded).unwrap(),
                payload,
                "window log {window_log}"
            );
        }
    }

    /// The window log reaches the encoder: the same 4 MiB units encode to
    /// different bytes with window log 27 than with the encoder's own window.
    #[test]
    fn rsyncable_window_log_changes_the_encoded_frames() {
        let payload = layout_payload(5 * 1024 * 1024);
        let chain = vec!["zstd-rsyncable".to_string()];
        let units = RsyncableLayout::default().with_unit(4 << 20).unwrap();
        let encode = |layout| {
            encode_chain_with_layout(&chain, &payload, EncodeOptions::default(), layout).unwrap()
        };
        assert_ne!(encode(units), encode(units.with_window_log(27).unwrap()));
    }

    /// A zero unit and a window above the reader's 2^27 limit (or below zstd's
    /// minimum) are refused; their valid neighbours are accepted.
    #[test]
    fn rsyncable_layout_refuses_a_zero_unit_and_an_unreadable_window() {
        let base = RsyncableLayout::default();
        assert!(matches!(
            base.with_unit(0),
            Err(CodecError::Failed(CodecFailure::RsyncableUnit { unit: 0 }))
        ));
        assert_eq!(base.with_unit(1).unwrap().unit(), 1);
        for window_log in [9, 28] {
            assert!(matches!(
                base.with_window_log(window_log),
                Err(CodecError::Failed(CodecFailure::RsyncableWindowLog {
                    min: 10,
                    max: 27,
                    ..
                }))
            ));
        }
        for window_log in [10, 27] {
            assert_eq!(
                base.with_window_log(window_log).unwrap().window_log(),
                Some(window_log)
            );
        }
    }

    #[test]
    fn zstd_checksums_are_verified_in_each_concatenated_frame() {
        let first = b"first checksummed frame payload ".repeat(512);
        let second = b"second checksummed frame payload ".repeat(512);
        let expected = [first.as_slice(), second.as_slice()].concat();
        let corpus = dict_corpus();
        let samples: Vec<&[u8]> = corpus.iter().map(Vec::as_slice).collect();
        let dictionary = crate::dict::raw_content_dict(&samples, 4096).unwrap();
        for dictionary in [None, Some(dictionary)] {
            let mut encoder: DictCompressor = FrameCompressor::new(CompressionLevel::Fastest);
            encoder.set_content_checksum(true);
            if let Some(dictionary) = &dictionary {
                encoder.set_dictionary_from_bytes(dictionary).unwrap();
            }
            let frames = [
                encoder.compress_independent_frame(&first),
                encoder.compress_independent_frame(&second),
            ];
            // RFC 8878: bit 2 of each frame descriptor announces its real trailer.
            for frame in &frames {
                assert_ne!(frame[4] & 4, 0, "the encoder must emit a content checksum");
            }
            let encoded = [frames[0].as_slice(), frames[1].as_slice()].concat();
            if dictionary.is_none() {
                purrdf_testkit::golden::check_bytes(
                    &purrdf_testkit::paths::workspace_root!()
                        .join("crates/gts/tests/golden/zstd-checksummed-concat.bin"),
                    &encoded,
                    purrdf_testkit::golden::REGENERATE_ENV,
                )
                .unwrap();
            }
            for name in ["zstd", "zstd-rsyncable"] {
                let mut codec = Codec::new(name, "compress");
                codec.dct.clone_from(&dictionary);
                assert_eq!(
                    decode_chain_bounded(std::slice::from_ref(&codec), &encoded, expected.len())
                        .unwrap(),
                    expected
                );
                for trailer in [frames[0].len() - 1, encoded.len() - 1] {
                    let mut damaged = encoded.clone();
                    damaged[trailer] ^= 1;
                    assert!(matches!(
                        decode_chain_bounded(
                            std::slice::from_ref(&codec),
                            &damaged,
                            expected.len()
                        ),
                        Err(CodecError::Failed(CodecFailure::ZstdDecode(_)))
                    ));
                }
            }
        }
    }

    #[test]
    fn zstd_level_is_per_encode_chain() {
        let payload = b"<https://ex/s> <https://ex/p> \"repeat repeat repeat\" .\n".repeat(2048);

        for codec in ["zstd", "zstd-rsyncable"] {
            let fast = encode_chain_with_options(
                &[codec.to_string()],
                &payload,
                EncodeOptions {
                    zstd_level: Some(1),
                    dict: None,
                },
            )
            .expect("fast zstd encodes");
            let high = encode_chain_with_options(
                &[codec.to_string()],
                &payload,
                EncodeOptions {
                    zstd_level: Some(19),
                    dict: None,
                },
            )
            .expect("high zstd encodes");

            assert!(
                high.len() <= fast.len(),
                "{codec}: level 19 should be no larger than level 1"
            );
            let decoded = decode_chain(&[Codec::new(codec, "compress")], &high)
                .expect("levelled zstd decodes");
            assert_eq!(decoded, payload);
        }
    }

    #[test]
    fn zstd_decode_accepts_payloads_over_former_safety_bound() {
        let payload = vec![b'x'; 16 * 1024 * 1024 + 1];
        let encoded = encode_chain(&["zstd".to_string()], &payload).expect("zstd encodes");
        let decoded = decode_chain(&[Codec::new("zstd", "compress")], &encoded)
            .expect("zstd decoder grows past the former fixed output cap");

        assert_eq!(decoded, payload);
    }

    /// A corpus with enough repeated structure to build a dictionary from,
    /// distinct from the payload it primes (but sharing structure with it —
    /// exactly the case a pack dictionary targets).
    fn dict_corpus() -> Vec<Vec<u8>> {
        (0..400u32)
            .map(|i| {
                format!(
                    "<https://example.org/s{}> <https://example.org/p> \"claim {} about cats\" .\n",
                    i % 37,
                    i
                )
                .into_bytes()
            })
            .collect()
    }

    fn dict_payload() -> Vec<u8> {
        (0..64u32)
            .flat_map(|i| {
                format!(
                    "<https://example.org/s{}> <https://example.org/p> \"claim {} about cats\" .\n",
                    i % 37,
                    i + 10_000
                )
                .into_bytes()
            })
            .collect()
    }

    #[test]
    fn zstd_dict_codec_round_trips_for_both_producers() {
        let owned = dict_corpus();
        let corpus: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
        let payload = dict_payload();

        for dict in [
            crate::dict::raw_content_dict(&corpus, 4096).expect("raw content dict builds"),
            crate::dict::trained_dict(&corpus, 4096).expect("trained dict"),
        ] {
            let encoded = encode_chain_with_options(
                &["zstd".to_string()],
                &payload,
                EncodeOptions {
                    zstd_level: None,
                    dict: Some(&dict),
                },
            )
            .expect("dict-primed zstd encodes");

            let mut codec = Codec::new("zstd", "compress");
            codec.dct = Some(dict);
            let decoded = decode_chain(&[codec], &encoded).expect("dict-primed zstd decodes");
            assert_eq!(decoded, payload);
        }
    }

    #[test]
    fn zstd_dict_codec_rejects_a_mismatched_dictionary() {
        let owned = dict_corpus();
        let corpus: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
        let payload = dict_payload();

        let real_dict = crate::dict::raw_content_dict(&corpus, 4096).expect("dict builds");
        // A dictionary built from unrelated content carries a different dict-id,
        // so the decoder must refuse to substitute it in.
        let other_corpus_owned = [b"an entirely unrelated corpus with different bytes; \
             also not RDF at all, just filler text to reach a usable dictionary size."
            .repeat(64)];
        let other_corpus: Vec<&[u8]> = other_corpus_owned.iter().map(Vec::as_slice).collect();
        let wrong_dict = crate::dict::raw_content_dict(&other_corpus, 4096).expect("dict builds");
        assert_ne!(
            real_dict, wrong_dict,
            "the two dictionaries must actually differ"
        );

        let encoded = encode_chain_with_options(
            &["zstd".to_string()],
            &payload,
            EncodeOptions {
                zstd_level: None,
                dict: Some(&real_dict),
            },
        )
        .expect("dict-primed zstd encodes");

        let mut codec = Codec::new("zstd", "compress");
        codec.dct = Some(wrong_dict);
        let result = decode_chain(&[codec], &encoded);
        assert!(
            result.is_err(),
            "decoding with a mismatched dictionary must fail, not silently succeed"
        );
    }

    /// A payload spanning several rsyncable blocks, built from the same
    /// structure the dictionary corpus carries.
    fn multiblock_payload() -> Vec<u8> {
        (0..4000u32)
            .flat_map(|i| {
                format!(
                    "<https://example.org/s{}> <https://example.org/p> \"claim {} about cats\" .\n",
                    i % 37,
                    i + 10_000
                )
                .into_bytes()
            })
            .collect()
    }

    /// The uncompressed cut points of a `zstd-rsyncable` payload, read from the
    /// frame headers on the wire.
    fn rsyncable_block_sizes(encoded: &[u8]) -> Vec<usize> {
        zstd_block_layout(encoded)
            .expect("an rsyncable payload is an exact sequence of zstd frames")
            .into_iter()
            .map(|block| block.content_len as usize)
            .collect()
    }

    /// (b) A rsyncable+dict frame must cut at exactly the same UNCOMPRESSED
    /// offsets as the same input with no dictionary: priming is pre-block
    /// history, never cross-block state.
    #[test]
    fn zstd_rsyncable_dict_preserves_block_count_and_cut_points() {
        let owned = dict_corpus();
        let corpus: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
        let dict = crate::dict::raw_content_dict(&corpus, 4096).expect("dict builds");
        let payload = multiblock_payload();
        assert!(
            payload.len() > 3 * RSYNCABLE_BLOCK_SIZE,
            "the fixture must span several rsyncable blocks"
        );

        let undicted = encode_chain_with_options(
            &["zstd-rsyncable".to_string()],
            &payload,
            EncodeOptions {
                zstd_level: Some(12),
                dict: None,
            },
        )
        .expect("undicted rsyncable encodes");
        let dicted = encode_chain_with_options(
            &["zstd-rsyncable".to_string()],
            &payload,
            EncodeOptions {
                zstd_level: Some(12),
                dict: Some(&dict),
            },
        )
        .expect("dict-primed rsyncable encodes");

        let expected: Vec<usize> = payload
            .chunks(RSYNCABLE_BLOCK_SIZE)
            .map(<[u8]>::len)
            .collect();
        assert_eq!(
            rsyncable_block_sizes(&undicted),
            expected,
            "the undicted encoding cuts on the fixed block grid"
        );
        assert_eq!(
            rsyncable_block_sizes(&dicted),
            expected,
            "a dictionary must not move a single rsyncable cut point"
        );
    }

    /// (a) rsyncable + dict is lossless, and (h) every primed block carries the
    /// dictionary's own `Dictionary_ID` in its zstd frame header.
    #[test]
    fn zstd_rsyncable_dict_round_trips_and_every_block_names_the_dict_id() {
        let owned = dict_corpus();
        let corpus: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
        let payload = multiblock_payload();

        for dict in [
            crate::dict::raw_content_dict(&corpus, 4096).expect("raw content dict builds"),
            crate::dict::trained_dict(&corpus, 4096).expect("trained dict"),
        ] {
            let encoded = encode_chain_with_options(
                &["zstd-rsyncable".to_string()],
                &payload,
                EncodeOptions {
                    zstd_level: Some(12),
                    dict: Some(&dict),
                },
            )
            .expect("dict-primed rsyncable encodes");

            let mut codec = Codec::new("zstd-rsyncable", "compress");
            codec.dct = Some(dict.clone());
            let decoded =
                decode_chain(&[codec], &encoded).expect("dict-primed rsyncable round trips");
            assert_eq!(decoded, payload, "rsyncable + dict must be lossless");

            let dict_id = crate::dict::dictionary_id(&dict).expect("finalized dict carries an id");
            assert_ne!(dict_id, 0, "a finalized zstd dictionary has a non-zero id");
            let layout = zstd_block_layout(&encoded).expect("every zstd frame header parses");
            assert!(!layout.is_empty(), "at least one rsyncable block emitted");
            assert!(
                layout
                    .iter()
                    .all(|block| block.dictionary_id == Some(dict_id)),
                "every rsyncable block must name the priming dictionary's id: {layout:?}"
            );
        }
    }

    #[test]
    fn a_dictionary_without_a_zstd_family_transform_is_a_hard_error() {
        let payload = b"payload".repeat(8);
        let dict = vec![0u8; 64];
        let err = encode_chain_with_options(
            &["gzip".to_string()],
            &payload,
            EncodeOptions {
                zstd_level: None,
                dict: Some(&dict),
            },
        )
        .expect_err("a dict with nothing to prime must be a hard error");
        assert!(matches!(err, CodecError::Failed(_)));
    }

    fn zstd_codec(dct: Option<Vec<u8>>) -> Codec {
        Codec {
            dct,
            ..Codec::new("zstd", "compress")
        }
    }

    #[test]
    fn structure_check_refuses_a_zstd_payload_that_is_not_a_frame_stream() {
        let chain = [zstd_codec(None)];
        let wire = encode_chain(&["zstd".to_string()], b"structured payload").unwrap();
        check_chain_structure(&chain, &wire).expect("a sound frame passes");
        assert!(check_chain_structure(&chain, b"not zstd at all").is_err());
        assert!(check_chain_structure(&chain, &wire[..wire.len() - 1]).is_err());
    }

    #[test]
    fn structure_check_refuses_a_frame_that_names_an_absent_dictionary() {
        let corpus: Vec<Vec<u8>> = (0..200u32)
            .map(|i| format!("<https://example.org/s{}> \"claim {i}\" .\n", i % 19).into_bytes())
            .collect();
        let slices: Vec<&[u8]> = corpus.iter().map(Vec::as_slice).collect();
        let dict = crate::dict::raw_content_dict(&slices, 4096).expect("dict builds");
        let wire = encode_chain_with_options(
            &["zstd".to_string()],
            b"claim 7 about cats",
            EncodeOptions {
                dict: Some(&dict),
                ..EncodeOptions::default()
            },
        )
        .expect("primed frame encodes");
        assert!(check_chain_structure(&[zstd_codec(Some(dict))], &wire).is_ok());
        assert!(check_chain_structure(&[zstd_codec(None)], &wire).is_err());
    }

    #[test]
    fn structure_check_refuses_a_gzip_payload_without_magic_or_a_trailer() {
        let chain = [Codec::new("gzip", "compress")];
        assert!(check_chain_structure(&chain, b"").is_err());
        assert!(check_chain_structure(&chain, b"plain text, not gzip").is_err());
        assert!(check_chain_structure(&chain, &[0x1f, 0x8b, 0x08]).is_err());
        let wire = encode_chain(&["gzip".to_string()], b"gzip body").unwrap();
        assert!(check_chain_structure(&chain, &wire).is_ok());
    }

    /// A lazy entry whose structure is sound but whose block body is corrupt
    /// passes the structural check and is refused by the first request for its
    /// bytes, as a typed failure and never a panic.
    #[test]
    fn a_corrupt_block_body_passes_the_structure_check_and_fails_on_first_request() {
        let chain = [zstd_codec(None)];
        let mut wire = encode_chain(&["zstd".to_string()], &b"body ".repeat(64)).unwrap();
        let last = wire.len() - 1;
        wire[last] ^= 0xff;
        let middle = wire.len() / 2;
        wire[middle] ^= 0xff;
        check_chain_structure(&chain, &wire).expect("the frame structure is sound");
        let mut entry = crate::model::BlobEntry::lazy(wire, chain.to_vec());
        assert!(matches!(entry.decoded_len(), Err(CodecError::Failed(_))));
        assert!(entry.decode().is_err());
    }
}
