// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The workspace's one JSON string-body escape law (RFC 8259 §7).
//!
//! Every PurRDF writer that emits a JSON string escapes its body here. The law
//! lives in this lexical leaf, beside the
//! [`find_first_json_string_special`] class it scans with, because it is the one
//! crate every JSON-emitting crate already reaches — including the GTS container
//! crate, which deliberately does not depend on `purrdf-core`.
//!
//! RFC 8259 admits more than one spelling of the same string, and the writers
//! that share this law already emit fixed bytes that their goldens and digests
//! pin. [`JsonEscapes`] names the four spellings in use; every one of them
//! writes `\"`, `\\`, `\n`, `\r` and `\t`, writes each other escaped scalar as
//! `\u` plus four lowercase hex digits (a UTF-16 surrogate pair above U+FFFF),
//! and never escapes `/`. They differ only in which further scalars are
//! escaped and how; every scalar a spelling does not escape — U+2028 and
//! U+2029 included — is written as itself.
//!
//! The body is written as a sequence of `&str` pieces to a caller-supplied
//! sink, so a writer whose output is not a `String` pays no intermediate
//! buffer. Clean runs are found by a chunked byte-class scan and handed over
//! whole; only a stop byte goes through the per-`char` table. Every stop byte
//! is ASCII or a UTF-8 lead byte, so each run ends on a `char` boundary, and
//! every rule maps one `char` independently, so escaping a string's fragments
//! one by one gives the same bytes as escaping the whole.

use crate::allocation::{Admission, Memory, Resident, StorageError};
use std::borrow::Cow;

use crate::scan::{ByteClass, byte_run_count, find_byte, find_first_json_string_special};

/// Which JSON string spelling a writer emits. All four are valid RFC 8259
/// string bodies and decode to the same text; the choice is fixed by the bytes
/// a writer has always produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonEscapes {
    /// Only what RFC 8259 requires: `\"`, `\\`, `\n`, `\r`, `\t`, and every
    /// other C0 control (U+0000–U+001F) as `\u00xx`. DEL and the C1 controls
    /// are written raw. The SPARQL results JSON writer's spelling.
    Minimal,
    /// [`Minimal`](Self::Minimal), with BACKSPACE and FORM FEED as the short
    /// escapes `\b` and `\f`: every short escape RFC 8259 names except `\/`.
    /// The spelling `serde_json` and Python's `json.dumps` use for controls.
    ShortForms,
    /// [`Minimal`](Self::Minimal), and every other Unicode `Cc` scalar — DEL
    /// (U+007F) and the C1 block (U+0080–U+009F) — as `\u00xx` as well, so the
    /// output carries no raw control scalar at all. The GTS proof and
    /// replication reports' spelling.
    Controls,
    /// [`ShortForms`](Self::ShortForms), and every scalar outside printable
    /// ASCII — DEL and all non-ASCII — as `\uxxxx`, astral scalars as a UTF-16
    /// surrogate pair, so the output is pure printable ASCII. Python's
    /// `json.dumps` with its default `ensure_ascii=True`, byte for byte.
    Ascii,
}

/// The stop bytes of [`JsonEscapes::Controls`]: the
/// [`find_first_json_string_special`] class plus DEL and `0xC2`, the lead byte
/// of every C1 control (U+0080–U+009F is `C2 80`–`C2 9F`). A `0xC2` stop that
/// leads a non-control scalar (U+00A0–U+00BF) is written as itself.
const CONTROLS_STOP_TABLE: [u8; 256] = {
    let mut table = [0_u8; 256];
    let mut b = 0;
    while b < 0x20 {
        table[b] = 1;
        b += 1;
    }
    table[b'"' as usize] = 1;
    table[b'\\' as usize] = 1;
    table[0x7F] = 1;
    table[0xC2] = 1;
    table
};

const CONTROLS_STOPS: ByteClass<{ byte_run_count(&CONTROLS_STOP_TABLE) }> =
    ByteClass::from_table(CONTROLS_STOP_TABLE);

/// The stop bytes of [`JsonEscapes::Ascii`]: the
/// [`find_first_json_string_special`] class plus DEL and every byte of a
/// non-ASCII scalar (only a lead byte is ever reached, since a stop consumes
/// its whole scalar).
const ASCII_STOP_TABLE: [u8; 256] = {
    let mut table = [0_u8; 256];
    let mut b = 0;
    while b < 0x20 {
        table[b] = 1;
        b += 1;
    }
    table[b'"' as usize] = 1;
    table[b'\\' as usize] = 1;
    let mut high = 0x7F;
    while high <= 0xFF {
        table[high] = 1;
        high += 1;
    }
    table
};

const ASCII_STOPS: ByteClass<{ byte_run_count(&ASCII_STOP_TABLE) }> =
    ByteClass::from_table(ASCII_STOP_TABLE);

/// The offset of the first [`JsonEscapes::Ascii`] stop byte, or `None`.
#[inline(never)]
fn find_first_json_ascii_stop(bytes: &[u8]) -> Option<usize> {
    ASCII_STOPS.find_first(bytes)
}

/// The offset of the first [`JsonEscapes::Controls`] stop byte, or `None`.
///
/// Out of line, so the class compiles to one kernel with its runs folded in as
/// constants whichever writer calls it.
#[inline(never)]
fn find_first_json_controls_stop(bytes: &[u8]) -> Option<usize> {
    CONTROLS_STOPS.find_first(bytes)
}

impl JsonEscapes {
    /// Whether BACKSPACE and FORM FEED take their short escapes.
    const fn short_forms(self) -> bool {
        matches!(self, Self::ShortForms | Self::Ascii)
    }
}

/// Emit `\u` and the four lowercase hex digits of one UTF-16 code unit as one
/// six-byte piece, so a sink is called once per escape.
#[inline]
fn emit_u_escape<E>(unit: u16, emit: &mut impl FnMut(&str) -> Result<(), E>) -> Result<(), E> {
    let mut piece = *b"\\u0000";
    // Proof: two bytes encode to exactly the four digits of the slot.
    purrdf_hash::hex::encode_to_slice(&unit.to_be_bytes(), &mut piece[2..])
        .unwrap_or_else(|_| unreachable!("four digit slot"));
    // Proof: every byte is ASCII (`\`, `u` and lowercase hex digits).
    let text = core::str::from_utf8(&piece).unwrap_or_else(|_| unreachable!("ASCII escape"));
    emit(text)
}

/// Write the JSON string BODY of `value` — everything between the quotes — as
/// a sequence of pieces passed to `emit`, spelled per `escapes`.
///
/// # Examples
///
/// ```rust
/// use purrdf_lex::json_escape::{JsonEscapes, escape_body};
///
/// let mut out = String::new();
/// escape_body("a\"b\u{8}\u{7f}", JsonEscapes::Minimal, |piece| out.push_str(piece));
/// assert_eq!(out, "a\\\"b\\u0008\u{7f}");
/// ```
#[inline]
pub fn escape_body(value: &str, escapes: JsonEscapes, mut emit: impl FnMut(&str)) {
    let result = try_escape_body(value, escapes, |piece| {
        emit(piece);
        Ok::<(), core::convert::Infallible>(())
    });
    match result {
        Ok(()) => {}
        Err(never) => match never {},
    }
}

/// Emit the same string spelling through a fallible caller-owned sink.
/// No temporary string is created, and the first refusal stops escaping.
///
/// # Errors
///
/// Returns the sink's original error unchanged.
pub fn try_escape_body<E>(
    value: &str,
    escapes: JsonEscapes,
    mut emit: impl FnMut(&str) -> Result<(), E>,
) -> Result<(), E> {
    let mut rest = value;
    while !rest.is_empty() {
        let run = match escapes {
            JsonEscapes::Controls => find_first_json_controls_stop(rest.as_bytes()),
            JsonEscapes::Ascii => find_first_json_ascii_stop(rest.as_bytes()),
            JsonEscapes::Minimal | JsonEscapes::ShortForms => {
                find_first_json_string_special(rest.as_bytes())
            }
        }
        .unwrap_or(rest.len());
        if run > 0 {
            emit(&rest[..run])?;
            rest = &rest[run..];
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        let width = ch.len_utf8();
        match ch {
            '"' => emit("\\\""),
            '\\' => emit("\\\\"),
            '\n' => emit("\\n"),
            '\r' => emit("\\r"),
            '\t' => emit("\\t"),
            '\u{8}' if escapes.short_forms() => emit("\\b"),
            '\u{c}' if escapes.short_forms() => emit("\\f"),
            c if u32::from(c) < 0x20
                || (escapes == JsonEscapes::Controls && c.is_control())
                || (escapes == JsonEscapes::Ascii && u32::from(c) >= 0x7F) =>
            {
                let mut units = [0_u16; 2];
                for &unit in c.encode_utf16(&mut units).iter() {
                    emit_u_escape(unit, &mut emit)?;
                }
                Ok(())
            }
            // A `0xC2` stop that is not a C1 control: the scalar is written raw.
            _ => emit(&rest[..width]),
        }?;
        rest = &rest[width..];
    }
    Ok(())
}

/// Append the JSON string body of `value` to `out`, spelled per `escapes`.
///
/// ```rust
/// use purrdf_lex::json_escape::{JsonEscapes, push_body};
///
/// let mut out = String::from("x=");
/// push_body(&mut out, "tab\there\u{85}", JsonEscapes::Controls);
/// assert_eq!(out, "x=tab\\there\\u0085");
/// ```
#[inline]
pub fn push_body(out: &mut String, value: &str, escapes: JsonEscapes) {
    escape_body(value, escapes, |piece| out.push_str(piece));
}

/// Append `value` to `out` as a whole JSON string: the body spelled per
/// `escapes`, between double quotes.
///
/// ```rust
/// use purrdf_lex::json_escape::{JsonEscapes, push_string};
///
/// let mut out = String::new();
/// push_string(&mut out, "line\u{c}feed", JsonEscapes::ShortForms);
/// assert_eq!(out, "\"line\\ffeed\"");
/// ```
#[inline]
pub fn push_string(out: &mut String, value: &str, escapes: JsonEscapes) {
    out.push('"');
    push_body(out, value, escapes);
    out.push('"');
}

/// Append the same whole JSON string with original native storage admission.
///
/// # Errors
///
/// Returns checked layout, allocator or caller admission refusal before growth.
pub fn push_string_with_memory<S: Admission + ?Sized>(
    out: &mut String,
    value: &str,
    escapes: JsonEscapes,
    memory: &mut Memory<'_, S>,
) -> Result<(), StorageError> {
    memory.push_char(out, '"')?;
    try_escape_body(value, escapes, |piece| memory.push_str(out, piece))?;
    memory.push_char(out, '"')
}

/// What is wrong with a JSON escape (RFC 8259 §7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonEscapeErrorKind {
    /// The input ends inside the escape.
    Truncated,
    /// The backslash is followed by something other than `"`, `\`, `/`, `b`,
    /// `f`, `n`, `r`, `t` or `u`.
    BadEscape,
    /// A `\u` is not followed by four hex digits.
    BadHex,
    /// A high surrogate (`\uD800`-`\uDBFF`) is not followed by a `\u` low
    /// surrogate.
    UnpairedHigh,
    /// A low surrogate (`\uDC00`-`\uDFFF`) with no high surrogate before it.
    UnpairedLow,
    /// Original physical admission or allocator refusal.
    Storage(StorageError),
}

/// A refused JSON escape: what is wrong, and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonEscapeError {
    /// What is wrong.
    pub kind: JsonEscapeErrorKind,
    /// The byte offset, in the input handed to the decoder, of the defect: the
    /// escape's backslash, a digit that is not one, or the missing low
    /// surrogate's position.
    pub offset: usize,
}

impl JsonEscapeError {
    const fn at(kind: JsonEscapeErrorKind, offset: usize) -> Self {
        Self { kind, offset }
    }
}

impl core::fmt::Display for JsonEscapeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if let JsonEscapeErrorKind::Storage(error) = self.kind {
            return write!(f, "{error} (byte {})", self.offset);
        }
        let what = match self.kind {
            JsonEscapeErrorKind::Storage(_) => unreachable!("handled above"),
            JsonEscapeErrorKind::Truncated => "the input ends inside an escape",
            JsonEscapeErrorKind::BadEscape => {
                "a backslash must be followed by one of `\"`, `\\`, `/`, `b`, `f`, `n`, `r`, `t` \
                 or `u`"
            }
            JsonEscapeErrorKind::BadHex => "`\\u` must be followed by four hexadecimal digits",
            JsonEscapeErrorKind::UnpairedHigh => {
                "a high surrogate must be followed by a `\\u` low surrogate"
            }
            JsonEscapeErrorKind::UnpairedLow => "a low surrogate has no high surrogate before it",
        };
        write!(f, "{what} (byte {})", self.offset)
    }
}

impl std::error::Error for JsonEscapeError {}

impl thin_rust_error::StructuredError for JsonEscapeErrorKind {
    thin_rust_error::error_visit! {
        Truncated => "json-escape-truncated" {},
        BadEscape => "json-escape-invalid" {},
        BadHex => "json-escape-bad-hex" {},
        UnpairedHigh => "json-escape-unpaired-high" {},
        UnpairedLow => "json-escape-unpaired-low" {},
        Storage(error) => "json-escape-storage" { "cause" => Cause(error) },
    }
}

impl thin_rust_error::StructuredError for JsonEscapeError {
    thin_rust_error::error_visit! {
        @record self { kind, offset } => "json-escape" {
            "kind" => Cause(&self.kind),
            "offset" => ByteCount(self.offset as u128),
        }
    }
}

/// The four hex digits at the start of `bytes` as one UTF-16 code unit: the
/// `4HEXDIG` of a `\u` escape, read without judging it as a scalar.
///
/// For a reader that validates a string's escape syntax but keeps its text
/// raw, where RFC 8259's grammar admits an unpaired surrogate. [`decode_u_escape`]
/// is the decoder.
///
/// # Errors
///
/// [`JsonEscapeError`], with its offset into `bytes`.
///
/// ```rust
/// use purrdf_lex::json_escape::code_unit;
///
/// assert_eq!(code_unit(b"d800"), Ok(0xD800));
/// assert!(code_unit(b"+041").is_err());
/// ```
pub fn code_unit(bytes: &[u8]) -> Result<u32, JsonEscapeError> {
    let mut unit = 0_u32;
    for k in 0..4 {
        let Some(&byte) = bytes.get(k) else {
            return Err(JsonEscapeError::at(JsonEscapeErrorKind::Truncated, k));
        };
        let digit = purrdf_hash::hex::nibble(byte)
            .ok_or_else(|| JsonEscapeError::at(JsonEscapeErrorKind::BadHex, k))?;
        unit = (unit << 4) | u32::from(digit);
    }
    Ok(unit)
}

/// Decode a `\u` escape whose four digits begin `bytes` (the `\u` itself
/// already consumed): the scalar and the bytes consumed from `bytes` — `4`, or
/// `10` when a high surrogate takes the `\uXXXX` low surrogate after it.
///
/// RFC 8259 §7 spells a scalar above U+FFFF as a UTF-16 surrogate pair, and
/// an unpaired surrogate denotes no character: it is refused, never replaced
/// with U+FFFD, because a replacement character is a silent corruption. Every
/// digit is read by [`purrdf_hash::hex::nibble`], so a sign is not a digit.
///
/// # Errors
///
/// [`JsonEscapeError`], with its offset into `bytes`.
///
/// ```rust
/// use purrdf_lex::json_escape::{JsonEscapeErrorKind, decode_u_escape};
///
/// assert_eq!(decode_u_escape(b"0041"), Ok(('A', 4)));
/// assert_eq!(decode_u_escape(b"d83d\\ude00"), Ok(('\u{1f600}', 10)));
/// let lone_low = decode_u_escape(b"de00").unwrap_err();
/// assert_eq!(lone_low.kind, JsonEscapeErrorKind::UnpairedLow);
/// let lone_high = decode_u_escape(b"d83d!").unwrap_err();
/// assert_eq!((lone_high.kind, lone_high.offset), (JsonEscapeErrorKind::UnpairedHigh, 4));
/// ```
pub fn decode_u_escape(bytes: &[u8]) -> Result<(char, usize), JsonEscapeError> {
    let first = code_unit(bytes)?;
    let scalar = match first {
        0xDC00..=0xDFFF => {
            return Err(JsonEscapeError::at(JsonEscapeErrorKind::UnpairedLow, 0));
        }
        0xD800..=0xDBFF => {
            if bytes.get(4) != Some(&b'\\') || bytes.get(5) != Some(&b'u') {
                return Err(JsonEscapeError::at(JsonEscapeErrorKind::UnpairedHigh, 4));
            }
            let second = code_unit(&bytes[6..]).map_err(|error| JsonEscapeError {
                offset: 6 + error.offset,
                ..error
            })?;
            if !(0xDC00..=0xDFFF).contains(&second) {
                return Err(JsonEscapeError::at(JsonEscapeErrorKind::UnpairedHigh, 4));
            }
            let pair = 0x1_0000 + ((first - 0xD800) << 10) + (second - 0xDC00);
            return char::from_u32(pair)
                .map(|c| (c, 10))
                .ok_or(JsonEscapeError::at(JsonEscapeErrorKind::UnpairedHigh, 4));
        }
        unit => unit,
    };
    // Every unit outside the surrogate block is a scalar.
    char::from_u32(scalar)
        .map(|c| (c, 4))
        .ok_or(JsonEscapeError::at(JsonEscapeErrorKind::BadHex, 0))
}

/// Decode the escape whose backslash is the first byte of `bytes`: the scalar
/// and the bytes the escape spans (`2`, `6`, or `12` for a surrogate pair).
///
/// ```text
/// escape = %x5C ( %x22 / %x5C / %x2F / %x62 / %x66 / %x6E / %x72 / %x74 / %x75 4HEXDIG )
/// ```
///
/// # Errors
///
/// [`JsonEscapeError`], with its offset into `bytes`.
///
/// ```rust
/// use purrdf_lex::json_escape::decode_escape;
///
/// assert_eq!(decode_escape(b"\\/rest"), Ok(('/', 2)));
/// assert_eq!(decode_escape(b"\\u00e9"), Ok(('é', 6)));
/// assert!(decode_escape(b"\\x41").is_err());
/// ```
pub fn decode_escape(bytes: &[u8]) -> Result<(char, usize), JsonEscapeError> {
    let Some(&letter) = bytes.get(1) else {
        return Err(JsonEscapeError::at(JsonEscapeErrorKind::Truncated, 0));
    };
    let short = match letter {
        b'"' => '"',
        b'\\' => '\\',
        b'/' => '/',
        b'b' => '\u{8}',
        b'f' => '\u{c}',
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        b'u' => {
            return decode_u_escape(&bytes[2..])
                .map(|(c, consumed)| (c, 2 + consumed))
                .map_err(|error| JsonEscapeError {
                    offset: 2 + error.offset,
                    ..error
                });
        }
        _ => return Err(JsonEscapeError::at(JsonEscapeErrorKind::BadEscape, 0)),
    };
    Ok((short, 2))
}

/// A JSON string body (the text between the quotes) with every escape
/// decoded, borrowed when it holds none.
///
/// The one decoder behind every PurRDF JSON reader. It decodes escapes only:
/// every other scalar is copied as itself, so a reader that must refuse raw
/// control characters (RFC 8259 §7) checks for them where it finds the
/// string's end — the scan it already runs.
///
/// # Errors
///
/// [`JsonEscapeError`], with its offset into `body`.
///
/// ```rust
/// use purrdf_lex::json_escape::unescape;
///
/// assert_eq!(unescape(r"a\nbé😀").unwrap(), "a\nbé\u{1f600}");
/// assert!(matches!(unescape("plain").unwrap(), std::borrow::Cow::Borrowed("plain")));
/// assert!(unescape(r"\udc00").is_err());
/// ```
pub fn unescape(body: &str) -> Result<Cow<'_, str>, JsonEscapeError> {
    unescape_with_memory(body, &mut Memory::new(&mut Resident))
}

/// Measure the exact decoded UTF-8 extent without retaining the decoded bytes.
///
/// # Errors
/// Returns the first invalid escape and its offset.
pub(crate) fn decoded_len(body: &str) -> Result<usize, JsonEscapeError> {
    let mut length = 0;
    if let Some(first) = find_escape(body.as_bytes()) {
        walk_escaped(body, first, |text, _| {
            // An escape's decoded UTF-8 is never longer than its wire spelling.
            length += text.len();
            Ok(())
        })?;
    } else {
        length = body.len();
    }
    Ok(length)
}

#[inline]
fn find_escape(bytes: &[u8]) -> Option<usize> {
    match bytes.first() {
        Some(b'\\') => Some(0),
        None => None,
        _ => find_byte(bytes, b'\\'),
    }
}

fn walk_escaped(
    body: &str,
    first: usize,
    mut visit: impl FnMut(&str, usize) -> Result<(), JsonEscapeError>,
) -> Result<(), JsonEscapeError> {
    let bytes = body.as_bytes();
    if first != 0 {
        visit(&body[..first], first)?;
    }
    let mut at = first;
    loop {
        let (decoded, width) = decode_escape(&bytes[at..]).map_err(|error| JsonEscapeError {
            offset: at + error.offset,
            ..error
        })?;
        visit(decoded.encode_utf8(&mut [0; 4]), at)?;
        at += width;
        // A backslash starts on a UTF-8 boundary, as does the end of an escape.
        let run = find_escape(&bytes[at..]).map_or(bytes.len(), |next| at + next);
        if run != at {
            visit(&body[at..run], at)?;
        }
        if run == bytes.len() {
            return Ok(());
        }
        at = run;
    }
}

/// Decode through the original caller's admission before creating escaped text.
/// # Errors
/// Returns the original escape defect or typed physical refusal.
pub fn unescape_with_memory<'a, S: Admission + ?Sized>(
    body: &'a str,
    memory: &mut Memory<'_, S>,
) -> Result<Cow<'a, str>, JsonEscapeError> {
    unescape_measured_with_memory(body, body.len(), memory)
}

pub(crate) fn unescape_measured_with_memory<'a, S: Admission + ?Sized>(
    body: &'a str,
    capacity: usize,
    memory: &mut Memory<'_, S>,
) -> Result<Cow<'a, str>, JsonEscapeError> {
    let bytes = body.as_bytes();
    let Some(first) = find_escape(bytes) else {
        return Ok(Cow::Borrowed(body));
    };
    let mut out = String::new();
    memory
        .reserve_string(&mut out, capacity)
        .map_err(|error| JsonEscapeError::at(JsonEscapeErrorKind::Storage(error), first))?;
    let result = walk_escaped(body, first, |text, at| {
        memory
            .push_str(&mut out, text)
            .map_err(|error| JsonEscapeError::at(JsonEscapeErrorKind::Storage(error), at))
    });
    match result {
        Ok(()) => Ok(Cow::Owned(out)),
        Err(error) => {
            memory.release_string(out).map_err(|storage| {
                JsonEscapeError::at(JsonEscapeErrorKind::Storage(storage), error.offset)
            })?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod decode_tests {
    use super::{JsonEscapeErrorKind, decode_escape, decode_u_escape, unescape};

    #[test]
    fn a_lone_low_surrogate_is_refused() {
        for body in [r"\udc00", r"\uDFFF", r"a\uDC00b", r"\udc00\ud800"] {
            let error = unescape(body).unwrap_err();
            assert_eq!(error.kind, JsonEscapeErrorKind::UnpairedLow, "{body}");
        }
    }

    #[test]
    fn a_lone_or_badly_paired_high_surrogate_is_refused() {
        for body in [
            r"\ud800",
            r"\ud800x",
            r"\ud800\n",
            r"\ud800\u0041",
            r"\ud800\ud800",
        ] {
            let error = unescape(body).unwrap_err();
            assert_eq!(error.kind, JsonEscapeErrorKind::UnpairedHigh, "{body}");
        }
    }

    #[test]
    fn a_valid_pair_and_a_plain_unit_decode() {
        assert_eq!(unescape(r"\ud83d\ude00").unwrap(), "\u{1f600}");
        assert_eq!(unescape(r"\uD800\uDC00").unwrap(), "\u{10000}");
        assert_eq!(unescape(r"\u0041").unwrap(), "A");
        assert_eq!(decode_u_escape(b"0041"), Ok(('A', 4)));
    }

    #[test]
    fn a_signed_or_short_unit_is_refused_where_the_digits_are() {
        let error = decode_escape(b"\\u+041").unwrap_err();
        assert_eq!((error.kind, error.offset), (JsonEscapeErrorKind::BadHex, 2));
        let error = decode_escape(b"\\u00").unwrap_err();
        assert_eq!(
            (error.kind, error.offset),
            (JsonEscapeErrorKind::Truncated, 4)
        );
        let error = unescape(r"ab\q").unwrap_err();
        assert_eq!(
            (error.kind, error.offset),
            (JsonEscapeErrorKind::BadEscape, 2)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        JsonEscapes, find_first_json_ascii_stop, find_first_json_controls_stop, push_body,
    };
    use std::fmt::Write as _;

    /// A `\uXXXX` escape reaches a sink as one piece, so a bounded or
    /// counting sink pays once per escape and not once per digit.
    #[test]
    fn a_control_escape_is_one_piece() {
        let mut pieces = Vec::new();
        super::escape_body("a\u{1}\u{7f}", JsonEscapes::Controls, |piece| {
            pieces.push(piece.to_owned());
        });
        assert_eq!(pieces, ["a", "\\u0001", "\\u007f"]);
    }

    /// The per-`char` escapers the law replaced, one per spelling, kept verbatim
    /// as the oracle.
    fn reference(value: &str, escapes: JsonEscapes) -> String {
        let mut out = String::new();
        for ch in value.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{08}' if escapes != JsonEscapes::Minimal && escapes != JsonEscapes::Controls => {
                    out.push_str("\\b");
                }
                '\u{0c}' if escapes != JsonEscapes::Minimal && escapes != JsonEscapes::Controls => {
                    out.push_str("\\f");
                }
                c if escapes == JsonEscapes::Ascii && (c as u32) >= 0x7F => {
                    let mut units = [0_u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        let _ = write!(out, "\\u{unit:04x}");
                    }
                }
                c if escapes == JsonEscapes::Controls && c.is_control() => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c if (c as u32) < 0x20 => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out
    }

    const ALL: [JsonEscapes; 4] = [
        JsonEscapes::Minimal,
        JsonEscapes::ShortForms,
        JsonEscapes::Controls,
        JsonEscapes::Ascii,
    ];

    #[test]
    fn every_spelling_matches_its_reference_on_fixed_cases() {
        let cases = [
            "",
            "plain ascii text 0123456789 ~!@#$%^&*()_+-=[]{};':,./<>?",
            "\"",
            "\\",
            "\n\r\t",
            "\u{0}\u{1}\u{8}\u{c}\u{1f}",
            "\u{7f}",
            "\u{80}\u{85}\u{9f}\u{a0}\u{bf}\u{c0}",
            "caf\u{e9} \u{4e2d}\u{6587} \u{1f431}",
            "mixed \"quoted\" \\ back\\slash\n\ttab \u{e9}\u{1}end",
            "\u{2028}\u{2029}\u{feff}\u{e9}\"",
            "a/b",
            "sixteen byte run\u{1}sixteen byte run\u{7f}sixteen byte run\u{85}tail",
        ];
        for escapes in ALL {
            for case in cases {
                let mut fast = String::from("prefix");
                push_body(&mut fast, case, escapes);
                assert_eq!(
                    fast,
                    format!("prefix{}", reference(case, escapes)),
                    "{escapes:?} {case:?}"
                );
            }
        }
    }

    #[test]
    fn every_spelling_matches_its_reference_on_generated_values() {
        // Fixed-seed SplitMix64, so every run draws the same inputs. The
        // alphabet weights the stop bytes and their near neighbours.
        let alphabet: Vec<char> = "ab \"\\/\n\r\t\u{0}\u{8}\u{c}\u{1f}\u{20}\u{7e}\u{7f}\u{80}\u{9f}\u{a0}\u{bf}\u{e9}\u{2028}\u{1f431}"
            .chars()
            .collect();
        let mut state: u64 = 0x5EED_1234_ABCD_0042;
        let mut next = || purrdf_testkit::rng::splitmix64_next(&mut state);
        for _ in 0..2_000 {
            let len = usize::try_from(next() % 70).expect("below 70");
            let value: String = (0..len)
                .map(|_| alphabet[usize::try_from(next() % alphabet.len() as u64).expect("fits")])
                .collect();
            for escapes in ALL {
                let mut fast = String::new();
                push_body(&mut fast, &value, escapes);
                assert_eq!(fast, reference(&value, escapes), "{escapes:?} {value:?}");
            }
        }
    }

    #[test]
    fn fragment_escaping_equals_whole_escaping() {
        let value = "x\"\u{1}\u{85}caf\u{e9}\u{7f}\\y";
        for escapes in ALL {
            let mut whole = String::new();
            push_body(&mut whole, value, escapes);
            for (at, _) in value.char_indices() {
                let mut pieces = String::new();
                push_body(&mut pieces, &value[..at], escapes);
                push_body(&mut pieces, &value[at..], escapes);
                assert_eq!(pieces, whole, "{escapes:?} split at {at}");
            }
        }
    }

    /// The `Ascii` spelling against bytes Python's
    /// `json.dumps(s, ensure_ascii=True)` writes for the same strings.
    #[test]
    fn ascii_spelling_is_python_json_dumps() {
        let cases = [
            ("a\"b\\c/d", "a\\\"b\\\\c/d"),
            (
                "\u{0}\u{8}\u{9}\u{a}\u{c}\u{d}\u{1f}",
                "\\u0000\\b\\t\\n\\f\\r\\u001f",
            ),
            (
                "\u{7f}\u{85}\u{a0}caf\u{e9}",
                "\\u007f\\u0085\\u00a0caf\\u00e9",
            ),
            ("\u{2028}\u{feff}\u{ffff}", "\\u2028\\ufeff\\uffff"),
            (
                "\u{1f431}\u{10000}\u{10ffff}",
                "\\ud83d\\udc31\\ud800\\udc00\\udbff\\udfff",
            ),
        ];
        for (value, python) in cases {
            let mut out = String::new();
            push_body(&mut out, value, JsonEscapes::Ascii);
            assert_eq!(out, python, "{value:?}");
        }
    }

    #[test]
    fn ascii_stop_class_is_exactly_its_table() {
        for b in 0..=u8::MAX {
            let member = b < 0x20 || b == b'"' || b == b'\\' || b >= 0x7F;
            assert_eq!(
                find_first_json_ascii_stop(&[b]).is_some(),
                member,
                "{b:#04X}"
            );
            let mut chunk = [b'a'; 32];
            chunk[31] = b;
            assert_eq!(
                find_first_json_ascii_stop(&chunk),
                member.then_some(31),
                "{b:#04X} in a chunk"
            );
        }
    }

    #[test]
    fn controls_stop_class_is_exactly_its_table() {
        for b in 0..=u8::MAX {
            let member = b < 0x20 || b == b'"' || b == b'\\' || b == 0x7F || b == 0xC2;
            assert_eq!(
                find_first_json_controls_stop(&[b]).is_some(),
                member,
                "{b:#04X}"
            );
            // The chunked path, not only the tail: the byte after 31 clean ones.
            let mut chunk = [b'a'; 32];
            chunk[31] = b;
            assert_eq!(
                find_first_json_controls_stop(&chunk),
                member.then_some(31),
                "{b:#04X} in a chunk"
            );
        }
    }
}
