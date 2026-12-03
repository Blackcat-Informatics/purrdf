// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Segment-local terms under the conversion reading.

use std::collections::TryReserveError;
use std::fmt;

use purrdf_events::TextDirection;
use purrdf_lex::cbor::{DecodeError, StructuralItem, head};

use crate::model::TermKind;
use crate::reader_rows::TermIdBase;
use crate::v2::LiteralDirection;

/// A term occurrence keeps its source item and in-item position for mapping
/// ignored fields and identifying otherwise indistinguishable anonymous nodes.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) offset: u64,
    pub(super) position: usize,
    pub(super) term: SourceTerm,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Blank {
    Named(Vec<u8>),
    Anonymous(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SourceTerm {
    Iri(String),
    Literal {
        lexical: String,
        datatype: Option<usize>,
        language: Option<String>,
        direction: Option<LiteralDirection>,
    },
    Blank {
        scope: u64,
        label: Blank,
    },
    Triple([usize; 3]),
}

impl SourceTerm {
    pub(super) const fn is_resource(&self) -> bool {
        matches!(self, Self::Iri(_) | Self::Blank { .. })
    }
}

/// Semantic evidence ordered by the conversion rules within an item.
/// Selection against other item findings is the procedure's responsibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Finding {
    Reference,
    BlobDigest,
    Payload,
    Shape,
    Position,
    RowShape,
    FrameShape,
}

#[derive(Debug)]
pub(super) enum Failure {
    Decode(DecodeError),
    Allocation(TryReserveError),
    Semantic(Finding),
    Write(std::io::Error),
}

/// Keep the earliest semantic finding across independent fields of an item.
pub(super) fn keep<T>(
    issue: &mut Option<Finding>,
    result: Result<T, Failure>,
) -> Result<Option<T>, Failure> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Failure::Semantic(next)) => {
            *issue = Some(issue.map_or(next, |first| first.min(next)));
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

purrdf_lex::variant_from!(Failure {
    Decode(DecodeError),
    Allocation(TryReserveError),
    Semantic(Finding),
    Write(std::io::Error),
});

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(cause) => cause.fmt(f),
            Self::Allocation(cause) => cause.fmt(f),
            Self::Write(cause) => cause.fmt(f),
            Self::Semantic(Finding::Reference) => {
                f.write_str("a source term refers to an unavailable term")
            }
            Self::Semantic(Finding::BlobDigest) => {
                f.write_str("a source blob digest does not name its bytes")
            }
            Self::Semantic(Finding::Payload) => {
                f.write_str("a source RDF payload has an unreadable shape")
            }
            Self::Semantic(Finding::Shape) => {
                f.write_str("a source term has an unrepresentable value")
            }
            Self::Semantic(Finding::Position) => {
                f.write_str("a quoted source triple has an unrepresentable position")
            }
            Self::Semantic(Finding::RowShape) => {
                f.write_str("a source row has an unrepresentable shape")
            }
            Self::Semantic(Finding::FrameShape) => {
                f.write_str("a source frame carries unrepresentable fields")
            }
        }
    }
}

purrdf_hash::error_sources!(Failure, Decode, Allocation, Write);

#[derive(Default)]
pub(super) struct SourceTerms {
    entries: Vec<Entry>,
}

#[derive(Default)]
pub(super) struct PendingTerms {
    entries: Vec<Option<Entry>>,
    pub(super) finding: Option<Finding>,
}

#[derive(Clone, Copy)]
pub(super) struct TermView<'a> {
    terms: &'a SourceTerms,
    pending: &'a [Option<Entry>],
}

impl<'a> From<&'a SourceTerms> for TermView<'a> {
    fn from(terms: &'a SourceTerms) -> Self {
        Self {
            terms,
            pending: &[],
        }
    }
}

impl<'a> TermView<'a> {
    pub(super) fn len(self) -> usize {
        self.terms.entries.len() + self.pending.len()
    }

    pub(super) fn get(self, id: usize) -> Option<&'a SourceTerm> {
        self.terms.get(id).or_else(|| {
            id.checked_sub(self.terms.entries.len())
                .and_then(|n| self.pending.get(n))
                .and_then(Option::as_ref)
                .map(|entry| &entry.term)
        })
    }
}

impl PendingTerms {
    pub(super) fn view<'a>(&'a self, terms: &'a SourceTerms) -> TermView<'a> {
        TermView {
            terms,
            pending: &self.entries,
        }
    }
}

impl SourceTerms {
    // Read all occurrences before deciding the semantic finding. An invalid
    // term early in an item does not hide a later invalid reference in it.
    pub(super) fn append<'a>(
        &mut self,
        terms: impl Iterator<Item = Result<StructuralItem<'a>, DecodeError>>,
        offset: u64,
        scope: u64,
        snapshot: bool,
    ) -> Result<(), Failure> {
        let pending = self.scan(terms, offset, scope, snapshot)?;
        self.accept(pending)
    }

    pub(super) fn scan<'a>(
        &self,
        terms: impl Iterator<Item = Result<StructuralItem<'a>, DecodeError>>,
        offset: u64,
        scope: u64,
        snapshot: bool,
    ) -> Result<PendingTerms, Failure> {
        let before = self.entries.len();
        let base = TermIdBase(if snapshot { before } else { 0 });
        let mut pending = PendingTerms::default();
        for (position, raw) in terms.enumerate() {
            let view = pending.view(self);
            let id = view.len();
            let prior = |id| view.get(id);
            let term = match read_term(raw?, id, base, scope, prior) {
                Ok(term) => Some(Entry {
                    offset,
                    position,
                    term,
                }),
                Err(Failure::Semantic(issue)) => {
                    pending.finding = Some(pending.finding.map_or(issue, |first| first.min(issue)));
                    None
                }
                Err(error) => return Err(error),
            };
            pending.entries.try_reserve(1)?;
            pending.entries.push(term);
        }
        Ok(pending)
    }

    pub(super) fn accept(&mut self, pending: PendingTerms) -> Result<(), Failure> {
        if let Some(issue) = pending.finding {
            return Err(issue.into());
        }
        self.entries.try_reserve(pending.entries.len())?;
        self.entries.extend(pending.entries.into_iter().flatten());
        Ok(())
    }

    pub(super) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub(super) fn get(&self, id: usize) -> Option<&SourceTerm> {
        self.entries.get(id).map(|entry| &entry.term)
    }
}

pub(super) fn number(item: StructuralItem<'_>) -> Result<Option<i128>, DecodeError> {
    if item.major() > head::NEGATIVE {
        return Ok(None);
    }
    item.decode()
        .map(|value| value.as_integer().map(i128::from))
}

fn reference(item: StructuralItem<'_>, base: TermIdBase, before: usize) -> Result<usize, Failure> {
    let raw = number(item)?.ok_or(Finding::Shape)?;
    prior_id(raw, base, before).ok_or_else(|| Finding::Reference.into())
}

pub(super) fn prior_id(raw: i128, base: TermIdBase, before: usize) -> Option<usize> {
    base.integer_value(Some(raw))
        .ok()
        .flatten()
        .and_then(|id| usize::try_from(id).ok())
        .filter(|&id| id < before)
}

fn text(item: Option<StructuralItem<'_>>) -> Result<Option<String>, Failure> {
    let Some(item) = item else { return Ok(None) };
    let chunks = item.text_chunks().ok_or(Finding::Shape)?;
    let mut value = String::new();
    value.try_reserve_exact(chunks.byte_len())?;
    for piece in chunks {
        value.push_str(str::from_utf8(piece).map_err(|_| Finding::Shape)?);
    }
    Ok(Some(value))
}

fn blank(item: Option<StructuralItem<'_>>, id: usize) -> Result<Blank, Failure> {
    let Some(item) = item else {
        return Ok(Blank::Anonymous(id));
    };
    let chunks = item.text_chunks().ok_or(Finding::Shape)?;
    let len = chunks.byte_len();
    if len == 0 {
        return Ok(Blank::Anonymous(id));
    }
    let mut label = Vec::new();
    label.try_reserve_exact(len)?;
    label.extend(chunks.flatten().copied());
    Ok(Blank::Named(label))
}

fn read_term<'a>(
    raw: StructuralItem<'_>,
    id: usize,
    base: TermIdBase,
    scope: u64,
    prior: impl Fn(usize) -> Option<&'a SourceTerm>,
) -> Result<SourceTerm, Failure> {
    let kind = number(raw.get("k")?.ok_or(Finding::Shape)?)?;
    if !matches!(kind, Some(0..=3)) {
        return Err(Finding::Shape.into());
    }
    Ok(match TermKind::from_wire(kind) {
        TermKind::Iri => SourceTerm::Iri(text(raw.get("v")?)?.ok_or(Finding::Shape)?),
        TermKind::Bnode => SourceTerm::Blank {
            scope,
            label: blank(raw.get("v")?, id)?,
        },
        TermKind::Literal => {
            let datatype = raw
                .get("dt")?
                .map(|dt| reference(dt, base, id))
                .transpose()?;
            let lexical = text(raw.get("v")?)?.ok_or(Finding::Shape)?;
            let language = text(raw.get("l")?)?;
            let direction = match text(raw.get("dir")?)? {
                None => None,
                Some(_) if language.is_none() => return Err(Finding::Shape.into()),
                Some(token) => match TextDirection::from_str_token(&token) {
                    Some(TextDirection::Ltr) => Some(LiteralDirection::LeftToRight),
                    Some(TextDirection::Rtl) => Some(LiteralDirection::RightToLeft),
                    None => return Err(Finding::Shape.into()),
                },
            };
            if let Some(datatype) = datatype {
                let Some(SourceTerm::Iri(iri)) = prior(datatype) else {
                    return Err(Finding::Shape.into());
                };
                if language.is_some()
                    && iri != purrdf_iri::vocab::language_datatype_iri(direction.is_some())
                {
                    return Err(Finding::Shape.into());
                }
            }
            SourceTerm::Literal {
                lexical,
                datatype,
                language,
                direction,
            }
        }
        TermKind::Triple => {
            let nodes = raw
                .get("tt")?
                .and_then(StructuralItem::array)
                .ok_or(Finding::Shape)?;
            let mut triple = [0; 3];
            let mut slots = triple.iter_mut();
            let mut malformed = false;
            for node in nodes {
                let slot = slots.next();
                match reference(node?, base, id) {
                    Ok(id) => {
                        if let Some(slot) = slot {
                            *slot = id;
                        } else {
                            malformed = true;
                        }
                    }
                    Err(Failure::Semantic(Finding::Shape)) => malformed = true,
                    Err(error) => return Err(error),
                }
            }
            if malformed || slots.next().is_some() {
                return Err(Finding::Shape.into());
            }
            if !prior(triple[0]).is_some_and(SourceTerm::is_resource)
                || !matches!(prior(triple[1]), Some(SourceTerm::Iri(_)))
            {
                return Err(Finding::Position.into());
            }
            SourceTerm::Triple(triple)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::conversion::SOURCE_LIMITS;
    use purrdf_lex::cbor::{self, Value};

    impl SourceTerms {
        fn append_bytes(
            &mut self,
            bytes: &[u8],
            offset: u64,
            scope: u64,
            snapshot: bool,
        ) -> Result<(), Failure> {
            self.append(
                StructuralItem::parse(bytes, SOURCE_LIMITS)?
                    .array()
                    .unwrap(),
                offset,
                scope,
                snapshot,
            )
        }
    }

    #[test]
    fn snapshot_shifts_local_components_but_keeps_its_own_blank_scope() {
        let mut terms = SourceTerms::default();
        let blank_and_iri = b"\x82\xa2\x61k\x02\x61v\x61\xff\xa2\x61k\x00\x61v\x61p";
        terms.append_bytes(blank_and_iri, 12, 0, false).unwrap();
        let snapshot = b"\x83\xa2\x61k\x02\x61v\x61\xff\xa2\x61k\x00\x61v\x61p\xa2\x61k\x03\x62tt\x83\x00\x01\x00";
        terms.append_bytes(snapshot, 40, 40, true).unwrap();
        let after = b"\x81\xa2\x61k\x03\x62tt\x83\x00\x01\x02";
        terms.append_bytes(after, 80, 0, false).unwrap();
        assert_eq!(
            terms.get(0),
            Some(&SourceTerm::Blank {
                scope: 0,
                label: Blank::Named(vec![0xff])
            })
        );
        assert_eq!(
            terms.get(2),
            Some(&SourceTerm::Blank {
                scope: 40,
                label: Blank::Named(vec![0xff])
            })
        );
        assert_eq!(terms.get(4), Some(&SourceTerm::Triple([2, 3, 2])));
        assert_eq!(terms.get(5), Some(&SourceTerm::Triple([0, 1, 2])));
        assert_eq!(
            (terms.entries()[4].offset, terms.entries()[4].position),
            (40, 2)
        );
    }

    #[test]
    fn conversion_literal_validates_explicit_datatype_without_normalizing_text() {
        let string = |value: &str| Value::Text(value.into());
        let number = |value: u64| Value::Integer(value.into());
        let mut terms = SourceTerms::default();
        let datatype = Value::Map(vec![
            (string("k"), number(0)),
            (string("v"), string(purrdf_iri::vocab::rdf::LANG_STRING)),
        ]);
        let literal = |id| {
            Value::Map(vec![
                (string("k"), number(1)),
                (string("v"), string("")),
                (string("l"), string("EN-gb")),
                (string("dt"), number(id)),
            ])
        };
        let valid = cbor::encode(&Value::Array(vec![datatype, literal(0)]));
        terms.append_bytes(&valid, 0, 0, false).unwrap();
        assert_eq!(
            terms.get(1),
            Some(&SourceTerm::Literal {
                lexical: String::new(),
                datatype: Some(0),
                language: Some("EN-gb".into()),
                direction: None,
            })
        );
        let invalid = cbor::encode(&Value::Array(vec![literal(1)]));
        assert!(matches!(
            terms.append_bytes(&invalid, 30, 0, false),
            Err(Failure::Semantic(Finding::Shape))
        ));
        assert_eq!(terms.entries().len(), 2);
    }

    #[test]
    fn later_reference_finding_precedes_an_earlier_shape_finding_in_the_item() {
        let mut terms = SourceTerms::default();
        // Null is not an absent blank label. A later term's invalid
        // datatype id has the earlier rule within the same item.
        let both = b"\x82\xa2\x61k\x02\x61v\xf6\xa3\x61k\x01\x61v\x60\x62dt\x02";
        assert!(matches!(
            terms.append_bytes(both, 20, 0, false),
            Err(Failure::Semantic(Finding::Reference))
        ));
        assert_eq!(terms.entries(), []);
        let adjacent = b"\x82\xa2\x61k\x02\x61v\x60\xa1\x61k\x02";
        terms.append_bytes(adjacent, 20, 0, false).unwrap();
        assert_eq!(
            terms.get(0),
            Some(&SourceTerm::Blank {
                scope: 0,
                label: Blank::Anonymous(0)
            })
        );
        assert_eq!(
            terms.get(1),
            Some(&SourceTerm::Blank {
                scope: 0,
                label: Blank::Anonymous(1)
            })
        );
    }
}
