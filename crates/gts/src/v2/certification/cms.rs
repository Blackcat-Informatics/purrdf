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
    match sid.tag {
        0x30 => {
            let mut id = Der(sid.body);
            id.eq(0x30, issuer.body)?;
            id.eq(2, serial.body)?;
            id.end()?;
        }
        0x80 => {
            tbs.optional(0x81)?;
            tbs.optional(0x82)?;
            let mut exts = Der(Der(tbs.get(0xa3)?.body).one(0x30)?.body);
            tbs.end()?;
            let mut found = false;
            while !exts.0.is_empty() {
                let mut ext = exts.inside(0x30)?;
                let oid = ext.get(6)?.body;
                ext.optional(1)?;
                let val = ext.get(4)?;
                ext.end()?;
                if oid == [85, 29, 14] {
                    if found || Der(val.body).one(4)?.body != sid.body {
                        return Err(());
                    }
                    found = true;
                }
            }
            if !found {
                return Err(());
            }
        }
        _ => return Err(()),
    }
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
            let mut last = values.take()?.raw;
            while !values.0.is_empty() {
                let v = values.take()?;
                if v.raw < last {
                    return Err(());
                }
                last = v.raw;
            }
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
    let version = signed.get(2)?.body;
    let mut algorithms = signed.inside(0x31)?;
    algorithms.algorithm(digest_alg)?;
    algorithms.end()?;
    let mut content = signed.inside(0x30)?;
    content.eq(6, DATA)?;
    content.end()?;
    signed.optional(0xa0)?;
    signed.optional(0xa1)?;
    let mut signer = Der(signed.inside(0x31)?.one(0x30)?.body);
    signed.end()?;
    let signer_version = signer.get(2)?.body;
    let id = signer.take()?;
    if !matches!((id.tag, signer_version), (0x30, [1]) | (0x80, [3]))
        || !matches!(version, [1 | 3..=5])
        || (id.tag == 0x80 && version == [1])
    {
        return Err(());
    }
    let key = certificate_key(cert, id, signature_alg)?;
    signer.algorithm(digest_alg)?;
    let attrs = signer.get(0xa0)?;
    signer.algorithm(signature_alg)?;
    let bytes = signer.get(4)?.body;
    signer.optional(0xa1)?;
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
        CmsSuite::SlhDsaSha2_256s => super::slh::verify(signature.key, &signed, signature.bytes),
        _ => crate::mldsa65::verify87(signature.key, &signed, signature.bytes).is_ok(),
    };
    valid.then_some(()).ok_or(Error::Signer(suite))?;
    tsa_key(cert, None).ok_or(Error::Signer(suite))
}

const TIMESTAMP_INFO: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 16, 1, 4];

pub(super) struct Timestamp<'a> {
    pub(super) policy: &'a [u8],
    pub(super) seconds: i64,
    pub(super) fraction: &'a [u8],
    pub(super) name: Option<&'a [u8]>,
}

pub(super) fn timestamp<'a, E>(
    token: &'a [u8],
    imprint: &[u8; 64],
) -> std::result::Result<Timestamp<'a>, Error<E>> {
    enum Failure {
        Malformed,
        Unsupported,
        Capacity,
    }
    impl From<()> for Failure {
        fn from((): ()) -> Self {
            Self::Malformed
        }
    }
    let read = || -> std::result::Result<Timestamp<'a>, Failure> {
        let mut ci = Der(Der(token).one(0x30)?.body);
        ci.eq(6, SIGNED)?;
        let mut signed = Der(ci.inside(0xa0)?.one(0x30)?.body);
        ci.end()?;
        signed.get(2)?;
        signed.get(0x31)?;
        let mut encap = signed.inside(0x30)?;
        encap.eq(6, TIMESTAMP_INFO)?;
        let octets = encap.inside(0xa0)?.one(4)?;
        encap.end()?;
        signed.optional(0xa0)?;
        signed.optional(0xa1)?;
        signed.inside(0x31)?.one(0x30)?;
        signed.end()?;
        bounded::<()>(octets.body).map_err(|e| match e {
            Error::Capacity => Failure::Capacity,
            _ => Failure::Malformed,
        })?;
        let mut info = Der(Der(octets.body).one(0x30)?.body);
        info.eq(2, &[1])?;
        let policy = info.get(6)?.body;
        let mut mi = info.inside(0x30)?;
        let mut alg = mi.inside(0x30)?;
        alg.eq(6, SHA512)?;
        if alg.optional(5)?.is_some_and(|null| !null.body.is_empty()) {
            return Err(Failure::Malformed);
        }
        alg.end()?;
        mi.eq(4, imprint)?;
        mi.end()?;
        info.get(2)?;
        let t = info.get(24)?.body;
        if t.len() < 15 || t.last() != Some(&b'Z') || !t[..14].iter().all(u8::is_ascii_digit) {
            return Err(Failure::Malformed);
        }
        let fraction = &t[14..t.len() - 1];
        if !fraction.is_empty()
            && (!fraction.starts_with(b".")
                || fraction.len() < 2
                || fraction.last() == Some(&b'0')
                || !fraction[1..].iter().all(u8::is_ascii_digit))
        {
            return Err(Failure::Malformed);
        }
        let t = std::str::from_utf8(&t[..14]).map_err(|_| Failure::Malformed)?;
        let utc = format!(
            "{}-{}-{}T{}:{}:{}Z",
            &t[..4],
            &t[4..6],
            &t[6..8],
            &t[8..10],
            &t[10..12],
            &t[12..14]
        );
        let (seconds, _) = crate::rfc3339::parse(&utc).map_err(|_| Failure::Malformed)?;
        if let Some(accuracy) = info.optional(0x30)? {
            let mut fields = Der(accuracy.body);
            fields.optional(2)?;
            fields.optional(0x80)?;
            fields.optional(0x81)?;
            fields.end()?;
        }
        if info.optional(1)?.is_some_and(|order| order.body != [0xff]) {
            return Err(Failure::Malformed);
        }
        info.optional(2)?;
        let name = info.optional(0xa0)?.map(|e| e.body);
        if let Some(exts) = info.optional(0xa1)? {
            let mut fields = Der(exts.body);
            while !fields.0.is_empty() {
                let mut ext = fields.inside(0x30)?;
                ext.get(6)?;
                if ext.optional(1)?.is_some() {
                    return Err(Failure::Unsupported);
                }
                ext.get(4)?;
                ext.end()?;
            }
        }
        info.end()?;
        Ok(Timestamp {
            policy,
            seconds,
            fraction: fraction.strip_prefix(b".").unwrap_or_default(),
            name,
        })
    };
    read().map_err(|e| match e {
        Failure::Malformed => Error::Timestamp,
        Failure::Unsupported => Error::Unsupported,
        Failure::Capacity => Error::Capacity,
    })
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
