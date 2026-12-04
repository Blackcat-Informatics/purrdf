// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source suppression directives before file-wide target resolution.

use purrdf_lex::cbor::{StructuralItem, Value};

use super::{
    blobs::{Digest, DigestField, HeldDigests},
    fields::{extensions, text},
    metadata::carried,
    rows::{self, Kind, Row},
    terms::{Failure, Finding, TermView, keep, number, prior_id},
};
use crate::{
    FastMap, FastSet,
    reader_rows::TermIdBase,
    v2::{FoldError, Line, Suppression, TermId, ValueName},
};

pub(super) type Entry = Suppression<TermId>;

#[derive(Clone, Copy)]
pub(super) struct BlobEntries {
    pub(super) held: Option<ValueName>,
    pub(super) node: Option<TermId>,
}

impl BlobEntries {
    pub(super) fn entries(self) -> impl Iterator<Item = Entry> {
        self.held
            .map(|name| Entry::Blob(name.digest))
            .into_iter()
            .chain(self.node.map(Entry::Term))
    }
}

/// The file-wide targets of a directive. Frames with identical IDs can
/// contribute different RDF rows when their local terms have different scope.
#[derive(Default)]
pub(super) struct Targets<'a> {
    frames: FastMap<Digest, Vec<Entry>>,
    blobs: FastMap<Digest, BlobEntries>,
    external_text: FastMap<&'a str, BlobEntries>,
}

impl<'a> Targets<'a> {
    pub(super) fn frame(
        &mut self,
        id: Digest,
        entries: impl IntoIterator<Item = Entry>,
    ) -> Result<(), FoldError> {
        self.frames.try_reserve(1)?;
        let frame = self.frames.entry(id).or_default();
        for entry in entries {
            frame.try_reserve(1)?;
            frame.push(entry);
        }
        Ok(())
    }

    pub(super) fn blob(
        &mut self,
        digest: &'a DigestField,
        entries: BlobEntries,
    ) -> Result<(), FoldError> {
        match digest {
            DigestField::Bytes(digest) => {
                self.blobs.try_reserve(1)?;
                self.blobs.insert(*digest, entries);
            }
            DigestField::Text(text) => {
                self.external_text.try_reserve(1)?;
                self.external_text.insert(text.as_str(), entries);
            }
        }
        Ok(())
    }

    pub(super) fn append(
        &mut self,
        selection: &Selection,
        terms: &[TermId],
        digests: &HeldDigests,
        output: &mut FastSet<Entry>,
    ) -> Result<(), super::map_rdf::Failure> {
        let named = |id| super::map_rdf::mapped(terms, id);
        let direct = match selection {
            Selection::Term(id) => Entry::Term(named(*id)?),
            Selection::Reifier(id) => Entry::Reifier(named(*id)?),
            Selection::Quad([s, p, o], graph) => Entry::Quad(
                [named(*s)?, named(*p)?, named(*o)?],
                graph.map(named).transpose()?,
            ),
            Selection::Frame(field) => {
                if let Some(entries) = digests.bytes(field).and_then(|id| self.frames.remove(id)) {
                    output.try_reserve(entries.len()).map_err(FoldError::from)?;
                    output.extend(entries);
                }
                return Ok(());
            }
            Selection::Blob(field) => {
                let entries = if let Some(digest) = digests.bytes(field) {
                    self.blobs.get(digest)
                } else if let DigestField::Text(text) = field {
                    self.external_text.get(text.as_str())
                } else {
                    None
                };
                if let Some(entries) = entries {
                    output.try_reserve(2).map_err(FoldError::from)?;
                    output.extend(entries.entries());
                }
                return Ok(());
            }
        };
        output.try_reserve(1).map_err(FoldError::from)?;
        output.insert(direct);
        Ok(())
    }
}

pub(super) fn row_entry(line: Line) -> Option<Entry> {
    Some(match line {
        Line::Quad(terms, graph) => Entry::Quad(terms, graph),
        Line::Annotation(terms, _, graph) => Entry::Annotation(terms, graph),
        Line::ReifierBinding(terms, graph) => Entry::ReifierBinding(terms, graph),
        Line::EmptyGraph(_) => return None,
    })
}

pub(super) struct Directive {
    pub(super) ordinal: u64,
    pub(super) reason: Option<String>,
    pub(super) author: Option<usize>,
    pub(super) extension: Option<Value>,
    pub(super) targets: Vec<Target>,
}

pub(super) struct Target {
    pub(super) selection: Selection,
    pub(super) extension: Option<Value>,
}

pub(super) enum Selection {
    Term(usize),
    Quad([usize; 3], Option<usize>),
    Reifier(usize),
    Frame(DigestField),
    Blob(DigestField),
}

impl Directive {
    pub(super) fn read(
        item: StructuralItem<'_>,
        ordinal: u64,
        terms: TermView<'_>,
    ) -> Result<Self, Failure> {
        let mut finding = None;
        let targets = item
            .get("targets")?
            .and_then(StructuralItem::array)
            .ok_or_else(|| Failure::from(Finding::FrameShape));
        let mut result = Vec::new();
        if let Some(targets) = keep(&mut finding, targets)? {
            for target in targets {
                if let Some(target) = keep(&mut finding, Target::read(target?, terms))? {
                    result.try_reserve(1)?;
                    result.push(target);
                }
            }
        }
        let reason = keep(&mut finding, item.get("reason")?.map(text).transpose())?.flatten();
        let author = keep(
            &mut finding,
            item.get("by")?
                .map(|item| source_id(item, terms, Finding::FrameShape))
                .transpose(),
        )?
        .flatten();
        let extension =
            keep(&mut finding, extensions(item, &["targets", "reason", "by"]))?.flatten();
        if let Some(finding) = finding {
            return Err(finding.into());
        }
        Ok(Self {
            ordinal,
            reason,
            author,
            extension,
            targets: result,
        })
    }

    pub(super) fn has_image(&self) -> bool {
        self.reason.is_some()
            || self.author.is_some()
            || self.extension.is_some()
            || self.targets.iter().any(|target| target.extension.is_some())
    }

    pub(super) fn hold(&self, digests: &mut HeldDigests) -> Result<(), Failure> {
        for target in &self.targets {
            if let Selection::Frame(DigestField::Bytes(digest))
            | Selection::Blob(DigestField::Bytes(digest)) = &target.selection
            {
                digests.hold(*digest)?;
            }
        }
        Ok(())
    }
}

impl Target {
    fn read(item: StructuralItem<'_>, terms: TermView<'_>) -> Result<Self, Failure> {
        let kind = text(item.get("kind")?.ok_or(Finding::FrameShape)?)?;
        let field = match kind.as_str() {
            "term" | "reifier" | "frame" => "id",
            "quad" => "q",
            "blob" => "digest",
            _ => return Err(Finding::FrameShape.into()),
        };
        let selection = item
            .get(field)?
            .ok_or_else(|| Finding::FrameShape.into())
            .and_then(|value| Self::selection(&kind, value, terms));
        let mut finding = None;
        let selection = keep(&mut finding, selection)?;
        let extension = keep(&mut finding, extensions(item, &["kind", field]))?.flatten();
        let selection = selection.ok_or_else(|| finding.unwrap_or(Finding::FrameShape))?;
        if let Some(finding) = finding {
            return Err(finding.into());
        }
        Ok(Self {
            selection,
            extension,
        })
    }

    fn selection(
        kind: &str,
        value: StructuralItem<'_>,
        terms: TermView<'_>,
    ) -> Result<Selection, Failure> {
        let selected = match kind {
            "term" => Selection::Term(source_id(value, terms, Finding::Reference)?),
            "reifier" => Selection::Reifier(source_id(value, terms, Finding::Reference)?),
            "frame" | "blob" => {
                if !matches!(
                    value.major(),
                    purrdf_lex::cbor::head::BYTES | purrdf_lex::cbor::head::TEXT
                ) {
                    return Err(Finding::FrameShape.into());
                }
                let digest = DigestField::from_value(carried(value)?)?;
                if kind == "frame" {
                    Selection::Frame(digest)
                } else {
                    Selection::Blob(digest)
                }
            }
            "quad" => match rows::read_row(value, Kind::Quad, terms, TermIdBase(0)) {
                Ok(Row::Quad { terms, graph }) => Selection::Quad(terms, graph),
                Ok(Row::Reifies { .. } | Row::Annotation { .. }) => {
                    unreachable!("quad row kind produces only a quad")
                }
                Err(Failure::Semantic(Finding::RowShape)) => return Err(Finding::FrameShape.into()),
                Err(error) => return Err(error),
            },
            _ => return Err(Finding::FrameShape.into()),
        };
        Ok(selected)
    }
}

fn source_id(
    item: StructuralItem<'_>,
    terms: TermView<'_>,
    missing: Finding,
) -> Result<usize, Failure> {
    let id = number(item)?.ok_or(Finding::FrameShape)?;
    prior_id(id, TermIdBase(0), terms.len()).ok_or_else(|| missing.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::{RdfFold, Term};
    use std::borrow::Cow;

    #[test]
    fn equal_frame_ids_select_all_local_rows_and_blob_targets_keep_declarations() {
        let mut rdf = RdfFold::default();
        let predicate = rdf.intern_term(Term::Iri(Cow::Borrowed("urn:p"))).unwrap();
        let object = rdf.intern_term(Term::Iri(Cow::Borrowed("urn:o"))).unwrap();
        let subject = |rdf: &mut RdfFold, segment| {
            rdf.intern_term(Term::Blank {
                segment,
                label: Cow::Borrowed(b"shared spelling"),
            })
            .unwrap()
        };
        let first = subject(&mut rdf, 1);
        let second = subject(&mut rdf, 2);
        let a = row_entry(Line::Quad([first, predicate, object], None)).unwrap();
        let b = row_entry(Line::Quad([second, predicate, object], None)).unwrap();
        let frame = [4; 32];
        let known = DigestField::Bytes(frame);
        let external = DigestField::Text("external text".into());
        let mut digests = HeldDigests::default();
        digests.hold(frame).unwrap();
        let mut targets = Targets::default();
        targets.frame(frame, [a]).unwrap();
        targets.frame(frame, [b, a]).unwrap();
        let mut selected = FastSet::default();
        targets
            .append(
                &Selection::Frame(DigestField::Bytes(frame)),
                &[],
                &digests,
                &mut selected,
            )
            .unwrap();
        assert_eq!(selected.len(), 2);
        assert!(selected.contains(&a) && selected.contains(&b));

        let held = ValueName::of(b"a blob");
        targets
            .blob(
                &known,
                BlobEntries {
                    held: Some(held),
                    node: Some(first),
                },
            )
            .unwrap();
        targets
            .blob(
                &external,
                BlobEntries {
                    held: None,
                    node: Some(second),
                },
            )
            .unwrap();
        selected.clear();
        targets
            .append(
                &Selection::Blob(DigestField::Bytes(frame)),
                &[],
                &digests,
                &mut selected,
            )
            .unwrap();
        targets
            .append(
                &Selection::Blob(DigestField::Text("external text".into())),
                &[],
                &digests,
                &mut selected,
            )
            .unwrap();
        assert_eq!(selected.len(), 3);
        assert!(selected.contains(&Entry::Blob(held.digest)));
        assert!(selected.contains(&Entry::Term(first)));
        assert!(selected.contains(&Entry::Term(second)));
    }
}
