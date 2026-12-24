// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Single-range HTTP transport for an independently pinned static representation.

use std::borrow::Cow;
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
        let (extent, input) = Self::bind(extent, tag, send)?;
        Ok(SnapshotReader::new(extent, limits, input))
    }

    /// Bind a range input for a member resolver under the caller's read budget.
    /// The extent and strong tag must identify the same authorized object.
    /// The callback follows the conditional GET contract of [`Self::reader`].
    ///
    /// # Errors
    /// Rejects a missing, weak or malformed entity tag before any request.
    pub fn bind(extent: u64, tag: &'a [u8], send: F) -> Result<(u64, Self), SnapshotError> {
        let [b'"', opaque @ .., b'"'] = tag else {
            return Err(SnapshotError::Identity);
        };
        if !opaque
            .iter()
            .all(|b| matches!(b, 0x21 | 0x23..=0x7e | 0x80..))
        {
            return Err(SnapshotError::Identity);
        }
        Ok((extent, Self { extent, tag, send }))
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

/// One immutable HTTP representation. Only bind bytes separately published
/// for the audience of this URL. Never bind a mixed working archive.
pub struct HttpObject<'a> {
    audience: Cow<'a, str>,
    bytes: Cow<'a, [u8]>,
    tag: [u8; 66],
}

purrdf_hash::debug_non_exhaustive!(HttpObject<'_> {});

/// An HTTP GET or HEAD after the host bounds and parses the request headers.
/// Pass each field once, with outer whitespace removed. Combine multiple
/// If-Match fields as a list and reject duplicate Range or If-Range fields.
#[derive(Clone, Copy, Debug, Default)]
pub struct HttpRead<'a> {
    /// Send headers only and ignore the Range field.
    pub head: bool,
    /// One byte range, including its unit.
    pub range: Option<&'a str>,
    /// Strong validator list or wildcard.
    pub if_match: Option<&'a str>,
    /// Only use the range for this exact strong validator.
    pub if_range: Option<&'a str>,
}

/// Reply for a single immutable representation. Use the exact body and
/// content length, without encoding or transforming the payload.
pub struct HttpReply<'a> {
    /// HTTP response status.
    pub status: u16,
    /// Strong entity tag for authorized requests.
    pub etag: Option<&'a str>,
    /// Length advertised even for HEAD.
    pub length: usize,
    /// Content-Range for a partial or unsatisfiable response.
    pub content_range: Option<HttpContentRange>,
    /// Response bytes, empty for HEAD and failures.
    pub body: &'a [u8],
}

purrdf_hash::debug_non_exhaustive!(HttpReply<'_> {status, length, content_range});

/// Exact Content-Range field with an inclusive upper bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpContentRange {
    /// Inclusive endpoints and complete representation length.
    Slice(usize, usize, usize),
    /// The requested interval lies outside this representation.
    Unsatisfied(usize),
}

impl core::fmt::Display for HttpContentRange {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Slice(first, last, extent) => write!(f, "bytes {first}-{last}/{extent}"),
            Self::Unsatisfied(extent) => write!(f, "bytes */{extent}"),
        }
    }
}

fn single_range(spec: &str, extent: usize) -> Option<core::ops::Range<usize>> {
    let (first, last) = spec.trim().split_once('-')?;
    let number = |digits: &str| {
        if digits.is_empty() || !digits.as_bytes().iter().all(u8::is_ascii_digit) {
            return None;
        }
        Some(digits.parse::<usize>().unwrap_or(usize::MAX))
    };
    let span = if first.is_empty() {
        extent.saturating_sub(number(last)?)..extent
    } else {
        let end = if last.is_empty() {
            extent
        } else {
            number(last)?.saturating_add(1).min(extent)
        };
        number(first)?..end
    };
    (!span.is_empty()).then_some(span)
}

impl<'a> HttpObject<'a> {
    /// Bind an immutable export to its intended audience. The strong
    /// validator covers the precise transmitted bytes.
    ///
    /// # Panics
    /// Panics if the shared hex encoder cannot encode 32 bytes into 64 digits.
    #[must_use]
    pub fn new(bytes: &'a [u8], audience: &'a str) -> Self {
        let mut tag = [b'"'; 66];
        purrdf_hash::hex::encode_to_slice(
            purrdf_hash::blake3::hash(bytes).as_bytes(),
            &mut tag[1..65],
        )
        .expect("a 32-byte digest has 64 hexadecimal digits");
        Self {
            audience: Cow::Borrowed(audience),
            bytes: Cow::Borrowed(bytes),
            tag,
        }
    }

    /// Move a staged payload and grant into a long-lived route table.
    ///
    /// # Panics
    /// Panics under the same conditions as [Self::new].
    #[must_use]
    pub fn owned(bytes: Vec<u8>, audience: String) -> HttpObject<'static> {
        let tag = HttpObject::new(&bytes, &audience).tag;
        HttpObject {
            bytes: Cow::Owned(bytes),
            audience: Cow::Owned(audience),
            tag,
        }
    }

    /// Check authorization before any validator or range decision. Use a
    /// fresh authorization for the URL and supplied audience on each call.
    /// A blank audience or denial returns 404 with no validator or
    /// representation length. A stale
    /// If-Match yields 412. A stale If-Range requests the whole representation.
    /// An unknown unit leaves the range unused. A malformed, multiple or
    /// unsatisfiable byte range returns 416. A response
    /// exceeding the body's byte budget returns 503. No bytes are copied.
    ///
    /// # Panics
    /// Panics if the generated hexadecimal tag contains invalid UTF-8.
    pub fn reply(
        &self,
        request: HttpRead<'_>,
        max_body: usize,
        authorize: impl FnOnce(&str) -> bool,
    ) -> HttpReply<'_> {
        self.conditional_reply(request, None, max_body, authorize)
    }

    /// Evaluate If-None-Match after authorization and If-Match, before Range.
    /// Use weak comparison for GET and HEAD. Omit Content-Length on 304.
    ///
    /// # Panics
    /// Panics under the same conditions as [Self::reply].
    pub fn conditional_reply(
        &self,
        request: HttpRead<'_>,
        if_none_match: Option<&str>,
        max_body: usize,
        authorize: impl FnOnce(&str) -> bool,
    ) -> HttpReply<'_> {
        let mut reply = HttpReply {
            status: 404,
            etag: None,
            length: 0,
            content_range: None,
            body: &[],
        };
        if self.audience.trim().is_empty() || !authorize(&self.audience) {
            return reply;
        }
        let tag = str::from_utf8(&self.tag)
            .expect("the entity tag consists of quotes and hexadecimal digits");
        reply.etag = Some(tag);
        if request
            .if_match
            .is_some_and(|tags| tags != "*" && !tags.split(',').any(|v| v.trim() == tag))
        {
            reply.status = 412;
            return reply;
        }
        if if_none_match.is_some_and(|tags| {
            tags == "*"
                || tags.split(',').any(|v| {
                    let item = v.trim();
                    item.strip_prefix("W/").unwrap_or(item) == tag
                })
        }) {
            reply.status = 304;
            return reply;
        }
        let extent = self.bytes.len();
        if request.head {
            reply.status = 200;
            reply.length = extent;
            return reply;
        }
        let (status, span, content_range) = if let Some((unit, spec)) = request
            .range
            .map(|field| field.split_once('=').unwrap_or((field, "")))
            && unit.trim_ascii().eq_ignore_ascii_case("bytes")
            && request.if_range.is_none_or(|value| value == tag)
        {
            let Some(span) = single_range(spec, extent) else {
                reply.status = 416;
                reply.content_range = Some(HttpContentRange::Unsatisfied(extent));
                return reply;
            };
            let range = HttpContentRange::Slice(span.start, span.end - 1, extent);
            (206, span, Some(range))
        } else {
            (200, 0..extent, None)
        };
        if span.len() > max_body {
            reply.status = 503;
            return reply;
        }
        reply.status = status;
        reply.length = span.len();
        reply.content_range = content_range;
        reply.body = &self.bytes[span];
        reply
    }
}
