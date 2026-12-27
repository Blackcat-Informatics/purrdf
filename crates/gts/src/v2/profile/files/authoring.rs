// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Authoring verdicts over the real prior and candidate file folds.

use std::{fmt, io};

use purrdf_iri::vocab::rdf;

use crate::FastMap;
use crate::v2::profile::PropertyValues as _;
use crate::v2::{
    DIGEST_LENGTH, Line, RdfFold, RdfGraph, Referent, ResolvedLeaf, ResolvedReferent,
    SegmentWriteError, Term, TermId,
};

use super::{Facts, FilesCheck, Kind, Property, Subject};

/// A file-tree archive does not satisfy the authoring contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FilesWriteProblem {
    /// A numbered check failed on the visible fold.
    Profile {
        /// Failed check.
        check: FilesCheck,
        /// Number of subjects that failed.
        count: u64,
    },
    /// A visible file binding names a missing or hidden blob.
    MissingBlob([u8; DIGEST_LENGTH]),
    /// A former entry disappeared without a term suppression.
    EntryNotHidden(TermId),
    /// A removed entry's record still lacks a term suppression.
    RecordNotHidden(TermId),
    /// An entry was changed in place without replacing its term.
    ChangedEntry(TermId),
    /// An entry authored in the suffix is not visible in the candidate.
    HiddenAuthoredEntry(TermId),
}

impl fmt::Display for FilesWriteProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Profile { check, count } => {
                write!(
                    formatter,
                    "Files check {} failed for {count} subjects",
                    check.label()
                )
            }
            Self::MissingBlob(digest) => write!(
                formatter,
                "Files content binding names unavailable blob {}",
                purrdf_hash::hex::Lower(&digest)
            ),
            Self::EntryNotHidden(term) => write!(
                formatter,
                "removed Files entry {term:?} needs a term suppression"
            ),
            Self::RecordNotHidden(term) => write!(
                formatter,
                "record {term:?} of a removed Files entry needs a term suppression"
            ),
            Self::ChangedEntry(term) => write!(
                formatter,
                "changed Files entry {term:?} needs a replacement term"
            ),
            Self::HiddenAuthoredEntry(term) => write!(
                formatter,
                "authored Files entry {term:?} is not visible after append"
            ),
        }
    }
}

impl std::error::Error for FilesWriteProblem {}

impl thin_rust_error::StructuredError for FilesWriteProblem {
    thin_rust_error::error_visit! {
        Profile { check, count } => "gts-files-profile" {
            "check" => Unsigned(*check as u128),
            "count" => Unsigned(u128::from(*count)),
        },
        MissingBlob(digest) => "gts-files-missing-blob" { "digest" => Bytes(digest) },
        EntryNotHidden(term) => "gts-files-entry-not-hidden" { "term" => Unsigned(term.index() as u128) },
        RecordNotHidden(term) => "gts-files-record-not-hidden" { "term" => Unsigned(term.index() as u128) },
        ChangedEntry(term) => "gts-files-changed-entry" { "term" => Unsigned(term.index() as u128) },
        HiddenAuthoredEntry(term) => "gts-files-hidden-authored-entry" { "term" => Unsigned(term.index() as u128) },
    }
}

impl From<FilesWriteProblem> for SegmentWriteError {
    fn from(problem: FilesWriteProblem) -> Self {
        Self::Files(problem)
    }
}

pub(super) fn checked<'graph>(
    graph: &'graph RdfGraph<'_>,
) -> Result<Facts<'graph>, SegmentWriteError> {
    let facts = Facts::read(graph).map_err(io::Error::other)?;
    let counts = facts.checks().map_err(io::Error::other)?;
    if let Some((check, count)) = FilesCheck::ALL
        .into_iter()
        .zip(counts)
        .find(|&(_, count)| count != 0)
    {
        return Err(FilesWriteProblem::Profile {
            check,
            count: count as u64,
        }
        .into());
    }
    for (id, binding) in entry_bindings(graph, &facts) {
        if let Referent::Blob(digest) = binding
            && facts.subjects[&id].kind == Some(Kind::RegularFile)
            && (graph.references.visible.hides_blob(&digest)
                || !matches!(
                    graph.references.referents.get(&binding),
                    Some(ResolvedReferent::Blob(_))
                ))
        {
            return Err(FilesWriteProblem::MissingBlob(digest).into());
        }
    }
    Ok(facts)
}

pub(in crate::v2) fn validate(graph: &RdfGraph<'_>) -> Result<(), SegmentWriteError> {
    checked(graph).map(|_| ())
}

pub(in crate::v2) fn validate_append(
    previous: Option<&RdfGraph<'_>>,
    verdict: &RdfGraph<'_>,
    authored: &RdfFold,
    authored_term: impl Fn(TermId, &Term<'static>) -> Option<TermId>,
) -> Result<(), SegmentWriteError> {
    let after = checked(verdict)?;
    for line in authored.lines() {
        if let Line::Quad([subject, predicate, object], None) = line
            && super::iri(authored, predicate) == Some(rdf::TYPE)
            && super::entry_type(authored, subject, object)
            && !authored
                .term(subject)
                .and_then(|term| authored_term(subject, term))
                .and_then(|term| after.subjects.get(&term))
                .is_some_and(|subject| subject.entry)
        {
            return Err(FilesWriteProblem::HiddenAuthoredEntry(subject).into());
        }
    }
    let Some(previous) = previous else {
        return Ok(());
    };
    let before = checked(previous)?;
    Delta::new(previous, verdict, before, after)?.validate(verdict)
}

fn entry_bindings<'a>(
    graph: &'a RdfGraph<'_>,
    facts: &'a Facts<'_>,
) -> impl Iterator<Item = (TermId, Referent)> + 'a {
    graph
        .references
        .bindings
        .iter()
        .enumerate()
        .filter_map(|(index, binding)| {
            let ResolvedLeaf::Named(id) = binding.term else {
                return None;
            };
            (!graph.references.visible.hides_binding(index)
                && facts.subjects.get(&id).is_some_and(|subject| subject.entry))
            .then_some((id, binding.referent))
        })
}

pub(super) fn bindings(
    graph: &RdfGraph<'_>,
    facts: &Facts<'_>,
) -> Result<FastMap<TermId, Referent>, SegmentWriteError> {
    let mut entries = FastMap::default();
    for (id, referent) in entry_bindings(graph, facts) {
        entries.try_reserve(1).map_err(io::Error::other)?;
        entries.insert(id, referent);
    }
    Ok(entries)
}

struct Delta<'graph> {
    before: Facts<'graph>,
    after: Facts<'graph>,
    old_bindings: FastMap<TermId, Referent>,
    new_bindings: FastMap<TermId, Referent>,
}

impl<'graph> Delta<'graph> {
    fn new(
        previous: &RdfGraph<'_>,
        verdict: &RdfGraph<'_>,
        before: Facts<'graph>,
        after: Facts<'graph>,
    ) -> Result<Self, SegmentWriteError> {
        Ok(Self {
            old_bindings: bindings(previous, &before)?,
            new_bindings: bindings(verdict, &after)?,
            before,
            after,
        })
    }

    fn validate(&self, verdict: &RdfGraph<'_>) -> Result<(), SegmentWriteError> {
        let visible = &verdict.references.visible;
        let hidden = |term| visible.hides_term(term);
        let mut old_path = Vec::new();
        let mut new_path = Vec::new();
        // These are two readings of the identical prefix. RDF terms needed
        // by the old lines are interned before any appended definition is
        // visited. Their handles, and the order of surviving prefix lines,
        // are unchanged; suffix statements are added after the prefix.
        for (&term, old) in &self.before.subjects {
            if !old.entry {
                continue;
            }
            let Some(new) = self
                .after
                .subjects
                .get(&term)
                .filter(|subject| subject.entry)
            else {
                if !hidden(term) {
                    return Err(FilesWriteProblem::EntryNotHidden(term).into());
                }
                for record in old
                    .properties
                    .objects(Property::ExtendedAttribute)
                    .chain(old.properties.objects(Property::ArchiveRecord))
                {
                    if !hidden(record) {
                        return Err(FilesWriteProblem::RecordNotHidden(record).into());
                    }
                }
                continue;
            };
            let rewrite = old.kind == Some(Kind::HardLink)
                && old.properties.one(Property::HardLinkOf).is_some_and(hidden);
            if !same_properties(old, new, |property| {
                !rewrite || property != Property::HardLinkOf
            }) || self.old_bindings.get(&term) != self.new_bindings.get(&term)
                || !self.same_path(old, new, &mut old_path, &mut new_path)?
                || !self.same_records(old, Property::ExtendedAttribute)
                || !self.same_records(old, Property::ArchiveRecord)
            {
                return Err(FilesWriteProblem::ChangedEntry(term).into());
            }
        }
        Ok(())
    }

    fn same_path(
        &self,
        old: &Subject,
        new: &Subject,
        old_path: &mut Vec<TermId>,
        new_path: &mut Vec<TermId>,
    ) -> Result<bool, SegmentWriteError> {
        let old_fault = self.before.path(old, old_path).map_err(io::Error::other)?;
        let new_fault = self.after.path(new, new_path).map_err(io::Error::other)?;
        Ok(old_fault.is_none() && new_fault.is_none() && old_path == new_path)
    }

    fn same_records(&self, old: &Subject, property: Property) -> bool {
        old.properties.objects(property).all(|term| {
            let old = &self.before.subjects[&term];
            let new = &self.after.subjects[&term];
            same_properties(old, new, |field| match property {
                Property::ExtendedAttribute => {
                    matches!(field, Property::AttributeName | Property::AttributeValue)
                }
                _ => matches!(field, Property::RecordKey | Property::RecordValue),
            })
        })
    }
}

fn same_properties(old: &Subject, new: &Subject, selected: impl Fn(Property) -> bool) -> bool {
    old.properties
        .iter()
        .filter(|&&(property, _)| selected(property))
        .eq(new
            .properties
            .iter()
            .filter(|&&(property, _)| selected(property)))
}
