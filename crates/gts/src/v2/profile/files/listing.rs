// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Ordered delivery of the file vocabulary without projecting onto a host filesystem.

use std::io;

use crate::v2::profile::PropertyValues as _;
use crate::v2::{OrderedContent, RdfGraph, TermId, fields::push};

use super::{Facts, FilePermission, Property, Subject};

/// One visible file-tree entry with a valid path.
///
/// Term handles refer to the same fold as the ordered content used to list it.
#[derive(Debug)]
#[non_exhaustive]
pub struct FilesEntry<'graph> {
    /// Entry term, also used to break ties between equal paths.
    pub term: TermId,
    /// One uninterpreted byte string per level. Empty denotes the root path.
    pub path: Vec<&'graph [u8]>,
    /// Classification when the kind is unique and valid for this path.
    pub kind: Option<super::Kind>,
    /// Recognized permissions, in profile order.
    pub permissions: Vec<FilePermission>,
    /// Attribute record terms in name order, with term place breaking ties.
    pub extended_attributes: Vec<TermId>,
    /// Archive record terms in key order, with term place breaking ties.
    pub archive_records: Vec<TermId>,
}

pub(in crate::v2) fn entries<'graph>(
    graph: &'graph RdfGraph<'_>,
    order: &OrderedContent<'graph, '_>,
) -> io::Result<Vec<FilesEntry<'graph>>> {
    let facts = Facts::read(graph).map_err(io::Error::other)?;
    let mut components = Vec::new();
    let mut ordered = Vec::new();
    for (&term, subject) in &facts.subjects {
        if !subject.entry
            || facts
                .path(subject, &mut components)
                .map_err(io::Error::other)?
                .is_some()
        {
            continue;
        }
        let mut path = Vec::new();
        path.try_reserve_exact(components.len())
            .map_err(io::Error::other)?;
        for &id in &components {
            let bytes = facts.octets(id).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "GTS Files path lost its octets value",
                )
            })?;
            path.push(bytes);
        }
        let place = term_place(order, term)?;
        let entry = FilesEntry {
            term,
            path,
            kind: subject.kind,
            permissions: permissions(&facts, subject)?,
            extended_attributes: records(&facts, subject, order, RecordKind::Attribute)?,
            archive_records: records(&facts, subject, order, RecordKind::Archive)?,
        };
        push(&mut ordered, (place, entry)).map_err(io::Error::other)?;
    }
    ordered.sort_unstable_by(|(left_place, left), (right_place, right)| {
        left.path
            .cmp(&right.path)
            .then_with(|| left_place.cmp(right_place))
    });
    collect_sorted(ordered, |(_, entry)| entry)
}

fn permissions(facts: &Facts<'_>, entry: &Subject) -> io::Result<Vec<FilePermission>> {
    let mut permissions = Vec::new();
    for term in entry.properties.objects(Property::Permission) {
        if let Some(permission) = facts.local_iri(term).and_then(FilePermission::from_iri) {
            push(&mut permissions, permission).map_err(io::Error::other)?;
        }
    }
    permissions.sort_unstable();
    Ok(permissions)
}

#[derive(Clone, Copy)]
enum RecordKind {
    Attribute,
    Archive,
}

fn records(
    facts: &Facts<'_>,
    entry: &Subject,
    order: &OrderedContent<'_, '_>,
    kind: RecordKind,
) -> io::Result<Vec<TermId>> {
    let property = match kind {
        RecordKind::Attribute => Property::ExtendedAttribute,
        RecordKind::Archive => Property::ArchiveRecord,
    };
    let mut ordered = Vec::new();
    for term in entry.properties.objects(property) {
        let Some(record) = facts.subjects.get(&term) else {
            continue;
        };
        let key = match kind {
            RecordKind::Attribute if record.is_attribute_record() => record
                .properties
                .objects(Property::AttributeName)
                .filter_map(|id| facts.octets(id))
                .min(),
            RecordKind::Archive if record.is_archive_record() => record
                .properties
                .objects(Property::RecordKey)
                .filter_map(|id| facts.text(id).map(str::as_bytes))
                .min(),
            _ => continue,
        };
        push(&mut ordered, (key, term_place(order, term)?, term)).map_err(io::Error::other)?;
    }
    ordered.sort_unstable_by(|left, right| (left.0, left.1).cmp(&(right.0, right.1)));
    collect_sorted(ordered, |(_, _, term)| term)
}

fn term_place(order: &OrderedContent<'_, '_>, term: TermId) -> io::Result<u64> {
    order.term_place(term).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "GTS Files listing term has no place in the originating dictionary",
        )
    })
}

fn collect_sorted<T, U>(ordered: Vec<T>, take: impl FnMut(T) -> U) -> io::Result<Vec<U>> {
    let mut result = Vec::new();
    result
        .try_reserve_exact(ordered.len())
        .map_err(io::Error::other)?;
    result.extend(ordered.into_iter().map(take));
    Ok(result)
}
