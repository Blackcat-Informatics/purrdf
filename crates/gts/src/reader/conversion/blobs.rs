// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! File-wide generation 1 blob declarations and their conversion identities.

use std::borrow::Cow;

use purrdf_hash::{blake3, hex};
use purrdf_lex::cbor::{StructuralItem, Value, head};

use crate::{FastMap, v2::ValueName};

use super::{
    metadata::{Metadata, carried},
    terms::{Failure, Finding, keep},
};

pub(super) type Digest = [u8; 32];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum DigestField {
    Bytes(Digest),
    Text(String),
}

impl DigestField {
    pub(super) fn from_value(value: Value) -> Result<Self, Finding> {
        if let Some(bytes) = value.as_bytes() {
            return Digest::try_from(bytes)
                .map(Self::Bytes)
                .map_err(|_| Finding::FrameShape);
        }
        value
            .into_text()
            .map(Self::Text)
            .map_err(|_| Finding::FrameShape)
    }

    fn matches(&self, digest: &Digest) -> bool {
        match self {
            Self::Bytes(written) => written == digest,
            Self::Text(written) => written.as_bytes() == digest_spelling(digest),
        }
    }
}

pub(super) fn digest_spelling(digest: &Digest) -> [u8; 71] {
    let mut spelling = [0; 71];
    spelling[..7].copy_from_slice(b"blake3:");
    hex::encode_to_slice(digest, &mut spelling[7..]).expect("32 bytes occupy 64 hex digits");
    spelling
}

#[cfg(test)]
pub(super) fn digest_text(digest: &Digest) -> String {
    String::from_utf8(digest_spelling(digest).into()).unwrap()
}

/// Contains generated spellings of every digest whose bytes the source holds.
/// A source spelling is only a lookup key, never an input to a hex decoder.
#[derive(Default)]
pub(super) struct HeldDigests(FastMap<[u8; 71], Digest>);

impl HeldDigests {
    pub(super) fn hold(&mut self, digest: Digest) -> Result<(), Failure> {
        self.0.try_reserve(1)?;
        self.0.insert(digest_spelling(&digest), digest);
        Ok(())
    }

    pub(super) fn resolve(&self, field: DigestField) -> DigestField {
        match field {
            DigestField::Text(text) => self
                .0
                .get(text.as_bytes())
                .copied()
                .map_or(DigestField::Text(text), DigestField::Bytes),
            field @ DigestField::Bytes(_) => field,
        }
    }

    pub(super) fn bytes<'a>(&'a self, field: &'a DigestField) -> Option<&'a Digest> {
        match field {
            DigestField::Bytes(digest) => Some(digest),
            DigestField::Text(text) => self.0.get(text.as_bytes()),
        }
    }
}

pub(super) struct Declaration<'a> {
    digest: DigestField,
    bytes: Option<Cow<'a, [u8]>>,
    publication: Vec<(Value, Value)>,
}

pub(super) struct Inline<'a> {
    pub(super) digest: Digest,
    bytes: Cow<'a, [u8]>,
}

impl<'a> Inline<'a> {
    pub(super) fn new(bytes: Cow<'a, [u8]>) -> Self {
        Self {
            digest: *blake3::hash(&bytes).as_bytes(),
            bytes,
        }
    }
}

impl<'a> Declaration<'a> {
    pub(super) const fn has_bytes(&self) -> bool {
        self.bytes.is_some()
    }

    pub(super) fn frame(
        fields: StructuralItem<'_>,
        inline: Option<Inline<'a>>,
    ) -> Result<Self, Failure> {
        let publication = fields.get("pub")?;
        let digest = publication
            .map(|item| item.get("digest"))
            .transpose()?
            .flatten();
        let mut finding = None;
        let digest = match inline.as_ref() {
            Some(inline) => inline_digest(digest, inline.digest),
            None => digest
                .filter(|item| matches!(item.major(), head::BYTES | head::TEXT))
                .ok_or_else(|| Finding::FrameShape.into())
                .and_then(carried)
                .and_then(|value| DigestField::from_value(value).map_err(Failure::from)),
        };
        let digest = keep(&mut finding, digest)?;
        let publication = keep(&mut finding, publication.map(read_publication).transpose())?
            .flatten()
            .unwrap_or_default();
        let digest = digest.ok_or_else(|| finding.unwrap_or(Finding::FrameShape))?;
        if let Some(finding) = finding {
            return Err(finding.into());
        }
        Ok(Self {
            digest,
            bytes: inline.map(|inline| inline.bytes),
            publication,
        })
    }

    pub(super) fn snapshot(key: StructuralItem<'_>, inline: Inline<'a>) -> Result<Self, Failure> {
        Ok(Self {
            digest: inline_digest(Some(key), inline.digest)?,
            bytes: Some(inline.bytes),
            publication: Vec::new(),
        })
    }

    pub(super) fn hold(&self, digests: &mut HeldDigests) -> Result<(), Failure> {
        if let DigestField::Bytes(digest) = self.digest {
            digests.hold(digest)?;
        }
        Ok(())
    }
}

fn read_publication(item: StructuralItem<'_>) -> Result<Vec<(Value, Value)>, Failure> {
    let pairs = item.map().ok_or(Finding::FrameShape)?;
    let mut finding = None;
    let mut entries = Vec::new();
    for pair in pairs {
        let (key, value) = pair?;
        let Some(key) = keep(&mut finding, carried(key))? else {
            continue;
        };
        // The digest is judged separately and is not a carried map entry.
        if key.as_text() == Some("digest") {
            continue;
        }
        // A mistyped publication field has no carried text, even when
        // that value contains nested strings.
        if matches!(key.as_text(), Some("mt" | "rep")) && value.text_chunks().is_none() {
            finding.get_or_insert(Finding::FrameShape);
            continue;
        }
        if let Some(value) = keep(&mut finding, carried(value))? {
            entries.try_reserve(1)?;
            entries.push((key, value));
        }
    }
    match finding {
        Some(finding) => Err(finding.into()),
        None => Ok(entries),
    }
}

fn inline_digest(item: Option<StructuralItem<'_>>, digest: Digest) -> Result<DigestField, Failure> {
    if let Some(item) = item {
        let claim = match carried(item) {
            Ok(value) => DigestField::from_value(value).map_err(|_| Finding::BlobDigest)?,
            Err(Failure::Semantic(Finding::Shape)) => return Err(Finding::BlobDigest.into()),
            Err(failure) => return Err(failure),
        };
        if !claim.matches(&digest) {
            return Err(Finding::BlobDigest.into());
        }
    }
    Ok(DigestField::Bytes(digest))
}

struct Merged<'a> {
    index: usize,
    bytes: Option<Cow<'a, [u8]>>,
    publication: Metadata,
}

#[derive(Default)]
pub(super) struct Blobs<'a> {
    entries: FastMap<DigestField, Merged<'a>>,
}

/// A source blob after its publication metadata has been folded in file order.
pub(super) struct Blob<'a> {
    pub(super) digest: DigestField,
    pub(super) held: Option<(ValueName, Cow<'a, [u8]>)>,
    pub(super) media_type: Option<String>,
    pub(super) representation: Option<String>,
    pub(super) other: Option<Value>,
}

impl<'a> Blobs<'a> {
    /// Ingest only after collecting all held digests, including suppression
    /// targets and stored frame identifiers, through the source item pass.
    pub(super) fn observe(
        &mut self,
        declaration: Declaration<'a>,
        digests: &HeldDigests,
    ) -> Result<usize, Failure> {
        let key = digests.resolve(declaration.digest);
        let index = self.entries.len();
        self.entries.try_reserve(1)?;
        let merged = self.entries.entry(key).or_insert_with(|| Merged {
            index,
            bytes: None,
            publication: Metadata::default(),
        });
        if merged.bytes.is_none() {
            merged.bytes = declaration.bytes;
        }
        merged.publication.merge_entries(declaration.publication)?;
        Ok(merged.index)
    }

    pub(super) fn finish(self) -> Result<Vec<Blob<'a>>, Failure> {
        let mut result = Vec::new();
        let mut entries = Vec::new();
        result.try_reserve_exact(self.entries.len())?;
        entries.try_reserve_exact(self.entries.len())?;
        entries.extend(self.entries);
        entries.sort_unstable_by_key(|(_, entry)| entry.index);
        for (digest, entry) in entries {
            let mut media_type = None;
            let mut representation = None;
            let publication = entry.publication.into_entries()?;
            let mut other = Vec::new();
            other.try_reserve_exact(publication.len())?;
            for (key, value) in publication {
                match key.as_text() {
                    Some("mt") => {
                        media_type = Some(value.into_text().map_err(|_| Finding::FrameShape)?);
                    }
                    Some("rep") => {
                        representation = Some(value.into_text().map_err(|_| Finding::FrameShape)?);
                    }
                    _ => other.push((key, value)),
                }
            }
            result.push(Blob {
                digest,
                held: entry.bytes.map(|bytes| (ValueName::of(&bytes), bytes)),
                media_type,
                representation,
                other: (!other.is_empty()).then_some(Value::Map(other)),
            });
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::conversion::SOURCE_LIMITS;

    fn frame(publication: &[(Value, Value)]) -> Vec<u8> {
        let value = Value::Map(vec![("pub".into(), Value::Map(publication.to_vec()))]);
        let mut bytes = Vec::new();
        purrdf_lex::cbor::write_canonical_wide(&value, &mut bytes).unwrap();
        bytes
    }

    fn item(bytes: &[u8]) -> StructuralItem<'_> {
        StructuralItem::parse(bytes, SOURCE_LIMITS).unwrap()
    }

    #[test]
    fn blob_digest_and_carried_text_follow_item_rule_order() {
        let malformed = b"\xa1\x63pub\xa2\x66digest\x81\x61\xff\x63rep\x61r";
        let malformed_and_text = b"\xa1\x63pub\xa2\x66digest\x81\x61\xff\x63rep\x61\xff";
        let invalid_text_digest = b"\xa1\x63pub\xa1\x66digest\x61\xff";
        for (bytes, inline, expected) in [
            (malformed.as_slice(), false, Finding::FrameShape),
            (malformed_and_text.as_slice(), false, Finding::Shape),
            (invalid_text_digest.as_slice(), false, Finding::Shape),
            (malformed_and_text.as_slice(), true, Finding::BlobDigest),
        ] {
            let inline = inline.then(|| Inline::new(Cow::Borrowed(b"held bytes")));
            let error = Declaration::frame(item(bytes), inline).err();
            assert!(
                matches!(error, Some(Failure::Semantic(actual)) if actual == expected),
                "expected {expected:?}, got {error:?}"
            );
        }

        for digest in [
            DigestField::Text("d".into()),
            DigestField::Bytes([0x12; 32]),
        ] {
            let value = match &digest {
                DigestField::Text(text) => Value::from(text.as_str()),
                DigestField::Bytes(bytes) => Value::Bytes(bytes.to_vec()),
            };
            let valid = frame(&[("digest".into(), value), ("rep".into(), "r".into())]);
            let declaration = Declaration::frame(item(&valid), None).unwrap();
            assert_eq!(declaration.digest, digest);
            assert!(!declaration.has_bytes());
        }
    }

    #[test]
    fn a_nontext_publication_field_is_not_converted_as_nested_text() {
        for field in ["rep", "mt"] {
            let mut prefix = b"\xa1\x63pub\xa2\x66digest\x61d".to_vec();
            head::write_text(&mut prefix, field).unwrap();
            for (value, finding) in [
                (b"\x81\x61\xff".as_slice(), Some(Finding::FrameShape)),
                (b"\x61\xff".as_slice(), Some(Finding::Shape)),
                (b"\x61r".as_slice(), None),
            ] {
                let bytes = [prefix.as_slice(), value].concat();
                let actual = Declaration::frame(item(&bytes), None);
                if let Some(expected) = finding {
                    assert!(
                        matches!(actual, Err(Failure::Semantic(actual)) if actual == expected),
                        "expected {expected:?} for {field}",
                    );
                } else {
                    assert!(actual.is_ok());
                }
            }
        }
        // The wrong shape of one field does not hide an earlier-rule fault
        // in another value that the conversion would actually carry.
        let other_bad_text = b"\xa1\x63pub\xa3\x66digest\x61d\x63rep\x81\x61\xff\x61x\x61\xff";
        assert!(matches!(
            Declaration::frame(item(other_bad_text), None),
            Err(Failure::Semantic(Finding::Shape))
        ));
    }

    #[test]
    fn forward_digest_text_merges_into_inline_blob_without_parsing_text() {
        let content: &[u8] = b"held bytes";
        let digest = *blake3::hash(content).as_bytes();
        let spelling = digest_text(&digest);
        let early = frame(&[
            ("digest".into(), spelling.as_str().into()),
            ("rep".into(), "full".into()),
            (1_u64.into(), 2_u64.into()),
        ]);
        let inline = frame(&[("mt".into(), "".into()), (1_u64.into(), 3_u64.into())]);
        let wrong_spelling = spelling.to_ascii_uppercase();
        let different = frame(&[("digest".into(), wrong_spelling.as_str().into())]);
        assert!(matches!(
            Declaration::frame(item(&different), Some(Inline::new(Cow::Borrowed(content)))),
            Err(Failure::Semantic(Finding::BlobDigest))
        ));
        let early = Declaration::frame(item(&early), None).unwrap();
        let inline =
            Declaration::frame(item(&inline), Some(Inline::new(Cow::Borrowed(content)))).unwrap();
        let different = Declaration::frame(item(&different), None).unwrap();
        let mut key = Vec::new();
        purrdf_lex::cbor::write_canonical_wide(&Value::Bytes(digest.to_vec()), &mut key).unwrap();
        let same_snapshot =
            Declaration::snapshot(item(&key), Inline::new(Cow::Borrowed(content))).unwrap();
        let mut digests = HeldDigests::default();
        for source in [&early, &inline, &different, &same_snapshot] {
            source.hold(&mut digests).unwrap();
        }
        let mut fold = Blobs::default();
        assert_eq!(fold.observe(early, &digests).unwrap(), 0);
        assert_eq!(fold.observe(inline, &digests).unwrap(), 0);
        assert_eq!(fold.observe(different, &digests).unwrap(), 1);
        assert_eq!(fold.observe(same_snapshot, &digests).unwrap(), 0);
        let mapped = fold.finish().unwrap();
        assert_eq!(mapped[0].digest, DigestField::Bytes(digest));
        assert_eq!(
            mapped[0].held,
            Some((ValueName::of(content), Cow::Borrowed(content)))
        );
        assert_eq!(mapped[0].representation.as_deref(), Some("full"));
        assert_eq!(mapped[0].media_type.as_deref(), Some(""));
        assert_eq!(
            mapped[0].other,
            Some(Value::Map(vec![(1_u64.into(), 3_u64.into())]))
        );
        assert!(matches!(&mapped[1].digest, DigestField::Text(text) if text == &wrong_spelling));
        assert!(mapped[1].held.is_none());
        let mut rdf = crate::v2::RdfFold::default();
        let mut vocabulary = super::super::values::Vocabulary::new(&mut rdf).unwrap();
        let declaration = vocabulary.blob(&mapped[0]).unwrap().unwrap();
        let external = vocabulary.blob(&mapped[1]).unwrap().unwrap();
        assert_ne!(declaration, external);
        assert!(rdf.terms().any(|term| matches!(term,
            crate::v2::Term::Typed { lexical, .. } if lexical == &wrong_spelling
        )));
    }
}
