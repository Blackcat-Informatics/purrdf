// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Detached CMS with an independently authorized signer certificate.
use super::{CmsSuite, Error};
use purrdf_hash::{sha2::Sha512, sha3::Shake256};

const SIGNED: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 7, 2];
const DATA: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 7, 1];
const CONTENT_TYPE: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 3];
const MESSAGE_DIGEST: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 4];
const SHA512: &[u8] = &[96, 134, 72, 1, 101, 3, 4, 2, 3];
const SHAKE256: &[u8] = &[96, 134, 72, 1, 101, 3, 4, 2, 12];
const ML87: &[u8] = &[96, 134, 72, 1, 101, 3, 4, 3, 19];
const SLH: &[u8] = &[96, 134, 72, 1, 101, 3, 4, 3, 24];

#[derive(Clone, Copy)]
struct Element<'a> {
    raw: &'a [u8],
    body: &'a [u8],
    tag: u8,
}
#[derive(Clone, Copy)]
struct Der<'a>(&'a [u8]);
type Result<T> = std::result::Result<T, ()>;
impl<'a> Der<'a> {
    fn take(&mut self) -> Result<Element<'a>> {
        let &[tag, length, ..] = self.0 else {
            return Err(());
        };
        if tag == 0 || tag & 31 == 31 {
            return Err(());
        }
        let (start, length) = if length < 128 {
            (2, usize::from(length))
        } else {
            let count = usize::from(length & 127);
            if count == 0 || count > size_of::<usize>() {
                return Err(());
            }
            let bytes = self.0.get(2..2 + count).ok_or(())?;
            if bytes[0] == 0 {
                return Err(());
            }
            let n = bytes
                .iter()
                .fold(0usize, |len, &b| (len << 8) | usize::from(b));
            if n < 128 {
                return Err(());
            }
            (2 + count, n)
        };
        let end = start.checked_add(length).ok_or(())?;
        let (raw, remaining) = self.0.split_at_checked(end).ok_or(())?;
        self.0 = remaining;
        Ok(Element {
            raw,
            body: &raw[start..],
            tag,
        })
    }
    fn get(&mut self, tag: u8) -> Result<Element<'a>> {
        let e = self.take()?;
        (e.tag == tag).then_some(e).ok_or(())
    }
    fn inside(&mut self, tag: u8) -> Result<Self> {
        Ok(Der(self.get(tag)?.body))
    }
    fn optional(&mut self, tag: u8) -> Result<Option<Element<'a>>> {
        if self.0.first() == Some(&tag) {
            self.get(tag).map(Some)
        } else {
            Ok(None)
        }
    }
    fn eq(&mut self, tag: u8, value: &[u8]) -> Result<()> {
        (self.get(tag)?.body == value).then_some(()).ok_or(())
    }
    fn end(self) -> Result<()> {
        self.0.is_empty().then_some(()).ok_or(())
    }
    fn one(mut self, tag: u8) -> Result<Element<'a>> {
        let e = self.get(tag)?;
        self.end()?;
        Ok(e)
    }
    fn algorithm(&mut self, oid: &[u8]) -> Result<()> {
        let mut alg = self.inside(0x30)?;
        alg.eq(6, oid)?;
        alg.end()
    }
}

fn canonical_primitive(value: Element<'_>) -> bool {
    let body = value.body;
    if value.tag & 0xc0 != 0 {
        return true;
    }
    match value.tag {
        1 => matches!(body, [0 | 0xff]),
        2 | 10 => {
            !body.is_empty()
                && !matches!(body,[0,n,..] if n&128==0)
                && !matches!(body,[255,n,..] if n&128!=0)
        }
        3 => body.split_first().is_some_and(|(&unused, bits)| {
            unused < 8
                && if bits.is_empty() {
                    unused == 0
                } else {
                    bits[bits.len() - 1] & ((1 << unused) - 1) == 0
                }
        }),
        5 => body.is_empty(),
        6 | 13 => {
            if body.is_empty() || body.last().is_some_and(|b| b & 128 != 0) {
                return false;
            }
            let mut first = true;
            for &b in body {
                if first && b == 128 {
                    return false;
                }
                first = b & 128 == 0;
            }
            true
        }
        12 => std::str::from_utf8(body).is_ok(),
        16 | 17 => false,
        0x30 | 0x31 => true,
        _ => value.tag & 32 == 0,
    }
}

/// Bound constructed fields before any provider processes untrusted ASN.1.
pub(super) fn bounded<E>(input: &[u8]) -> std::result::Result<(), Error<E>> {
    let root = Der(input).one(0x30).map_err(|()| Error::Der)?;
    let mut stack = [Der(&[]); 48];
    let mut sorted = [false; 48];
    let mut last: [&[u8]; 48] = [&[]; 48];
    stack[0] = Der(root.body);
    let mut depth = 1;
    let mut nodes = 1;
    while depth > 0 {
        let current = &mut stack[depth - 1];
        if current.0.is_empty() {
            depth -= 1;
            continue;
        }
        let e = current.take().map_err(|()| Error::Der)?;
        if !canonical_primitive(e) {
            return Err(Error::Der);
        }
        if sorted[depth - 1] {
            if e.raw < last[depth - 1] {
                return Err(Error::Der);
            }
            last[depth - 1] = e.raw;
        }
        nodes += 1;
        if nodes > 16384 {
            return Err(Error::Capacity);
        }
        if e.tag & 32 != 0 {
            if depth == stack.len() {
                return Err(Error::Capacity);
            }
            sorted[depth] = e.tag == 0x31;
            last[depth] = &[];
            stack[depth] = Der(e.body);
            depth += 1;
        }
    }
    Ok(())
}

fn certificate_key<'a>(cert: &'a [u8], sid: Element<'_>, alg: &[u8]) -> Result<&'a [u8]> {
    let mut cert = Der(Der(cert).one(0x30)?.body);
    let mut tbs = cert.inside(0x30)?;
    cert.get(0x30)?;
    cert.get(3)?;
    cert.end()?;
    tbs.optional(0xa0)?;
    let serial = tbs.get(2)?;
    tbs.get(0x30)?;
    let issuer = tbs.get(0x30)?;
    tbs.get(0x30)?;
    tbs.get(0x30)?;
    let mut spki = tbs.inside(0x30)?;
    spki.algorithm(alg)?;
    let key = spki.get(3)?.body.strip_prefix(&[0]).ok_or(())?;
    spki.end()?;
    let mut extensions = tbs;
    extensions.optional(0x81)?;
    extensions.optional(0x82)?;
    if let Some(set) = extensions.optional(0xa3)? {
        let mut exts = Der(Der(set.body).one(0x30)?.body);
        while !exts.0.is_empty() {
            let mut ext = exts.inside(0x30)?;
            let oid = ext.get(6)?.body;
            ext.optional(1)?;
            let val = ext.get(4)?.body;
            ext.end()?;
            if oid == [85, 29, 19] {
                let fields = Der(Der(val).one(0x30)?.body);
                if !fields.0.is_empty() {
                    return Err(());
                }
            } else if oid == [85, 29, 15] {
                let bits = Der(val).one(3)?.body;
                if bits.len() < 2 || bits[0] > 7 || bits[1] & 0xc0 == 0 {
                    return Err(());
                }
            }
        }
    }
    extensions.end()?;
    let mut id = Der(sid.body);
    id.eq(0x30, issuer.body)?;
    id.eq(2, serial.body)?;
    id.end()?;
    Ok(key)
}

fn attributes(body: &[u8], digest: &[u8]) -> Result<()> {
    let mut attrs = Der(body);
    let (mut ct, mut md) = (false, false);
    let mut last: &[u8] = &[];
    while !attrs.0.is_empty() {
        let attr = attrs.get(0x30)?;
        if attr.raw < last {
            return Err(());
        }
        last = attr.raw;
        let mut attr = Der(attr.body);
        let oid = attr.get(6)?.body;
        let mut values = attr.inside(0x31)?;
        attr.end()?;
        if oid == CONTENT_TYPE {
            if ct {
                return Err(());
            }
            values.eq(6, DATA)?;
            ct = true;
        } else if oid == MESSAGE_DIGEST {
            if md {
                return Err(());
            }
            values.eq(4, digest)?;
            md = true;
        } else {
            return Err(());
        }
        values.end()?;
    }
    (ct && md).then_some(()).ok_or(())
}

struct Signature<'a> {
    attrs: Element<'a>,
    key: &'a [u8],
    bytes: &'a [u8],
}

fn parse<'a>(
    suite: CmsSuite,
    cms: &'a [u8],
    cert: &'a [u8],
    statement: &[u8],
) -> Result<Signature<'a>> {
    let (signature_alg, digest_alg) = match suite {
        CmsSuite::MlDsa87Sha512 => (ML87, SHA512),
        CmsSuite::MlDsa87Shake256 => (ML87, SHAKE256),
        CmsSuite::SlhDsaSha2_256s => (SLH, SHA512),
    };
    let mut envelope = Der(Der(cms).one(0x30)?.body);
    envelope.eq(6, SIGNED)?;
    let mut signed = Der(envelope.inside(0xa0)?.one(0x30)?.body);
    envelope.end()?;
    signed.eq(2, &[1])?;
    let mut algorithms = signed.inside(0x31)?;
    algorithms.algorithm(digest_alg)?;
    algorithms.end()?;
    let mut content = signed.inside(0x30)?;
    content.eq(6, DATA)?;
    content.end()?;
    signed.eq(0xa0, cert)?;
    let mut signer = Der(signed.inside(0x31)?.one(0x30)?.body);
    signed.end()?;
    signer.eq(2, &[1])?;
    let id = signer.get(0x30)?;
    let key = certificate_key(cert, id, signature_alg)?;
    signer.algorithm(digest_alg)?;
    let attrs = signer.get(0xa0)?;
    signer.algorithm(signature_alg)?;
    let bytes = signer.get(4)?.body;
    signer.end()?;
    let mut digest = [0; 64];
    match suite {
        CmsSuite::MlDsa87Shake256 => Shake256::digest(statement, &mut digest),
        _ => digest = Sha512::digest(statement),
    }
    attributes(attrs.body, &digest)?;
    Ok(Signature { attrs, key, bytes })
}

pub(super) fn verify<'a, E>(
    suite: CmsSuite,
    cms: &[u8],
    cert: &'a [u8],
    pin: &[u8; 64],
    statement: &[u8],
) -> std::result::Result<&'a [u8], Error<E>> {
    if &Sha512::digest(cert) != pin {
        return Err(Error::Signer(suite));
    }
    let signature = parse(suite, cms, cert, statement).map_err(|()| Error::Signer(suite))?;
    let mut signed = Vec::new();
    signed
        .try_reserve_exact(signature.attrs.raw.len())
        .map_err(std::io::Error::other)?;
    signed.extend_from_slice(signature.attrs.raw);
    signed[0] = 0x31;
    let valid = match suite {
        CmsSuite::SlhDsaSha2_256s => {
            super::slh::verify(signature.key, &signed, b"", signature.bytes)
        }
        _ => crate::mldsa65::verify87(signature.key, &signed, b"", signature.bytes).is_ok(),
    };
    valid.then_some(()).ok_or(Error::Signer(suite))?;
    tsa_key(cert, None).ok_or(Error::Signer(suite))
}

const TIMESTAMP_INFO: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 16, 1, 4];

const RSA: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 1, 1];
const SHA256: &[u8] = &[96, 134, 72, 1, 101, 3, 4, 2, 1];
const SHA384: &[u8] = &[96, 134, 72, 1, 101, 3, 4, 2, 2];
const ESS_V2: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 16, 2, 47];
const SIGNING_TIME: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 5];

struct Token<'a> {
    info: &'a [u8],
    certs: &'a [u8],
    sid: &'a [u8],
    ess: &'a [u8],
    digest_oid: &'static str,
    signature_oid: &'static str,
    key_oid: &'a [u8],
}
#[derive(Debug, Clone, Copy)]
enum TokenError {
    Malformed,
    Unsupported,
    Capacity,
    Calendar {
        signing_time: bool,
        tag: u8,
        digits: [u8; 14],
        cause: purrdf_xsd::rfc3339::ParseError,
    },
}

impl TokenError {
    const fn certification<E>(self) -> Error<E> {
        match self {
            Self::Malformed => Error::Timestamp,
            Self::Unsupported => Error::Unsupported,
            Self::Capacity => Error::Capacity,
            Self::Calendar {
                signing_time,
                tag,
                digits,
                cause,
            } => Error::TimestampCalendar {
                signing_time,
                tag,
                digits,
                cause,
            },
        }
    }
}
impl From<()> for TokenError {
    fn from((): ()) -> Self {
        Self::Malformed
    }
}

fn token(raw: &[u8]) -> std::result::Result<Token<'_>, TokenError> {
    let mut ci = Der(Der(raw).one(0x30)?.body);
    ci.eq(6, SIGNED)?;
    let mut sd = Der(ci.inside(0xa0)?.one(0x30)?.body);
    ci.end()?;
    sd.eq(2, &[3])?;
    let algorithm = sd.inside(0x31)?.one(0x30)?;
    let mut digest = Der(algorithm.body);
    let oid = digest.get(6)?.body;
    let digest_oid = match oid {
        SHA256 => "2.16.840.1.101.3.4.2.1",
        SHA384 => "2.16.840.1.101.3.4.2.2",
        SHA512 => "2.16.840.1.101.3.4.2.3",
        SHAKE256 => "2.16.840.1.101.3.4.2.12",
        _ => return Err(TokenError::Unsupported),
    };
    let mut encap = sd.inside(0x30)?;
    encap.eq(6, TIMESTAMP_INFO)?;
    let info = encap.inside(0xa0)?.one(4)?.body;
    encap.end()?;
    let certs = sd.get(0xa0)?.body;
    let mut si = Der(sd.inside(0x31)?.one(0x30)?.body);
    sd.end()?;
    si.eq(2, &[1])?;
    let sid = si.get(0x30)?.body;
    si.eq(0x30, algorithm.body)?;
    let mut attrs = si.inside(0xa0)?;
    let mut last = &[][..];
    let (mut ct, mut md, mut st, mut ess) = (false, false, false, None);
    while !attrs.0.is_empty() {
        let attr = attrs.get(0x30)?;
        if attr.raw <= last {
            return Err(TokenError::Malformed);
        }
        last = attr.raw;
        let mut fields = Der(attr.body);
        let id = fields.get(6)?.body;
        let mut values = fields.inside(0x31)?;
        fields.end()?;
        match id {
            CONTENT_TYPE if !ct => {
                values.eq(6, TIMESTAMP_INFO)?;
                ct = true;
            }
            MESSAGE_DIGEST if !md => {
                values.get(4)?;
                md = true;
            }
            ESS_V2 if ess.is_none() => {
                let mut id = Der(Der(values.inside(0x30)?.one(0x30)?.body).one(0x30)?.body);
                id.algorithm(SHA512)?;
                ess = Some(id.get(4)?.body);
                id.end()?;
            }
            SIGNING_TIME if !st => {
                signing_time(values.take()?)?;
                st = true;
            }
            _ => return Err(TokenError::Malformed),
        }
        values.end()?;
    }
    if !ct || !md {
        return Err(TokenError::Malformed);
    }
    let mut signature = si.inside(0x30)?;
    let key_oid = signature.get(6)?.body;
    let signature_oid = match (key_oid, oid) {
        (RSA, SHA256 | SHA384 | SHA512) => {
            digest.eq(5, &[])?;
            signature.eq(5, &[])?;
            "1.2.840.113549.1.1.1"
        }
        (ML87, SHA512 | SHAKE256) => "2.16.840.1.101.3.4.3.19",
        (SLH, SHA512) => "2.16.840.1.101.3.4.3.24",
        _ => return Err(TokenError::Unsupported),
    };
    digest.end()?;
    signature.end()?;
    si.get(4)?;
    si.end()?;
    Ok(Token {
        info,
        certs,
        sid,
        ess: ess.ok_or(())?,
        digest_oid,
        signature_oid,
        key_oid,
    })
}
pub(super) fn timestamp_identity<E>(
    raw: &[u8],
    leaf: &[u8],
    issuer: &[u8],
) -> std::result::Result<(), Error<E>> {
    let t = token(raw).map_err(|error| match error {
        TokenError::Calendar { .. } => error.certification(),
        _ => Error::Timestamp,
    })?;
    let check = || -> Result<()> {
        if t.ess != Sha512::digest(leaf) || leaf == issuer {
            return Err(());
        }
        let mut certs = Der(t.certs);
        let pair = if leaf < issuer {
            [leaf, issuer]
        } else {
            [issuer, leaf]
        };
        for cert in pair {
            if certs.get(0x30)?.raw != cert {
                return Err(());
            }
        }
        certs.end()?;
        let mut outer = Der(Der(leaf).one(0x30)?.body);
        let mut tbs = outer.inside(0x30)?;
        tbs.optional(0xa0)?;
        let serial = tbs.get(2)?;
        tbs.get(0x30)?;
        let name = tbs.get(0x30)?;
        let mut id = Der(t.sid);
        id.eq(0x30, name.body)?;
        id.eq(2, serial.body)?;
        id.end()?;
        tbs.get(0x30)?;
        tbs.get(0x30)?;
        let mut key = tbs.inside(0x30)?.inside(0x30)?;
        key.eq(6, t.key_oid)?;
        if t.key_oid == RSA {
            key.eq(5, &[])?;
        }
        key.end()
    };
    check().map_err(|()| Error::Timestamp)
}

pub(super) struct Timestamp<'a> {
    pub(super) digest_oid: &'static str,
    pub(super) signature_oid: &'static str,
    pub(super) certificate: &'a [u8; 64],
    pub(super) policy: &'a [u8],
    pub(super) seconds: i64,
    pub(super) leap_second: bool,
    pub(super) fraction: &'a [u8],
    pub(super) name: Option<&'a [u8]>,
}

/// Parse a complete UTC calendar value without losing the inserted second.
fn calendar(
    digits: &[u8; 14],
    signing_time: bool,
    tag: u8,
) -> std::result::Result<(i64, bool), TokenError> {
    if !digits.iter().all(u8::is_ascii_digit) || &digits[..4] == b"0000" {
        return Err(TokenError::Malformed);
    }
    let mut text = *b"0000-00-00T00:00:00Z";
    text[..4].copy_from_slice(&digits[..4]);
    text[5..7].copy_from_slice(&digits[4..6]);
    text[8..10].copy_from_slice(&digits[6..8]);
    text[11..13].copy_from_slice(&digits[8..10]);
    text[14..16].copy_from_slice(&digits[10..12]);
    text[17..19].copy_from_slice(&digits[12..]);
    let text = std::str::from_utf8(&text).expect("validated ASCII digits and RFC 3339 separators");
    let (second, _) = crate::rfc3339::parse(text).map_err(|cause| TokenError::Calendar {
        signing_time,
        tag,
        digits: *digits,
        cause,
    })?;
    let leap = &digits[12..] == b"60";
    if leap && super::UTC_INSERTIONS.binary_search(&(second + 1)).is_err() {
        return Err(TokenError::Malformed);
    }
    Ok((second, leap))
}

fn generation_time(body: &[u8]) -> std::result::Result<(i64, bool, &[u8]), TokenError> {
    let body = body.strip_suffix(b"Z").ok_or(())?;
    let (digits, tail) = body.split_at_checked(14).ok_or(())?;
    let (seconds, leap) = calendar(digits.try_into().map_err(|_| ())?, false, 24)?;
    let fraction = if tail.is_empty() {
        tail
    } else {
        let f = tail.strip_prefix(b".").ok_or(())?;
        if f.is_empty() || f.last() == Some(&b'0') || !f.iter().all(u8::is_ascii_digit) {
            return Err(TokenError::Malformed);
        }
        f
    };
    Ok((seconds, leap, fraction))
}

/// RFC 5652 §11.3 chooses UTCTime in 1950 through 2049 and requires whole UTC seconds.
fn signing_time(field: Element<'_>) -> std::result::Result<(), TokenError> {
    let value = field.body.strip_suffix(b"Z").ok_or(())?;
    let mut digits = [0; 14];
    match (field.tag, value.len()) {
        (23, 12) => {
            let century = if &value[..2] >= b"50" { b"19" } else { b"20" };
            digits[..2].copy_from_slice(century);
            digits[2..].copy_from_slice(value);
        }
        (24, 14) if &value[..4] < b"1950" || &value[..4] >= b"2050" => {
            digits.copy_from_slice(value);
        }
        _ => return Err(TokenError::Malformed),
    }
    calendar(&digits, true, field.tag).map(|_| ())
}

fn check_accuracy(body: &[u8]) -> Result<()> {
    let mut fields = Der(body);
    if fields
        .optional(2)?
        .is_some_and(|v| v.body.first().is_none_or(|b| b & 128 != 0))
    {
        return Err(());
    }
    for tag in [0x80, 0x81] {
        if let Some(v) = fields.optional(tag)? {
            let n = match v.body {
                [x @ 1..=127] => u16::from(*x),
                [hi, lo] if (1..=3).contains(hi) || (*hi == 0 && *lo >= 128) => {
                    u16::from_be_bytes([*hi, *lo])
                }
                _ => return Err(()),
            };
            if n > 999 {
                return Err(());
            }
        }
    }
    fields.end()
}

pub(super) fn timestamp<'a, E>(
    token: &'a [u8],
    imprint: &[u8; 64],
) -> std::result::Result<Timestamp<'a>, Error<E>> {
    let read = || -> std::result::Result<Timestamp<'a>, TokenError> {
        let envelope = self::token(token)?;
        let octets = envelope.info;
        bounded::<()>(octets).map_err(|e| match e {
            Error::Capacity => TokenError::Capacity,
            _ => TokenError::Malformed,
        })?;
        let mut info = Der(Der(octets).one(0x30)?.body);
        info.eq(2, &[1])?;
        let policy = info.get(6)?.body;
        let mut mi = info.inside(0x30)?;
        let mut alg = mi.inside(0x30)?;
        alg.eq(6, SHA512)?;
        alg.eq(5, &[])?;
        alg.end()?;
        mi.eq(4, imprint)?;
        mi.end()?;
        info.get(2)?;
        let (seconds, leap_second, fraction) = generation_time(info.get(24)?.body)?;
        if let Some(accuracy) = info.optional(0x30)? {
            check_accuracy(accuracy.body)?;
        }
        if info.optional(1)?.is_some_and(|order| order.body != [0xff]) {
            return Err(TokenError::Malformed);
        }
        info.optional(2)?;
        let name = info.optional(0xa0)?.map(|e| e.body);
        if let Some(exts) = info.optional(0xa1)? {
            if exts.body.is_empty() {
                return Err(TokenError::Malformed);
            }
            let mut fields = Der(exts.body);
            while !fields.0.is_empty() {
                let mut ext = fields.inside(0x30)?;
                ext.get(6)?;
                if let Some(critical) = ext.optional(1)? {
                    return Err(if critical.body == [0xff] {
                        TokenError::Unsupported
                    } else {
                        TokenError::Malformed
                    });
                }
                ext.get(4)?;
                ext.end()?;
            }
        }
        info.end()?;
        Ok(Timestamp {
            digest_oid: envelope.digest_oid,
            signature_oid: envelope.signature_oid,
            certificate: envelope.ess.try_into().map_err(|_| TokenError::Malformed)?,
            policy,
            seconds,
            leap_second,
            fraction,
            name,
        })
    };
    read().map_err(TokenError::certification)
}

/// Match the optional RFC 3161 GeneralName against the exact verified TSA
/// certificate, and retain its SPKI to enforce key separation across roles.
pub(super) fn tsa_key<'a>(cert: &'a [u8], name: Option<&[u8]>) -> Option<&'a [u8]> {
    let parse = || -> Result<&'a [u8]> {
        let mut cert = Der(Der(cert).one(0x30)?.body);
        let mut tbs = cert.inside(0x30)?;
        tbs.optional(0xa0)?;
        tbs.get(2)?;
        tbs.get(0x30)?;
        tbs.get(0x30)?;
        tbs.get(0x30)?;
        let subject = tbs.get(0x30)?;
        let spki = tbs.get(0x30)?;
        let Some(raw) = name else {
            return Ok(spki.raw);
        };
        let mut source = Der(raw);
        let name = source.take()?;
        source.end()?;
        if name.tag == 0xa4 && name.body == subject.raw {
            return Ok(spki.raw);
        }
        tbs.optional(0x81)?;
        tbs.optional(0x82)?;
        let mut exts = Der(Der(tbs.get(0xa3)?.body).one(0x30)?.body);
        while !exts.0.is_empty() {
            let mut ext = exts.inside(0x30)?;
            let oid = ext.get(6)?.body;
            ext.optional(1)?;
            let value = ext.get(4)?.body;
            ext.end()?;
            if oid != [85, 29, 17] {
                continue;
            }
            let mut names = Der(Der(value).one(0x30)?.body);
            while !names.0.is_empty() {
                if names.take()?.raw == name.raw {
                    return Ok(spki.raw);
                }
            }
        }
        Err(())
    };
    parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{CmsSuite, verify};
    use crate::v2::{FrameField, Item};
    use purrdf_hash::sha2::Sha512;
    use purrdf_lex::cbor;

    #[test]
    fn timestamp_orders_leap_seconds_and_enforces_the_cms_time_choice() {
        let instant = |bytes: &[u8]| {
            let (seconds, leap_second, fraction) = super::generation_time(bytes).unwrap();
            super::super::GenerationTime {
                seconds,
                leap_second,
                fraction: fraction.to_vec(),
            }
        };
        let ordinary = instant(b"20161231235959.9Z");
        let leap = instant(b"20161231235960Z");
        let midnight = instant(b"20170101000000Z");
        assert!(ordinary < leap && leap < midnight);
        assert!(super::generation_time(b"20151231235960Z").is_err());
        assert!(super::generation_time(b"20301231235960Z").is_err());
        assert!(super::generation_time(b"20310101000000Z").is_ok());
        let invalid = super::generation_time(b"20261301000000Z")
            .unwrap_err()
            .certification::<super::super::TrustError>();
        assert_eq!(invalid.status(), super::super::Status::Invalid);
        let fields = purrdf_testkit::error_capture::Capture::read(&invalid);
        let month = fields.child("cause").child("kind");
        assert!(matches!(
            month.field("value"),
            purrdf_hash::error::ErrorValue::Unsigned(13)
        ));
        assert!(super::generation_time(b"20261201000000Z").is_ok());
        assert!(leap.within_age_since(ordinary.seconds, 1));
        assert!(!instant(b"20161231235960.1Z").within_age_since(ordinary.seconds, 1));
        assert!(!midnight.within_age_since(ordinary.seconds, 1));
        assert!(midnight.within_age_since(ordinary.seconds, 2));
        let signing_time = |tag, body| {
            super::signing_time(super::Element {
                tag,
                body,
                raw: &[],
            })
        };
        assert!(signing_time(23, b"491231235959Z").is_ok());
        assert!(signing_time(24, b"20500101000000Z").is_ok());
        assert!(signing_time(24, b"20260101000000Z").is_err());
        assert!(signing_time(23, b"261101256000Z").is_err());
    }

    #[test]
    fn fractional_accuracy_uses_rfc3161_bounds_and_der_integer_encoding() {
        for tag in [0x80, 0x81] {
            assert!(super::check_accuracy(&[tag, 1, 1]).is_ok());
            assert!(super::check_accuracy(&[tag, 2, 3, 0xe7]).is_ok());
            for invalid in [
                &[tag, 1, 0][..],
                &[tag, 1, 0xff],
                &[tag, 2, 0, 1],
                &[tag, 2, 3, 0xe8],
            ] {
                assert!(super::check_accuracy(invalid).is_err());
            }
        }
    }

    #[test]
    fn independent_cms_values_authenticate_each_archival_family() {
        let source = include_bytes!("../../../tests/fixtures/v2/P11/archival-1.gts");
        let prefix = include_bytes!("../../../tests/fixtures/v2/P11/source.gts");
        let header = Item::first(&source[prefix.len()..]).unwrap().unwrap();
        let frame = Item::first(&source[prefix.len() + header.bytes().len()..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let payload = cbor::head::read_bytes(&mut frame.field(FrameField::Payload)).unwrap();
        let evidence = cbor::decode(payload, cbor::Limits::default()).unwrap();
        let rows = evidence.as_array().unwrap();
        let statement = rows[0].as_bytes().unwrap();
        let signatures = rows[1].as_array().unwrap();
        assert_eq!(signatures.len(), 2);
        for ((suite, cert), cms) in [
            (
                CmsSuite::MlDsa87Shake256,
                include_bytes!("../../../tests/fixtures/v2/P11/ml-1.der").as_slice(),
            ),
            (
                CmsSuite::SlhDsaSha2_256s,
                include_bytes!("../../../tests/fixtures/v2/P11/slh-1.der").as_slice(),
            ),
        ]
        .into_iter()
        .zip(signatures)
        {
            let sig = cms.as_bytes().unwrap();
            let pin = Sha512::digest(cert);
            assert!(verify::<()>(suite, sig, cert, &pin, statement).is_ok());
            let mut wrong = sig.to_vec();
            *wrong.last_mut().unwrap() ^= 1;
            assert!(verify::<()>(suite, &wrong, cert, &pin, statement).is_err());
        }
    }
}
