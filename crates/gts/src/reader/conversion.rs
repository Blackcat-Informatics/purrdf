// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Generation 1 item evidence before projection to the legacy graph.

use std::{borrow::Cow, ops::Range};

use purrdf_lex::cbor::{self, StructuralItem, Value, head};

use super::{
    Codec, FastMap, ItemError, PayloadCause, PayloadError, SliceItems, catalog_fields,
    encoded_frame, header_dictionaries,
    payload::{PayloadContext, TransformAdmission},
};
use crate::wire::TornAppendError;

mod blobs;
mod fields;
mod file;
mod layout;
mod map_rdf;
mod metadata;
mod rdf_fold;
mod rows;
mod segments;
mod suppress;
mod terms;
mod values;
mod visibility;

mod procedure;
pub use procedure::{
    ConversionCapacity, ConversionError, ConversionOutcome, ConversionProof, ConversionProofCheck,
    ConversionProofChecks, ConversionReason, ConversionStop, convert, verify_conversion_proof,
};

const SOURCE_LIMITS: cbor::Limits = cbor::Limits {
    max_depth: usize::MAX,
};

pub(in crate::reader) struct ConversionItems<'a>(SliceItems<'a>);

pub(in crate::reader) enum ConversionItem<'a> {
    Complete {
        extent: Range<u64>,
        fields: StructuralItem<'a>,
        header: bool,
        has_signature: bool,
    },
    Unframed {
        extent: Range<u64>,
        failure: TornAppendError,
    },
}

impl<'a> ConversionItems<'a> {
    pub(in crate::reader) const fn new(bytes: &'a [u8]) -> Self {
        Self(SliceItems {
            remaining: bytes,
            offset: 0,
            maximum: None,
        })
    }

    pub(in crate::reader) fn next(&mut self) -> Option<ConversionItem<'a>> {
        // The conversion reading has no fixed nesting ceiling. Structural
        // traversal retains its fallible stack and is bounded by source bytes.
        match self.0.next_with(
            |bytes| cbor::structural_prefix(bytes, SOURCE_LIMITS),
            |raw| {
                let header = encoded_frame::is_header(raw)?;
                let fields = if header {
                    raw.tag().map_or(raw, |(_, child)| child)
                } else {
                    raw
                };
                let has_signature = !header && fields.get("sig")?.is_some();
                Ok((fields, header, has_signature))
            },
        ) {
            Ok(Some(((fields, header, has_signature), start, end))) => {
                Some(ConversionItem::Complete {
                    extent: start..end,
                    fields,
                    header,
                    has_signature,
                })
            }
            Ok(None) => None,
            Err(ItemError::Torn(failure)) => {
                // Only the complete prefix advanced the cursor. Its start
                // and remainder still identify the unframed suffix.
                let start = self.0.offset;
                let end = start + self.0.remaining.len() as u64;
                self.0.remaining = &[];
                Some(ConversionItem::Unframed {
                    extent: start..end,
                    failure,
                })
            }
            Err(ItemError::Dictionary(_) | ItemError::Limit { .. }) => {
                unreachable!("a resident conversion cursor has no dictionary or framing limit")
            }
        }
    }
}

/// Decode only the structural codec inputs. Metadata and unknown fields
/// remain in the item view, not in the legacy decoder's stricter Value tree.
fn catalog(header: StructuralItem<'_>) -> Result<FastMap<i128, Codec>, terms::Failure> {
    let text =
        |value| purrdf_lex::allocation::string_with_reserve(value, String::try_reserve_exact);
    let mut structure = Vec::new();
    structure.try_reserve_exact(2)?;
    if let Some(dictionaries) = header.get("dct")? {
        structure.push((Value::Text(text("dct")?), dictionaries.decode()?));
    }
    if let Some(codecs) = header.get("cat")?.and_then(StructuralItem::map) {
        let mut entries = Vec::new();
        for entry in codecs {
            let (id, raw) = entry?;
            if id.major() > head::NEGATIVE || raw.major() != head::MAP {
                continue;
            }
            let mut fields = Vec::new();
            fields.try_reserve_exact(4)?;
            for key in ["name", "cls", "dct", "level"] {
                if let Some(value) = raw.get(key)? {
                    fields.push((Value::Text(text(key)?), value.decode()?));
                }
            }
            entries.try_reserve(1)?;
            entries.push((id.decode()?, Value::Map(fields)));
        }
        structure.push((Value::Text(text("cat")?), Value::Map(entries)));
    }
    let mut dictionaries = FastMap::default();
    for (name, bytes) in header_dictionaries(&structure) {
        dictionaries.try_reserve(1)?;
        dictionaries.insert(name, bytes);
    }
    let mut catalog = FastMap::default();
    for fields in catalog_fields(&structure, &dictionaries) {
        let dct = fields
            .dct
            .map(|bytes| {
                let mut owned = Vec::new();
                owned.try_reserve_exact(bytes.len())?;
                owned.extend_from_slice(bytes);
                Ok::<_, std::collections::TryReserveError>(owned)
            })
            .transpose()?;
        catalog.try_reserve(1)?;
        catalog.insert(
            fields.id,
            Codec {
                name: text(fields.name)?,
                cls: text(fields.cls)?,
                dct,
                level: fields.level,
            },
        );
    }
    Ok(catalog)
}

pub(in crate::reader) enum ConversionPayload<'a> {
    Inline(Option<StructuralItem<'a>>),
    Transformed(Vec<u8>),
    Blob(Cow<'a, [u8]>),
}

impl ConversionPayload<'_> {
    pub(in crate::reader) fn decoded_len(&self) -> usize {
        match self {
            Self::Inline(item) => item.map_or(0, |item| item.encoded().len()),
            Self::Transformed(bytes) => bytes.len(),
            Self::Blob(bytes) => bytes.len(),
        }
    }
}

pub(in crate::reader) fn decode_payload<'a>(
    fields: StructuralItem<'a>,
    catalog: &FastMap<i128, Codec>,
    blob: bool,
    admission: &mut dyn TransformAdmission,
) -> Result<ConversionPayload<'a>, PayloadError> {
    let d = fields.get("d")?;
    let chain = fields.get("x")?.and_then(StructuralItem::array);
    let mut ids = Vec::new();
    for item in chain.into_iter().flatten() {
        ids.try_reserve(1).map_err(std::io::Error::other)?;
        ids.push(item?.decode()?);
    }
    if ids.is_empty() && !blob {
        return Ok(ConversionPayload::Inline(d));
    }
    let bytes = if let Some(chunks) = d.and_then(StructuralItem::byte_chunks) {
        if ids.is_empty()
            && let Some(limit) = admission.limit()
            && chunks.byte_len() > limit
        {
            return Err(PayloadError::Budget(PayloadCause::DecodedFrameLimit {
                actual: chunks.byte_len(),
                limit,
            }));
        }
        if let Some(contiguous) = chunks.contiguous() {
            Some(Cow::Borrowed(contiguous))
        } else {
            let mut joined = Vec::new();
            joined
                .try_reserve_exact(chunks.byte_len())
                .map_err(std::io::Error::other)?;
            joined.extend(chunks.flatten().copied());
            Some(Cow::Owned(joined))
        }
    } else {
        None
    };
    if !ids.is_empty() {
        let bytes = bytes
            .as_deref()
            .ok_or(PayloadError::Damaged(PayloadCause::TransformedNotBytes))?;
        let decoded = PayloadContext {
            catalog,
            content_key: None,
        }
        .transform(&ids, bytes, admission)?;
        if blob {
            return Ok(ConversionPayload::Blob(Cow::Owned(decoded)));
        }
        StructuralItem::parse(&decoded, SOURCE_LIMITS).map_err(|cause| {
            PayloadError::Damaged(PayloadCause::DecodedCbor {
                actual: decoded.len(),
                cause: Box::new(cause),
            })
        })?;
        return Ok(ConversionPayload::Transformed(decoded));
    }
    if blob && let Some(bytes) = bytes {
        return Ok(ConversionPayload::Blob(bytes));
    }
    Ok(ConversionPayload::Inline(d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{EncodeOptions, encode_chain_with_options};
    use crate::reader::payload::FixedTransformAdmission;

    #[test]
    fn conversion_items_keep_raw_fields_and_the_torn_suffix_extent() {
        let bytes = b"\xa1\x63gts\x02\xa3\x61t\x61m\x63sig\xf6\x61d\x61\xff\x82\x01";
        let mut items = ConversionItems::new(bytes);
        let Some(ConversionItem::Complete {
            extent,
            fields,
            header: true,
            has_signature: false,
        }) = items.next()
        else {
            panic!("header did not retain its source fields");
        };
        assert_eq!(extent, 0..6);
        assert_eq!(fields.encoded(), &bytes[..6]);
        let Some(ConversionItem::Complete {
            extent,
            fields,
            header: false,
            has_signature: true,
        }) = items.next()
        else {
            panic!("frame did not retain the signature field and payload");
        };
        assert_eq!(extent, 6..20);
        let raw = fields.get("d").unwrap().unwrap();
        assert_eq!(raw.text_chunks().unwrap().contiguous(), Some(&b"\xff"[..]));
        let Some(ConversionItem::Unframed { extent, failure }) = items.next() else {
            panic!("torn tail did not give its extent");
        };
        assert_eq!(extent, 20..22);
        assert_eq!(failure.cause.kind(), cbor::DecodeErrorKind::Truncated);
        assert!(items.next().is_none());
    }

    #[test]
    fn untransformed_chunked_blob_obeys_the_decoded_limit_before_joining() {
        let raw = [0xa1, 0x61, b'd', 0x5f, 0x41, 1, 0x42, 2, 3, 0xff];
        let fields = StructuralItem::parse(&raw, SOURCE_LIMITS).unwrap();
        let catalog = FastMap::default();
        assert!(matches!(
            decode_payload(fields, &catalog, true, &mut FixedTransformAdmission::new(2)),
            Err(PayloadError::Budget(PayloadCause::DecodedFrameLimit {
                actual: 3,
                limit: 2
            }))
        ));
        let result =
            decode_payload(fields, &catalog, true, &mut FixedTransformAdmission::new(3)).unwrap();
        assert!(matches!(result, ConversionPayload::Blob(bytes) if bytes.as_ref() == [1, 2, 3]));
    }

    #[test]
    fn conversion_uses_named_dictionary_before_judging_decoded_text() {
        let text = |value: &str| Value::Text(value.into());
        let id = Value::Integer(3_u64.into());
        let sample = b"formats can carry text without admitting the text as UTF-8".repeat(12);
        let dictionary = crate::dict::raw_content_dict(&[&sample], 512).unwrap();
        let plain = [0x61, 0xff];
        let stored = encode_chain_with_options(
            &["zstd".into()],
            &plain,
            EncodeOptions {
                dict: Some(&dictionary),
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        let header = |dictionary_table| {
            cbor::encode(&Value::Map(vec![
                (
                    text("cat"),
                    Value::Map(vec![(
                        id.clone(),
                        Value::Map(vec![
                            (text("name"), text("zstd")),
                            (text("cls"), text("compress")),
                            (text("dct"), text("sample")),
                        ]),
                    )]),
                ),
                (text("dct"), Value::Map(dictionary_table)),
            ]))
        };
        let frame = cbor::encode(&Value::Map(vec![
            (text("x"), Value::Array(vec![id.clone()])),
            (text("d"), Value::Bytes(stored)),
        ]));
        let frame = StructuralItem::parse(&frame, SOURCE_LIMITS).unwrap();
        let header_with_dict = header(vec![(text("sample"), Value::Bytes(dictionary))]);
        let header_with_dict = StructuralItem::parse(&header_with_dict, SOURCE_LIMITS).unwrap();
        let mut admission = FixedTransformAdmission::new(1024);
        let decoded = decode_payload(
            frame,
            &catalog(header_with_dict).unwrap(),
            false,
            &mut admission,
        )
        .unwrap();
        assert_eq!(decoded.decoded_len(), plain.len());
        let ConversionPayload::Transformed(decoded) = decoded else {
            panic!("conversion lost the transformed payload");
        };
        assert_eq!(decoded, plain);
        assert_eq!(
            cbor::decode(&decoded, cbor::Limits::DEFAULT)
                .unwrap_err()
                .kind(),
            cbor::DecodeErrorKind::InvalidUtf8,
        );
        let header_without_dict = header(Vec::new());
        let header_without_dict =
            StructuralItem::parse(&header_without_dict, SOURCE_LIMITS).unwrap();
        assert!(matches!(
            decode_payload(
                frame,
                &catalog(header_without_dict).unwrap(),
                false,
                &mut admission
            ),
            Err(PayloadError::Unavailable {
                reason: "unknown-codec",
                ..
            })
        ));
    }
}
