// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! File-tree checks over visible default-graph statements and bindings.

use std::collections::TryReserveError;

use purrdf_core::collections::{RdfListWalk, SoleObject};
use purrdf_iri::vocab::rdf;

use crate::FastMap;
use crate::v2::profile::PropertyValues as _;
use crate::v2::{
    FileEnd, Line, LiteralValue, Profile, RdfFold, RdfGraph, Referent, ResolvedLeaf, Term, TermId,
    fields::push,
};

use super::{ProfileCheck, ProfileViolation, slot};

pub(in crate::v2) mod authoring;
pub mod extraction;
mod listing;
mod mapping;
pub mod publication;
pub use listing::FilesEntry;
pub(in crate::v2) use listing::entries;

const NS: &str = "https://w3id.org/gts/pf/files#";

macro_rules! checks {
    ($($(#[$doc:meta])* $kind:ident = $code:literal, $label:literal);+ $(;)?) => {
        /// Numbered checks of the file-tree profile.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        #[repr(u8)]
        #[non_exhaustive]
        pub enum FilesCheck { $($(#[$doc])* $kind = $code),+ }

        impl FilesCheck {
            const ALL: [Self; 11] = [$(Self::$kind),+];

            /// The registered label of this check.
            #[must_use]
            pub const fn label(self) -> &'static str {
                match self { $(Self::$kind => $label),+ }
            }
        }
    };
}

checks! {
    /// An entry lacks exactly one well-formed path.
    EntryPath = 1, "files_entry_path";
    /// A well-formed path contains an invalid component.
    Component = 2, "files_component";
    /// More than one entry has the same valid path.
    DuplicatePath = 3, "files_duplicate_path";
    /// A nonempty proper path prefix lacks a directory entry.
    MissingParent = 4, "files_missing_parent";
    /// An entry lacks exactly one valid kind.
    Kind = 5, "files_kind";
    /// File content bindings disagree with the entry kind.
    ContentBinding = 6, "files_content_binding";
    /// A property appears in the wrong number of statements.
    PropertyCardinality = 7, "files_property_cardinality";
    /// A property has an invalid subject or a term repeats as the object of one record predicate.
    PropertyDomain = 8, "files_property_domain";
    /// A property object is outside its declared range.
    Value = 9, "files_value";
    /// A hard link does not name a regular-file entry.
    HardLink = 10, "files_hard_link";
    /// An entry has records of the same kind and name.
    Record = 11, "files_record";
}

pub(super) fn evaluate(
    graph: &RdfGraph<'_>,
    findings: &mut Vec<ProfileViolation>,
) -> Result<(), TryReserveError> {
    let Some(declaration) = graph
        .profile_declarations
        .iter()
        .rev()
        .find(|declaration| declaration.profile == Profile::Files)
    else {
        return Ok(());
    };
    if graph.end == FileEnd::NotRead {
        return Ok(());
    }
    let counts = Facts::read(graph)?.checks()?;
    for (check, count) in FilesCheck::ALL.into_iter().zip(counts) {
        if count != 0 {
            push(
                findings,
                ProfileViolation {
                    segment: declaration.segment,
                    check: ProfileCheck::Files(check),
                    position: None,
                    offset: None,
                    length: None,
                    count: Some(count as u64),
                },
            )?;
        }
    }
    Ok(())
}

/// Classification used by the Files profile to validate an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// Regular file with a content binding.
    RegularFile,
    /// Directory, including the root.
    Directory,
    /// Symbolic link with a link target.
    SymbolicLink,
    /// Hard link to a regular entry.
    HardLink,
    /// Character or block device.
    Device,
    /// FIFO or socket.
    Other,
}

impl Kind {
    fn from_iri(local: &str) -> Option<Self> {
        Some(match local {
            "RegularFile" => Self::RegularFile,
            "Directory" => Self::Directory,
            "SymbolicLink" => Self::SymbolicLink,
            "HardLink" => Self::HardLink,
            "CharacterDevice" | "BlockDevice" => Self::Device,
            "Fifo" | "Socket" => Self::Other,
            _ => return None,
        })
    }
}

/// Permissions in the order defined by the file-tree profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum FilePermission {
    /// Owner may read.
    OwnerRead,
    /// Owner may write.
    OwnerWrite,
    /// Owner may execute.
    OwnerExecute,
    /// Group may read.
    GroupRead,
    /// Group may write.
    GroupWrite,
    /// Group may execute.
    GroupExecute,
    /// Others may read.
    OtherRead,
    /// Others may write.
    OtherWrite,
    /// Others may execute.
    OtherExecute,
    /// Set user identifier.
    SetUserId,
    /// Set group identifier.
    SetGroupId,
    /// Sticky bit.
    Sticky,
}

impl FilePermission {
    fn from_iri(local: &str) -> Option<Self> {
        Some(match local {
            "OwnerRead" => Self::OwnerRead,
            "OwnerWrite" => Self::OwnerWrite,
            "OwnerExecute" => Self::OwnerExecute,
            "GroupRead" => Self::GroupRead,
            "GroupWrite" => Self::GroupWrite,
            "GroupExecute" => Self::GroupExecute,
            "OtherRead" => Self::OtherRead,
            "OtherWrite" => Self::OtherWrite,
            "OtherExecute" => Self::OtherExecute,
            "SetUserId" => Self::SetUserId,
            "SetGroupId" => Self::SetGroupId,
            "Sticky" => Self::Sticky,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
enum Property {
    Path,
    Kind,
    Permission,
    Modified,
    OwnerId,
    GroupId,
    OwnerName,
    GroupName,
    DeviceMajor,
    DeviceMinor,
    LinkTarget,
    HardLinkOf,
    ExtendedAttribute,
    AttributeName,
    AttributeValue,
    ArchiveRecord,
    RecordKey,
    RecordValue,
}

impl Property {
    fn from_iri(local: &str) -> Option<Self> {
        Some(match local {
            "path" => Self::Path,
            "kind" => Self::Kind,
            "permission" => Self::Permission,
            "modified" => Self::Modified,
            "ownerId" => Self::OwnerId,
            "groupId" => Self::GroupId,
            "ownerName" => Self::OwnerName,
            "groupName" => Self::GroupName,
            "deviceMajor" => Self::DeviceMajor,
            "deviceMinor" => Self::DeviceMinor,
            "linkTarget" => Self::LinkTarget,
            "hardLinkOf" => Self::HardLinkOf,
            "extendedAttribute" => Self::ExtendedAttribute,
            "attributeName" => Self::AttributeName,
            "attributeValue" => Self::AttributeValue,
            "archiveRecord" => Self::ArchiveRecord,
            "recordKey" => Self::RecordKey,
            "recordValue" => Self::RecordValue,
            _ => return None,
        })
    }

    const fn single(self) -> bool {
        !matches!(
            self,
            Self::Path
                | Self::Kind
                | Self::Permission
                | Self::ExtendedAttribute
                | Self::ArchiveRecord
        )
    }

    const fn domain(self, subject: &Subject, kind: Option<Kind>) -> bool {
        match self {
            Self::DeviceMajor | Self::DeviceMinor => matches!(kind, Some(Kind::Device)),
            Self::LinkTarget => matches!(kind, Some(Kind::SymbolicLink)),
            Self::HardLinkOf => matches!(kind, Some(Kind::HardLink)),
            Self::AttributeName | Self::AttributeValue => subject.is_attribute_record(),
            Self::RecordKey | Self::RecordValue => subject.is_archive_record(),
            _ => subject.entry,
        }
    }

    fn range(self, facts: &Facts<'_>, id: TermId) -> bool {
        match self {
            Self::Path => facts.nil == Some(id) || facts.is_blank(id),
            Self::Kind => facts.local_iri(id).and_then(Kind::from_iri).is_some(),
            Self::Permission => facts
                .local_iri(id)
                .and_then(FilePermission::from_iri)
                .is_some(),
            Self::Modified => matches!(facts.values.get(&id), Some(LiteralValue::Time(..))),
            Self::OwnerId | Self::GroupId | Self::DeviceMajor | Self::DeviceMinor => {
                matches!(facts.values.get(&id), Some(LiteralValue::Unsigned(_)))
            }
            Self::OwnerName | Self::GroupName | Self::LinkTarget | Self::AttributeName => {
                facts.octets(id).is_some_and(|bytes| !bytes.is_empty())
            }
            Self::AttributeValue | Self::RecordValue => facts.octets(id).is_some(),
            Self::HardLinkOf | Self::ExtendedAttribute | Self::ArchiveRecord => facts.is_node(id),
            Self::RecordKey => facts.text(id).is_some_and(|text| !text.is_empty()),
        }
    }
}

#[derive(Default)]
struct Subject {
    entry: bool,
    kind: Option<Kind>,
    properties: Vec<(Property, TermId)>,
    attribute_refs: usize,
    archive_refs: usize,
    record_node: bool,
    bindings: usize,
    blob_binding: bool,
}

impl Subject {
    const fn is_attribute_record(&self) -> bool {
        self.record_node && self.attribute_refs == 1
    }

    const fn is_archive_record(&self) -> bool {
        self.record_node && self.archive_refs == 1
    }

    fn valid_kind(&self, rdf: &RdfFold, nil: Option<TermId>) -> Option<Kind> {
        if !self.entry {
            return None;
        }
        let kind = self
            .properties
            .one(Property::Kind)
            .and_then(|id| iri(rdf, id))
            .and_then(|iri| iri.strip_prefix(NS))
            .and_then(Kind::from_iri)?;
        let root = nil.is_some() && self.properties.one(Property::Path) == nil;
        (!root || kind == Kind::Directory).then_some(kind)
    }

    fn invalid_cardinality(&self) -> bool {
        let mut seen = 0_u32;
        let mut repeated = false;
        for &(property, _) in &self.properties {
            let bit = 1_u32 << property as u8;
            repeated |= property.single() && seen & bit != 0;
            seen |= bit;
        }
        let missing = |property: Property| seen & (1_u32 << property as u8) == 0;
        repeated
            || match self.kind {
                Some(Kind::Device) => {
                    missing(Property::DeviceMajor) || missing(Property::DeviceMinor)
                }
                Some(Kind::SymbolicLink) => missing(Property::LinkTarget),
                Some(Kind::HardLink) => missing(Property::HardLinkOf),
                _ => false,
            }
            || self.is_attribute_record()
                && (missing(Property::AttributeName) || missing(Property::AttributeValue))
            || self.is_archive_record()
                && (missing(Property::RecordKey) || missing(Property::RecordValue))
    }
}

#[derive(Default)]
struct Cell {
    incoming: usize,
    first: Option<SoleObject<TermId>>,
    rest: Option<SoleObject<TermId>>,
}

struct Facts<'a> {
    rdf: &'a RdfFold,
    nil: Option<TermId>,
    subjects: FastMap<TermId, Subject>,
    cells: FastMap<TermId, Cell>,
    values: FastMap<TermId, &'a LiteralValue>,
}

fn iri(rdf: &RdfFold, id: TermId) -> Option<&str> {
    match rdf.term(id) {
        Some(Term::Iri(iri)) => Some(iri),
        _ => None,
    }
}

fn is_node(rdf: &RdfFold, id: TermId) -> bool {
    matches!(rdf.term(id), Some(Term::Iri(_) | Term::Blank { .. }))
}

fn entry_type(rdf: &RdfFold, subject: TermId, object: TermId) -> bool {
    is_node(rdf, subject)
        && iri(rdf, object).and_then(|class| class.strip_prefix(NS)) == Some("Entry")
}

impl<'a> Facts<'a> {
    fn read(graph: &'a RdfGraph<'_>) -> Result<Self, TryReserveError> {
        let rdf = &graph.rdf;
        let mut facts = Self {
            rdf,
            nil: None,
            subjects: FastMap::default(),
            cells: FastMap::default(),
            values: FastMap::default(),
        };
        facts.values.try_reserve(rdf.values().len())?;
        facts
            .values
            .extend(rdf.values().iter().map(|(id, value)| (*id, value)));
        for line in rdf.lines() {
            if let Line::Quad(triple, None) = line
                && !graph.references.visible.hides_line(line)
            {
                facts.observe(triple)?;
            }
        }
        for subject in facts.subjects.values_mut() {
            subject.kind = subject.valid_kind(rdf, facts.nil);
        }
        for (index, binding) in graph.references.bindings.iter().enumerate() {
            if !graph.references.visible.hides_binding(index)
                && let ResolvedLeaf::Named(id) = binding.term
                && let Some(subject) = facts.subjects.get_mut(&id)
            {
                subject.bindings += 1;
                subject.blob_binding |= matches!(binding.referent, Referent::Blob(_));
            }
        }
        Ok(facts)
    }

    fn observe(
        &mut self,
        [subject, predicate, object]: [TermId; 3],
    ) -> Result<(), TryReserveError> {
        if self.is_blank(object) {
            slot(&mut self.cells, object)?.incoming += 1;
        } else if iri(self.rdf, object) == Some(rdf::NIL) {
            self.nil = Some(object);
        }
        let Some(predicate) = iri(self.rdf, predicate) else {
            return Ok(());
        };
        match predicate {
            rdf::TYPE if entry_type(self.rdf, subject, object) => {
                slot(&mut self.subjects, subject)?.entry = true;
            }
            rdf::FIRST | rdf::REST if self.is_blank(subject) => {
                let cell = slot(&mut self.cells, subject)?;
                let edge = if predicate == rdf::FIRST {
                    &mut cell.first
                } else {
                    &mut cell.rest
                };
                *edge = Some(edge.unwrap_or(SoleObject::None).and(object));
            }
            _ => {}
        }
        if let Some(property) = predicate.strip_prefix(NS).and_then(Property::from_iri) {
            push(
                &mut slot(&mut self.subjects, subject)?.properties,
                (property, object),
            )?;
            if matches!(
                property,
                Property::ExtendedAttribute | Property::ArchiveRecord
            ) {
                let is_node = self.is_node(object);
                let record = slot(&mut self.subjects, object)?;
                record.record_node = is_node;
                if property == Property::ExtendedAttribute {
                    record.attribute_refs += 1;
                } else {
                    record.archive_refs += 1;
                }
            }
        }
        Ok(())
    }

    fn is_blank(&self, id: TermId) -> bool {
        matches!(self.rdf.term(id), Some(Term::Blank { .. }))
    }

    fn is_node(&self, id: TermId) -> bool {
        is_node(self.rdf, id)
    }

    fn local_iri(&self, id: TermId) -> Option<&str> {
        iri(self.rdf, id)?.strip_prefix(NS)
    }

    fn octets(&self, id: TermId) -> Option<&'a [u8]> {
        match *self.values.get(&id)? {
            LiteralValue::Octets(bytes) => Some(bytes),
            _ => None,
        }
    }

    fn text(&self, id: TermId) -> Option<&'a str> {
        match self.rdf.term(id) {
            Some(Term::Typed { lexical, datatype })
                if iri(self.rdf, *datatype) == Some(purrdf_xsd::datatype::XSD_STRING) =>
            {
                Some(lexical)
            }
            _ => None,
        }
    }

    fn path(
        &self,
        subject: &Subject,
        components: &mut Vec<TermId>,
    ) -> Result<Option<FilesCheck>, TryReserveError> {
        components.clear();
        let Some(head) = subject.properties.one(Property::Path) else {
            return Ok(Some(FilesCheck::EntryPath));
        };
        // The profile adds a unique incoming edge requirement for each blank
        // cell. Its terminating nil is a sentinel, not a cell.
        let cell = |id| self.cells.get(&id).filter(|cell| cell.incoming == 1);
        let walk = RdfListWalk::new(
            head,
            self.nil,
            |id| {
                cell(id)
                    .and_then(|cell| cell.first)
                    .unwrap_or(SoleObject::None)
            },
            |id| {
                cell(id)
                    .and_then(|cell| cell.rest)
                    .unwrap_or(SoleObject::None)
            },
        );
        let mut component_bad = false;
        for member in walk {
            let Ok(member) = member else {
                return Ok(Some(FilesCheck::EntryPath));
            };
            if self
                .octets(member)
                .is_none_or(|bytes| matches!(bytes, b"" | b"." | b".."))
            {
                component_bad = true;
            }
            if !component_bad {
                push(components, member)?;
            }
        }
        Ok(component_bad.then_some(FilesCheck::Component))
    }

    fn checks(&self) -> Result<[usize; FilesCheck::ALL.len()], TryReserveError> {
        let mut counts = [0; FilesCheck::ALL.len()];
        let mut paths = Paths::new()?;
        let mut components = Vec::new();
        for subject in self.subjects.values() {
            let mut count =
                |check: FilesCheck, failed| counts[check as usize - 1] += usize::from(failed);
            count(
                FilesCheck::PropertyCardinality,
                subject.invalid_cardinality(),
            );
            count(
                FilesCheck::PropertyDomain,
                subject.attribute_refs > 1
                    || subject.archive_refs > 1
                    || subject
                        .properties
                        .iter()
                        .any(|&(property, _)| !property.domain(subject, subject.kind)),
            );
            count(
                FilesCheck::Value,
                subject
                    .properties
                    .iter()
                    .any(|&(property, id)| !property.range(self, id)),
            );
            if !subject.entry {
                continue;
            }
            if let Some(failure) = self.path(subject, &mut components)? {
                count(failure, true);
            } else {
                paths.insert(&components, subject.kind == Some(Kind::Directory))?;
            }
            match subject.kind {
                None => count(FilesCheck::Kind, true),
                Some(Kind::RegularFile) => count(
                    FilesCheck::ContentBinding,
                    subject.bindings != 1 || !subject.blob_binding,
                ),
                Some(_) => count(FilesCheck::ContentBinding, subject.bindings != 0),
            }
            if subject.kind == Some(Kind::HardLink) {
                count(
                    FilesCheck::HardLink,
                    subject.properties.objects(Property::HardLinkOf).any(|id| {
                        self.subjects.get(&id).and_then(|target| target.kind)
                            != Some(Kind::RegularFile)
                    }),
                );
            }
            count(FilesCheck::Record, self.duplicate_records(subject)?);
        }
        paths.count(&mut counts);
        Ok(counts)
    }

    fn duplicate_records(&self, entry: &Subject) -> Result<bool, TryReserveError> {
        let mut names = FastMap::<(Property, TermId), Option<TermId>>::default();
        for &(property, id) in &entry.properties {
            let Some(record) = self.subjects.get(&id) else {
                continue;
            };
            let key = match property {
                Property::ExtendedAttribute if record.is_attribute_record() => {
                    Property::AttributeName
                }
                Property::ArchiveRecord if record.is_archive_record() => Property::RecordKey,
                _ => continue,
            };
            for value in record.properties.objects(key) {
                if *slot(&mut names, (key, value))?.get_or_insert(id) != id {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// Intern each distinct prefix once. Parents precede their children, so a
/// second linear pass can judge every nonempty ancestor after indexing.
struct Paths {
    children: FastMap<(usize, TermId), Option<usize>>,
    nodes: Vec<PathNode>,
}

#[derive(Default)]
struct PathNode {
    parent: usize,
    entries: usize,
    directory: bool,
    missing_parent: bool,
}

impl Paths {
    fn new() -> Result<Self, TryReserveError> {
        let mut nodes = Vec::new();
        push(&mut nodes, PathNode::default())?;
        Ok(Self {
            children: FastMap::default(),
            nodes,
        })
    }

    fn insert(&mut self, components: &[TermId], directory: bool) -> Result<(), TryReserveError> {
        let mut parent = 0;
        for &component in components {
            let child = slot(&mut self.children, (parent, component))?;
            if let Some(index) = *child {
                parent = index;
            } else {
                let index = self.nodes.len();
                push(
                    &mut self.nodes,
                    PathNode {
                        parent,
                        ..PathNode::default()
                    },
                )?;
                *child = Some(index);
                parent = index;
            }
        }
        self.nodes[parent].entries += 1;
        self.nodes[parent].directory |= directory;
        Ok(())
    }

    fn count(mut self, counts: &mut [usize; FilesCheck::ALL.len()]) {
        for index in 0..self.nodes.len() {
            let parent = self.nodes[index].parent;
            let missing =
                parent != 0 && (self.nodes[parent].missing_parent || !self.nodes[parent].directory);
            let node = &mut self.nodes[index];
            node.missing_parent = missing;
            if missing {
                counts[FilesCheck::MissingParent as usize - 1] += node.entries;
            }
            if node.entries > 1 {
                counts[FilesCheck::DuplicatePath as usize - 1] += node.entries;
            }
        }
    }
}
