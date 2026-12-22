// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Single-range HTTP transport for an independently pinned static representation.

use std::io::{self, Read};

use super::{SnapshotBounds, SnapshotError, SnapshotRangeInput, SnapshotReader, SnapshotTraffic};

/// A conditional GET for one inclusive byte interval of the selected resource.
/// Send `Range: bytes=first-last`, `If-Match` with the complete quoted tag and
/// `Accept-Encoding: identity`. Keep the resource fixed throughout the session.
#[derive(Clone, Copy, Debug)]
pub struct HttpRangeRequest<'a> {
    /// First byte, relative to the start of the representation.
    pub first: u64,
    /// Last byte, inclusive.
    pub last: u64,
    /// Strong entity tag, including the quotation marks.
    pub if_match: &'a [u8],
}

/// A single HTTP response before consuming its body.
///
/// The host bounds headers, exposes all occurrences of each field, and
/// enforces HTTP message framing. It must disable automatic decompression,
/// redirects, prefetch and retries. Read only the selected response body.
/// Record the request, representation and outcome even on failure.
pub trait HttpRangeResponse: Read {
    /// Final HTTP status code.
    fn status(&self) -> u16;

    /// Field names and values after HTTP parsing and removal of outer whitespace.
    fn headers(&self) -> impl Iterator<Item = (&[u8], &[u8])>;
}

/// An immutable representation with a caller-supplied length and strong validator.
#[derive(Debug)]
pub struct HttpSnapshot<'a, F> {
    extent: u64,
    tag: &'a [u8],
    send: F,
}

impl<'a, F, B> HttpSnapshot<'a, F>
where
    F: FnMut(HttpRangeRequest<'a>) -> io::Result<B>,
    B: HttpRangeResponse,
{
    /// Bind an exact range reader to one immutable HTTP resource.
    ///
    /// Use an independent HTTP validator for the physical bytes. Authenticate
    /// the publication and derivation separately. The callback sends one
    /// conditional GET per call and returns after receiving the headers.
    ///
    /// # Errors
    /// Rejects a missing, weak or malformed entity tag before any request.
    pub fn reader(
        extent: u64,
        tag: &'a [u8],
        limits: SnapshotBounds,
        send: F,
    ) -> Result<SnapshotReader<Self>, SnapshotError> {
        let [b'"', opaque @ .., b'"'] = tag else {
            return Err(SnapshotError::Identity);
        };
        if !opaque
            .iter()
            .all(|b| matches!(b, 0x21 | 0x23..=0x7e | 0x80..))
        {
            return Err(SnapshotError::Identity);
        }
        Ok(SnapshotReader::new(
            extent,
            limits,
            Self { extent, tag, send },
        ))
    }
}

fn decimal(field: &[u8]) -> Option<u64> {
    if field.is_empty() || !field.iter().all(u8::is_ascii_digit) {
        return None;
    }
    str::from_utf8(field).ok()?.parse().ok()
}

fn interval(value: &[u8]) -> Option<(u64, u64, u64)> {
    let (unit, rest) = value.split_at_checked(6)?;
    if !unit.eq_ignore_ascii_case(b"bytes ") {
        return None;
    }
    let parts = str::from_utf8(rest).ok()?.split_once('/')?;
    let (first, last) = parts.0.split_once('-')?;
    Some((
        decimal(first.as_bytes())?,
        decimal(last.as_bytes())?,
        decimal(parts.1.as_bytes())?,
    ))
}

impl HttpRangeRequest<'_> {
    fn verify(self, response: &impl HttpRangeResponse, extent: u64) -> Result<(), SnapshotError> {
        match response.status() {
            206 => {}
            404 | 503 => return Err(SnapshotError::Withheld),
            412 => return Err(SnapshotError::Identity),
            code => return Err(SnapshotError::HttpStatus(code)),
        }
        let mut range = None;
        let mut length = None;
        let mut validator = None;
        let mut media_type = None;
        for (name, value) in response.headers() {
            let field = if name.eq_ignore_ascii_case(b"content-range") {
                &mut range
            } else if name.eq_ignore_ascii_case(b"content-length") {
                &mut length
            } else if name.eq_ignore_ascii_case(b"etag") {
                &mut validator
            } else if name.eq_ignore_ascii_case(b"content-type") {
                &mut media_type
            } else if name.eq_ignore_ascii_case(b"content-encoding")
                || name.eq_ignore_ascii_case(b"transfer-encoding")
            {
                return Err(SnapshotError::HttpHeaders);
            } else {
                continue;
            };
            if field.replace(value).is_some() {
                return Err(SnapshotError::HttpHeaders);
            }
        }
        if validator != Some(self.if_match) {
            return Err(SnapshotError::Identity);
        }
        if media_type.is_some_and(|value| {
            value.split(|&b| b == b';').next().is_some_and(|mime| {
                mime.trim_ascii()
                    .eq_ignore_ascii_case(b"multipart/byteranges")
            })
        }) || range.and_then(interval) != Some((self.first, self.last, extent))
            || length.and_then(decimal) != Some(self.last - self.first + 1)
        {
            return Err(SnapshotError::HttpHeaders);
        }
        Ok(())
    }
}

impl<'a, F, B> SnapshotRangeInput for HttpSnapshot<'a, F>
where
    F: FnMut(HttpRangeRequest<'a>) -> io::Result<B>,
    B: HttpRangeResponse,
{
    fn range(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
    ) -> Result<Vec<u8>, SnapshotError> {
        let end = start
            .checked_add(length)
            .filter(|&n| n <= self.extent && length > 0)
            .ok_or(SnapshotError::Extent)?;
        let request = HttpRangeRequest {
            first: start,
            last: end - 1,
            if_match: self.tag,
        };
        let mut bytes = usage.request_buffer(length, limits)?;
        let mut response = (self.send)(request)?;
        request.verify(&response, self.extent)?;
        let mut received = 0;
        while received < bytes.len() {
            match response.read(&mut bytes[received..]) {
                Ok(0) => {
                    return Err(SnapshotError::ResponseLength {
                        expected: bytes.len(),
                        received,
                    });
                }
                Ok(n) => received += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(bytes)
    }
}
