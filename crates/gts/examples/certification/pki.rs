// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The signed RFC 5280 fields needed for the direct-issuer P11 profile.
//! OpenSSL authenticates the original certificate and CRL octets.

use super::{GenerationTime, Infrastructure, Result, TrustKind, error};
use purrdf_xsd::rfc3339::{self, LeapSecond, Separator};
use std::collections::BTreeSet;

fn malformed() -> super::TrustError {
    error(
        TrustKind::Invalid,
        "malformed DER in direct-issuer evidence",
    )
}
fn unsupported() -> super::TrustError {
    error(
        TrustKind::Refused,
        "unsupported PKI algorithm, parameters or revocation scope",
    )
}

#[derive(Clone, Copy)]
struct Fields<'a>(&'a [u8]);
#[derive(Clone, Copy)]
struct Field<'a> {
    tag: u8,
    raw: &'a [u8],
    body: &'a [u8],
}

impl<'a> Fields<'a> {
    fn next(&mut self) -> Result<Field<'a>> {
        let &[tag, length, ..] = self.0 else {
            return Err(malformed());
        };
        let (start, len) = if length < 128 {
            (2, usize::from(length))
        } else {
            let start = 2 + usize::from(length & 0x7f);
            let bytes = self.0.get(2..start).ok_or_else(malformed)?;
            if bytes.is_empty() || bytes.len() > size_of::<usize>() || bytes[0] == 0 {
                return Err(malformed());
            }
            let len = bytes.iter().fold(0usize, |n, b| n << 8 | usize::from(*b));
            if len < 128 {
                return Err(malformed());
            }
            (start, len)
        };
        let end = len.checked_add(start).ok_or_else(malformed)?;
        let (raw, tail) = self.0.split_at_checked(end).ok_or_else(malformed)?;
        self.0 = tail;
        Ok(Field {
            tag,
            raw,
            body: &raw[start..],
        })
    }
    fn get(&mut self, tag: u8) -> Result<Field<'a>> {
        let field = self.next()?;
        if field.tag != tag {
            return Err(malformed());
        }
        Ok(field)
    }
    fn optional(&mut self, tag: u8) -> Result<Option<Field<'a>>> {
        if self.0.first() == Some(&tag) {
            Ok(Some(self.get(tag)?))
        } else {
            Ok(None)
        }
    }
    fn sequence(&mut self) -> Result<Self> {
        Ok(Self(self.get(0x30)?.body))
    }
    fn done(&self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(malformed())
        }
    }
}
fn single(bytes: &[u8], tag: u8) -> Result<Field<'_>> {
    let mut fields = Fields(bytes);
    let value = fields.get(tag)?;
    fields.done()?;
    Ok(value)
}

pub(super) const RSA: &str = "1.2.840.113549.1.1.1";
pub(super) const ML: &str = "2.16.840.1.101.3.4.3.19";
pub(super) const SLH: &str = "2.16.840.1.101.3.4.3.24";
pub(super) const SHA256: &str = "2.16.840.1.101.3.4.2.1";
pub(super) const SHA384: &str = "2.16.840.1.101.3.4.2.2";
pub(super) const SHA512: &str = "2.16.840.1.101.3.4.2.3";
pub(super) const SHAKE256: &str = "2.16.840.1.101.3.4.2.12";
const RSA256: &str = "1.2.840.113549.1.1.11";
const RSA384: &str = "1.2.840.113549.1.1.12";
const RSA512: &str = "1.2.840.113549.1.1.13";

fn algorithm(contents: &[u8]) -> Result<&'static str> {
    let mut fields = Fields(contents);
    let (oid, null) = match fields.get(6)?.body {
        [42, 134, 72, 134, 247, 13, 1, 1, 1] => (RSA, true),
        [42, 134, 72, 134, 247, 13, 1, 1, 11] => (RSA256, true),
        [42, 134, 72, 134, 247, 13, 1, 1, 12] => (RSA384, true),
        [42, 134, 72, 134, 247, 13, 1, 1, 13] => (RSA512, true),
        [96, 134, 72, 1, 101, 3, 4, 3, 19] => (ML, false),
        [96, 134, 72, 1, 101, 3, 4, 3, 24] => (SLH, false),
        _ => return Err(unsupported()),
    };
    if fields.0 != if null { &[5u8, 0][..] } else { &[][..] } {
        return Err(malformed());
    }
    Ok(oid)
}

pub(super) fn signing_key(signature: &str) -> Option<&'static str> {
    match signature {
        RSA256 | RSA384 | RSA512 => Some(RSA),
        ML => Some(ML),
        SLH => Some(SLH),
        _ => None,
    }
}

pub(super) fn signature_usage(
    key: &str,
    signature: &'static str,
    crl: bool,
) -> Result<Infrastructure> {
    let (sig_role, digest_role) = if crl {
        ("crl_signature", "crl_digest")
    } else {
        ("certificate_signature", "certificate_digest")
    };
    let digest = match (key, signature) {
        (RSA, RSA256) => Some(SHA256),
        (RSA, RSA384) => Some(SHA384),
        (RSA, RSA512) => Some(SHA512),
        (ML, ML) | (SLH, SLH) => None,
        _ => return Err(unsupported()),
    };
    let mut used = Infrastructure::from([(sig_role, signature)]);
    if let Some(digest) = digest {
        used.insert((digest_role, digest));
    }
    Ok(used)
}

fn date(field: Field<'_>) -> Result<i64> {
    let digits = field.body.strip_suffix(b"Z").ok_or_else(malformed)?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return Err(malformed());
    }
    let t = std::str::from_utf8(digits).map_err(|_| malformed())?;
    let (year, rest) = match (field.tag, t.len()) {
        (23, 12) => (
            format!("{}{}", if &t[..2] >= "50" { "19" } else { "20" }, &t[..2]),
            &t[2..],
        ),
        (24, 14) => (t[..4].to_owned(), &t[4..]),
        _ => return Err(malformed()),
    };
    if &rest[8..] == "60" || year == "0000" {
        return Err(malformed());
    }
    let time = format!(
        "{year}-{}-{}T{}:{}:{}Z",
        &rest[..2],
        &rest[2..4],
        &rest[4..6],
        &rest[6..8],
        &rest[8..]
    );
    Ok(
        rfc3339::parse(&time, Separator::Rfc3339Abnf, LeapSecond::MonthEnd)
            .map_err(|_| malformed())?
            .0,
    )
}

// Extensions are individually signed. Reject duplicates, including duplicates
// of unknown extensions, before interpreting the status of any certificate.
fn extensions<'a>(
    field: Option<Field<'a>>,
    mut each: impl FnMut(&'a [u8], bool, &'a [u8]) -> Result<()>,
) -> Result<()> {
    let Some(field) = field else {
        return Ok(());
    };
    let mut list = Fields(field.body);
    if list.0.is_empty() {
        return Err(malformed());
    }
    let mut seen = BTreeSet::new();
    while !list.0.is_empty() {
        let mut ext = list.sequence()?;
        let oid = ext.get(6)?.body;
        if !seen.insert(oid) {
            return Err(malformed());
        }
        let critical = ext.optional(1)?;
        if critical.is_some_and(|b| b.body != [0xff]) {
            return Err(malformed());
        }
        let octets = ext.get(4)?.body;
        ext.done()?;
        each(oid, critical.is_some(), octets)?;
    }
    Ok(())
}

struct Signed<'a> {
    tbs: Fields<'a>,
    signature: Field<'a>,
}
fn signed(raw: &[u8]) -> Result<Signed<'_>> {
    let mut fields = Fields(single(raw, 0x30)?.body);
    let tbs = fields.sequence()?;
    let signature = fields.get(0x30)?;
    if !matches!(fields.get(3)?.body, [0, _, ..]) {
        return Err(malformed());
    }
    fields.done()?;
    Ok(Signed { tbs, signature })
}

pub(super) struct Certificate<'a> {
    pub(super) serial: &'a [u8],
    issuer: &'a [u8],
    pub(super) subject: &'a [u8],
    pub(super) spki: &'a [u8],
    pub(super) key: &'static str,
    signature: Field<'a>,
    pub(super) ca: bool,
    pub(super) usage: Option<u8>,
    pub(super) tsa: bool,
    pub(super) start: i64,
    pub(super) end: i64,
    ski: Option<&'a [u8]>,
}
impl Certificate<'_> {
    pub(super) fn signature(&self) -> Result<&'static str> {
        algorithm(self.signature.body)
    }
}
pub(super) fn certificate(raw: &[u8]) -> Result<Certificate<'_>> {
    let Signed { mut tbs, signature } = signed(raw)?;
    tbs.optional(0xa0)?;
    let serial = tbs.get(2)?.body;
    if tbs.get(0x30)?.raw != signature.raw {
        return Err(malformed());
    }
    let issuer = tbs.get(0x30)?.raw;
    let mut validity = tbs.sequence()?;
    let start = date(validity.next()?)?;
    let end = date(validity.next()?)?;
    validity.done()?;
    let subject = tbs.get(0x30)?.raw;
    let spki = tbs.get(0x30)?;
    let mut spki_fields = Fields(spki.body);
    let key = algorithm(spki_fields.get(0x30)?.body)?;
    if !matches!(key, RSA | ML | SLH) || !matches!(spki_fields.get(3)?.body, [0, _, ..]) {
        return Err(unsupported());
    }
    spki_fields.done()?;
    let mut cert = Certificate {
        serial,
        issuer,
        subject,
        spki: spki.raw,
        key,
        signature,
        start,
        end,
        ca: false,
        usage: None,
        tsa: false,
        ski: None,
    };
    tbs.optional(0x81)?;
    tbs.optional(0x82)?;
    let exts = tbs
        .optional(0xa3)?
        .map(|f| single(f.body, 0x30))
        .transpose()?;
    tbs.done()?;
    extensions(exts, |oid, critical, value| {
        match oid {
            [85, 29, 19] => {
                let mut bc = Fields(single(value, 0x30)?.body);
                if let Some(flag) = bc.optional(1)? {
                    if flag.body != [0xff] {
                        return Err(malformed());
                    }
                    cert.ca = true;
                }
                bc.optional(2)?;
                bc.done()?;
            }
            [85, 29, 15] => {
                let bits = single(value, 3)?.body;
                if bits.len() < 2 || bits[0] > 7 {
                    return Err(malformed());
                }
                cert.usage = Some(bits[1]);
            }
            [85, 29, 37] => {
                let mut list = Fields(single(value, 0x30)?.body);
                cert.tsa =
                    critical && list.get(6)?.body == [43, 6, 1, 5, 5, 7, 3, 8] && list.0.is_empty();
            }
            [85, 29, 14] => cert.ski = Some(single(value, 4)?.body),
            _ => {}
        }
        Ok(())
    })?;
    Ok(cert)
}

pub(super) struct Crl<'a> {
    pub(super) issuer: &'a [u8],
    signature: Field<'a>,
    inner: Field<'a>,
    pub(super) issued: i64,
    next: Option<i64>,
    entries: Option<Field<'a>>,
    exts: Option<Field<'a>>,
}
pub(super) fn crl(raw: &[u8]) -> Result<Crl<'_>> {
    let Signed { mut tbs, signature } = signed(raw)?;
    tbs.optional(2)?;
    let inner = tbs.get(0x30)?;
    let issuer = tbs.get(0x30)?.raw;
    let issued = date(tbs.next()?)?;
    let next = if matches!(tbs.0.first(), Some(23 | 24)) {
        Some(date(tbs.next()?)?)
    } else {
        None
    };
    let entries = tbs.optional(0x30)?;
    let exts = tbs
        .optional(0xa0)?
        .map(|f| single(f.body, 0x30))
        .transpose()?;
    tbs.done()?;
    Ok(Crl {
        issuer,
        signature,
        inner,
        issued,
        next,
        entries,
        exts,
    })
}

impl Crl<'_> {
    pub(super) fn algorithm(&self) -> Result<&'static str> {
        if self.signature.raw != self.inner.raw {
            return Err(malformed());
        }
        algorithm(self.signature.body)
    }

    pub(super) fn applicable(&self, issuer: &Certificate<'_>) -> Result<bool> {
        let mut applies = true;
        extensions(self.exts, |oid, _, value| {
            if oid == [85, 29, 35] {
                let mut aki = Fields(single(value, 0x30)?.body);
                if let Some(id) = aki.optional(0x80)? {
                    applies &= issuer.ski == Some(id.body);
                }
                let names = aki.optional(0xa1)?;
                let serial = aki.optional(0x82)?;
                if names.is_some() != serial.is_some() {
                    return Err(malformed());
                }
                if let (Some(names), Some(serial)) = (names, serial) {
                    let mut names = Fields(names.body);
                    let mut found = false;
                    while !names.0.is_empty() {
                        let name = names.next()?;
                        found |= name.tag == 0xa4 && name.body == issuer.issuer;
                    }
                    applies &= found && serial.body == issuer.serial;
                }
                aki.done()?;
            }
            Ok(())
        })?;
        Ok(applies)
    }

    pub(super) fn status(
        &self,
        leaf: &Certificate<'_>,
        issuer: &Certificate<'_>,
        when: &GenerationTime,
        prior: Option<&GenerationTime>,
        age: u64,
    ) -> Result<()> {
        let untrusted = |s| error(TrustKind::Untrusted, s);
        extensions(self.exts, |oid, critical, _| match oid {
            [85, 29, 27 | 28 | 46] => Err(unsupported()),
            [85, 29, 20 | 35] => Ok(()),
            _ if critical => Err(unsupported()),
            _ => Ok(()),
        })?;
        if !(issuer.start..=issuer.end).contains(&self.issued)
            || self.issued > when.seconds
            || self.next.is_none_or(|n| when.seconds >= n)
        {
            return Err(untrusted("CRL validity does not cover the evaluation time"));
        }
        let elapsed = when.seconds.abs_diff(self.issued);
        if elapsed > age || (elapsed == age && !when.fraction.is_empty()) {
            return Err(untrusted("CRL exceeds the maximum age"));
        }
        if prior.is_some_and(|t| self.issued <= t.seconds) {
            return Err(untrusted("CRL does not postdate previous certification"));
        }
        let mut effective = None;
        let mut entries = Fields(self.entries.map_or(&[], |f| f.body));
        while !entries.0.is_empty() {
            let mut entry = entries.sequence()?;
            let serial = entry.get(2)?.body;
            let mut entry_time = date(entry.next()?)?;
            let exts = entry.optional(0x30)?;
            entry.done()?;
            extensions(exts, |oid, critical, value| {
                match oid {
                    [85, 29, 24] => entry_time = entry_time.min(date(single(value, 24)?)?),
                    [85, 29, 21] => match single(value, 10)?.body {
                        [6 | 8] => return Err(unsupported()),
                        [0..=5 | 9 | 10] => {}
                        _ => return Err(unsupported()),
                    },
                    [85, 29, 29] => return Err(unsupported()),
                    _ if critical => return Err(unsupported()),
                    _ => {}
                }
                Ok(())
            })?;
            if serial == leaf.serial && effective.replace(entry_time).is_some() {
                return Err(untrusted("ambiguous certificate entries in CRL"));
            }
        }
        let at = prior.unwrap_or(when);
        if effective.is_some_and(|t| t <= at.seconds) {
            return Err(error(
                if prior.is_some() {
                    TrustKind::Revoked
                } else {
                    TrustKind::Untrusted
                },
                "certificate was revoked by the evaluation time",
            ));
        }
        if prior.is_some() && effective.is_none() && self.issued > leaf.end {
            return Err(untrusted("CRL omits an expired predecessor certificate"));
        }
        Ok(())
    }
}
