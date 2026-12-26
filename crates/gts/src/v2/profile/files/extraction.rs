// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! PF-files §7 host preflight. Complete every portable check before asking
//! the host for a destination. Trust and freshness remain caller decisions.

#![expect(
    clippy::result_large_err,
    reason = "preserve native read failures without allocating on refusal"
)]

pub use super::mapping::{Collisions, Mapping, NameError};
mod digest;
#[cfg(test)]
pub(in crate::v2) mod qualification;
use super::{FilePermission, Kind, Property, Subject, authoring, mapping::Names};
use crate::FastMap;
use crate::v2::profile::PropertyValues as _;
use crate::v2::{
    LiteralValue, Profile, RdfGraph, ReadError, ReadGraph, ReadLimits, Referent, SegmentWriteError,
    SignatureInputs, TermId, WholeFileRead, read_second_only_with_file_outcome,
};
pub use digest::{ALGORITHM, TreeDigest};
use std::collections::TryReserveError;
use std::fmt;

/// An immutable whole-file read, held while the extraction plan borrows it.
#[derive(Debug)]
pub struct Archive<'file>(RdfGraph<'file>);

/// Why a complete plan could not be established before host access.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A framing, content or registry check failed.
    Read(ReadError),
    /// No complete Files input was opened.
    Profile,
    /// The visible file tree violates the file profile.
    Tree(SegmentWriteError),
    /// Storage for the plan was unavailable.
    Capacity(TryReserveError),
    /// Missing regular file bytes or missing declaration.
    MissingBlob(TermId),
    /// The host reserves an invalid control component.
    Control,
    /// A planned entry violates the portable baseline.
    Entry {
        /// The stored entry in the input fold.
        term: TermId,
        /// The preflight refusal.
        problem: Problem,
    },
}

thin_rust_error::variant_from!(Error { Read(ReadError), Tree(SegmentWriteError), Capacity(TryReserveError) });

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "cannot read Files archive ({error})"),
            Self::Tree(error) => write!(f, "invalid Files tree ({error})"),
            Self::Capacity(error) => write!(f, "cannot reserve Files plan ({error})"),
            Self::Profile => f.write_str("expected a complete generation 2 Files archive"),
            Self::MissingBlob(id) => write!(f, "Files entry {id:?} needs verified embedded bytes"),
            Self::Control => f.write_str("invalid reserved host name"),
            Self::Entry { term, problem } => {
                write!(f, "cannot extract Files entry {term:?} (")?;
                match problem {
                    Problem::TargetUtf8(_) => f.write_str("Target")?,
                    Problem::Name(NameError::Utf8(_)) => f.write_str("Name(Utf8)")?,
                    Problem::Name(NameError::Length { .. }) => f.write_str("Name(Length)")?,
                    Problem::Name(NameError::Forbidden { .. }) => f.write_str("Name(Forbidden)")?,
                    Problem::Name(NameError::Hex(_) | NameError::Lowercase { .. }) => {
                        f.write_str("Name(Encoding)")?;
                    }
                    _ => write!(f, "{problem:?}")?,
                }
                f.write_str(")")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Tree(error) => Some(error),
            Self::Capacity(error) => Some(error),
            Self::Entry {
                problem: Problem::TargetUtf8(error) | Problem::Name(NameError::Utf8(error)),
                ..
            } => Some(error),
            Self::Entry {
                problem: Problem::Name(NameError::Hex(error)),
                ..
            } => Some(error),
            _ => None,
        }
    }
}

impl thin_rust_error::StructuredError for Error {
    thin_rust_error::error_visit! {
        Read(cause) => "gts-files-extraction-read" { "cause" => Cause(cause) },
        Profile => "gts-files-extraction-profile" {},
        Tree(cause) => "gts-files-extraction-tree" { "cause" => Cause(cause) },
        Capacity(cause) => "gts-files-extraction-capacity" { "cause" => Cause(cause) },
        MissingBlob(term) => "gts-files-extraction-missing-blob" { "term" => Unsigned(term.index() as u128) },
        Control => "gts-files-extraction-control" {},
        Entry { term, problem } => "gts-files-extraction-entry" {
            "term" => Unsigned(term.index() as u128),
            "problem" => Record(problem),
        },
    }
}

/// A preflight failure at a specific entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The component fails the selected mapping or a sibling comparison.
    Name(NameError),
    /// A path is repeated or has no directory parent.
    Path,
    /// A hard link lacks a regular source with matching inode metadata.
    HardLink,
    /// The operation has no grant for symbolic links in exact mode.
    SymbolicLink,
    /// Link content escapes the tree or names the root or an ancestor.
    Escape,
    /// A target is absent, traverses a link or names another symbolic link.
    Target,
    /// A symbolic-link target is not valid UTF-8.
    TargetUtf8(std::str::Utf8Error),
    /// Metadata is malformed or cannot be applied to a symbolic link.
    Metadata,
    /// A requested property requires authority outside the extraction contract.
    Authority(Restricted),
}

/// Host operations denied by the default extraction policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restricted {
    /// Special object such as a device.
    Special,
    /// Access control list.
    Acl,
    /// Privileged ownership change.
    Owner,
    /// Security or unknown extended attribute.
    Attribute,
    /// Set-user-ID or set-group-ID mode.
    SetId,
}

impl thin_rust_error::StructuredError for Problem {
    thin_rust_error::error_visit! {
        Name(problem) => "gts-files-name" { "problem" => Record(problem) },
        Path => "gts-files-path" {},
        HardLink => "gts-files-hard-link" {},
        SymbolicLink => "gts-files-symbolic-link" {},
        Escape => "gts-files-escape" {},
        Target => "gts-files-target" {},
        TargetUtf8(cause)=>"gts-files-target-utf8"{"cause"=>Cause(cause)},
        Metadata => "gts-files-metadata" {},
        Authority(operation) => "gts-files-authority" { "operation" => Record(operation) },
    }
}

impl thin_rust_error::StructuredError for Restricted {
    thin_rust_error::error_visit! {
        Special => "gts-files-special" {},
        Acl => "gts-files-acl" {},
        Owner => "gts-files-owner" {},
        Attribute => "gts-files-attribute" {},
        SetId => "gts-files-set-id" {},
    }
}

#[derive(Clone, Copy)]
enum Request<'a> {
    Create(Kind),
    Permissions(u32),
    Record(&'a [u8]),
    Owner,
}

fn authorize(request: Request<'_>) -> Result<(), Problem> {
    let reason = match request {
        Request::Create(Kind::Device | Kind::Other) => Restricted::Special,
        Request::Permissions(mode) if mode & 0o6000 != 0 => Restricted::SetId,
        Request::Record(b"system.posix_acl_access" | b"system.posix_acl_default") => {
            Restricted::Acl
        }
        Request::Record(_) => Restricted::Attribute,
        Request::Owner => Restricted::Owner,
        Request::Create(_) | Request::Permissions(_) => return Ok(()),
    };
    Err(Problem::Authority(reason))
}

/// Metadata applied through a verified handle after construction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    /// Mode of a stored entry, including zero for the empty permission set.
    /// An implicit root has a private default. Symbolic links receive no mode.
    pub mode: Option<u32>,
    /// Seconds and nanoseconds since the Unix epoch.
    pub modified: Option<(i64, u32)>,
}

/// The exact object a creation operation must produce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Object<'a> {
    /// Initially private directory.
    Directory,
    /// A verified embedded blob.
    Regular(&'a [u8]),
    /// Index of the regular file in the same plan.
    HardLink(usize),
    /// Exact relative link content, validated against the plan.
    SymbolicLink(&'a str),
}

/// Stored and mapped names of one checked object.
#[derive(Debug)]
pub struct Entry<'a> {
    /// Stored byte components from the visible tree.
    pub stored: Vec<&'a [u8]>,
    /// Mapped components below the pinned root.
    pub path: Vec<String>,
    /// Object to construct.
    pub object: Object<'a>,
    /// Metadata applied after all links are made.
    pub metadata: Metadata,
}

/// An operation refers to a single entry in the immutable plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    /// Create an object according to its kind.
    Create(usize),
    /// Apply metadata without following any link.
    Metadata(usize),
}

/// A complete immutable extraction plan. Directories precede files and
/// links. Directory metadata comes last, deepest first.
#[derive(Debug)]
pub struct Plan<'a> {
    mapping: Mapping,
    digest: [u8; 32],
    entries: Vec<Entry<'a>>,
    operations: Vec<Operation>,
}

impl<'file> Archive<'file> {
    /// Read a generation 2 input without legacy dispatch. Keep only complete
    /// registry 3 inputs declaring Files. Preflight checks the visible tree.
    ///
    /// # Errors
    /// Returns the read failure, or a profile refusal when no Files fold exists.
    pub fn read(bytes: &'file [u8], limits: ReadLimits) -> Result<Self, Error> {
        let keys = SignatureInputs::default();
        let WholeFileRead::Opened(file) =
            read_second_only_with_file_outcome(bytes, limits, &keys, None)?
        else {
            return Err(Error::Profile);
        };
        let ReadGraph::Second(graph) = file.graph else {
            return Err(Error::Profile);
        };
        let graph = graph.require_complete_content()?;
        if !graph
            .profile_declarations
            .iter()
            .any(|d| d.profile == Profile::Files)
            || !graph.blob_length_conflicts.is_empty()
            || graph.left_out != 0
        {
            return Err(Error::Profile);
        }
        Ok(Self(graph))
    }

    /// Resolve the visible tree under one mapping. Reserve every host control
    /// name before admitting any sibling. Enabling symbolic links requires
    /// exact mapping and a confined target in this plan.
    ///
    /// # Errors
    /// Returns the first violated profile, binding, name, metadata or link
    /// constraint, or a storage failure. No host operation takes place.
    pub fn plan(
        &self,
        mapping: Mapping,
        controls: &[&str],
        symlinks: bool,
    ) -> Result<Plan<'_>, Error> {
        let graph = &self.0;
        let facts = authoring::checked(graph)?;
        let bindings = authoring::bindings(graph, &facts)?;
        let mut verified = FastMap::default();
        verified.try_reserve(graph.blobs.len())?;
        for blob in &graph.blobs {
            verified.insert(blob.name.digest, blob);
        }
        let mut components = Vec::new();
        let mut inputs = Vec::new();
        inputs.try_reserve_exact(facts.subjects.len())?;
        for (&term, subject) in &facts.subjects {
            if !subject.entry {
                continue;
            }
            if facts.path(subject, &mut components)?.is_some() {
                return Err(Error::Profile);
            }
            let mut path = Vec::new();
            path.try_reserve_exact(components.len())?;
            for &component in &components {
                path.push(facts.octets(component).ok_or(Error::Profile)?);
            }
            let fail = |problem| Error::Entry { term, problem };
            let requested = subject.kind.ok_or(Error::Profile)?;
            authorize(Request::Create(requested)).map_err(fail)?;
            let kind = match requested {
                Kind::RegularFile => {
                    let Some(Referent::Blob(digest)) = bindings.get(&term) else {
                        return Err(Error::MissingBlob(term));
                    };
                    let blob = verified.get(digest).ok_or(Error::MissingBlob(term))?;
                    let declaration = graph
                        .blob_set
                        .binary_search_by_key(digest, |d| d.name.digest)
                        .ok()
                        .and_then(|i| graph.blob_set.get(i));
                    if !declaration.is_some_and(|d| d.present && d.name == blob.name) {
                        return Err(Error::MissingBlob(term));
                    }
                    Source::File(blob.bytes.as_ref())
                }
                Kind::Directory => Source::Directory,
                Kind::HardLink => Source::Link(
                    subject
                        .properties
                        .one(Property::HardLinkOf)
                        .ok_or_else(|| fail(Problem::HardLink))?,
                ),
                Kind::SymbolicLink => Source::Symbolic(
                    subject
                        .properties
                        .one(Property::LinkTarget)
                        .and_then(|id| facts.octets(id))
                        .ok_or_else(|| fail(Problem::Target))?,
                ),
                Kind::Device | Kind::Other => {
                    return Err(fail(Problem::Authority(Restricted::Special)));
                }
            };
            let metadata = metadata(subject, &facts).map_err(fail)?;
            inputs.push(Input {
                term,
                path,
                kind,
                metadata,
            });
        }
        Plan::build(inputs, mapping, controls, symlinks)
    }
}

fn metadata(subject: &Subject, facts: &super::Facts<'_>) -> Result<Metadata, Problem> {
    let mut meta = Metadata {
        mode: (subject.kind != Some(Kind::SymbolicLink)).then_some(0),
        modified: None,
    };
    for &(property, id) in &subject.properties {
        match property {
            Property::Modified => {
                let Some(LiteralValue::Time(seconds, nanos)) = facts.values.get(&id) else {
                    return Err(Problem::Metadata);
                };
                meta.modified = Some((*seconds, *nanos));
            }
            Property::Permission => {
                use FilePermission as P;
                let bit = match facts
                    .local_iri(id)
                    .and_then(P::from_iri)
                    .ok_or(Problem::Metadata)?
                {
                    P::OwnerRead => 0o400,
                    P::OwnerWrite => 0o200,
                    P::OwnerExecute => 0o100,
                    P::GroupRead => 0o040,
                    P::GroupWrite => 0o020,
                    P::GroupExecute => 0o010,
                    P::OtherRead => 0o004,
                    P::OtherWrite => 0o002,
                    P::OtherExecute => 0o001,
                    P::Sticky => 0o1000,
                    P::SetUserId => 0o4000,
                    P::SetGroupId => 0o2000,
                };
                authorize(Request::Permissions(bit))?;
                *meta.mode.get_or_insert(0) |= bit;
            }
            Property::OwnerId | Property::OwnerName | Property::GroupId | Property::GroupName => {
                authorize(Request::Owner)?;
            }
            Property::ExtendedAttribute | Property::ArchiveRecord => {
                let record = facts.subjects.get(&id).ok_or(Problem::Metadata)?;
                let key = if property == Property::ExtendedAttribute {
                    record
                        .properties
                        .one(Property::AttributeName)
                        .and_then(|id| facts.octets(id))
                } else {
                    record
                        .properties
                        .one(Property::RecordKey)
                        .and_then(|id| facts.text(id))
                        .map(str::as_bytes)
                }
                .ok_or(Problem::Metadata)?;
                authorize(Request::Record(key))?;
            }
            _ => {}
        }
    }
    Ok(meta)
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Directory,
    File(&'a [u8]),
    Link(TermId),
    Symbolic(&'a [u8]),
}

struct Input<'a> {
    term: TermId,
    path: Vec<&'a [u8]>,
    kind: Source<'a>,
    metadata: Metadata,
}

impl<'a> Plan<'a> {
    /// Expected complete host tree under [`ALGORITHM`], fixed before host access.
    #[must_use]
    pub const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// The one mapping used for this entire tree.
    #[must_use]
    pub const fn mapping(&self) -> Mapping {
        self.mapping
    }

    /// Stored-to-host mapping in stored path order.
    #[must_use]
    pub fn entries(&self) -> &[Entry<'a>] {
        &self.entries
    }

    /// Ordered actions using indices in [`Self::entries`].
    #[must_use]
    pub fn operations(&self) -> &[Operation] {
        &self.operations
    }

    fn build(
        mut inputs: Vec<Input<'a>>,
        mapping: Mapping,
        controls: &[&str],
        symlinks: bool,
    ) -> Result<Self, Error> {
        inputs.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let mut positions = FastMap::default();
        positions.try_reserve(inputs.len())?;
        positions.extend(inputs.iter().enumerate().map(|(i, e)| (e.term, i)));
        let mut names = Names::default();
        names
            .reserve_controls(controls)?
            .map_err(|_| Error::Control)?;
        let mut entries = Vec::new();
        entries.try_reserve_exact(inputs.len())?;
        for (index, input) in inputs.iter().enumerate() {
            let fail = |problem| Error::Entry {
                term: input.term,
                problem,
            };
            if index != 0 && inputs[index - 1].path == input.path {
                return Err(fail(Problem::Path));
            }
            let mut path = Vec::new();
            path.try_reserve_exact(input.path.len())?;
            if let Some((_, parent)) = input.path.split_last() {
                let parent_index = if parent.is_empty() {
                    usize::MAX
                } else {
                    let p = inputs[..index]
                        .binary_search_by(|e| e.path.as_slice().cmp(parent))
                        .map_err(|_| fail(Problem::Path))?;
                    if !matches!(inputs[p].kind, Source::Directory) {
                        return Err(fail(Problem::Path));
                    }
                    p
                };
                let mut buffer = [0; 255];
                for component in &input.path {
                    let name = mapping
                        .encode(component, &mut buffer)
                        .map_err(|e| fail(Problem::Name(e)))?;
                    let mut owned = String::new();
                    owned.try_reserve_exact(name.len())?;
                    owned.push_str(name);
                    path.push(owned);
                }
                names
                    .accept(path.last().ok_or(Error::Profile)?, parent_index)?
                    .map_err(|e| fail(Problem::Name(e)))?;
            } else if !matches!(input.kind, Source::Directory) {
                return Err(fail(Problem::Path));
            }
            let object = match input.kind {
                Source::Directory => Object::Directory,
                Source::File(bytes) => Object::Regular(bytes),
                Source::Link(term) => {
                    let &source = positions
                        .get(&term)
                        .ok_or_else(|| fail(Problem::HardLink))?;
                    if !matches!(inputs[source].kind, Source::File(_))
                        || inputs[source].metadata != input.metadata
                    {
                        return Err(fail(Problem::HardLink));
                    }
                    Object::HardLink(source)
                }
                Source::Symbolic(target) => {
                    if !symlinks || mapping != Mapping::Exact {
                        return Err(fail(Problem::SymbolicLink));
                    }
                    if input.metadata != Metadata::default() {
                        return Err(fail(Problem::Metadata));
                    }
                    let target = std::str::from_utf8(target)
                        .map_err(|cause| fail(Problem::TargetUtf8(cause)))?;
                    check_link(&inputs, input, target)?;
                    Object::SymbolicLink(target)
                }
            };
            entries.push(Entry {
                stored: Vec::new(),
                path,
                object,
                metadata: input.metadata,
            });
        }
        let mut operations = Vec::new();
        operations.try_reserve_exact(entries.len().saturating_mul(2))?;
        for (index, input) in inputs.into_iter().enumerate() {
            let entry = &mut entries[index];
            entry.stored = input.path;
            if !entry.path.is_empty() {
                operations.push(Operation::Create(index));
            }
            if !matches!(entry.object, Object::HardLink(_)) {
                operations.push(Operation::Metadata(index));
            }
        }
        operations.sort_unstable_by_key(|op| match *op {
            Operation::Create(i) => match entries[i].object {
                Object::Directory => (0, entries[i].path.len(), i),
                Object::Regular(_) => (1, 0, i),
                Object::HardLink(_) => (2, 0, i),
                Object::SymbolicLink(_) => (3, 0, i),
            },
            Operation::Metadata(i) if entries[i].object == Object::Directory => {
                (5, usize::MAX - entries[i].path.len(), i)
            }
            Operation::Metadata(i) => (4, 0, i),
        });
        Ok(Self {
            mapping,
            digest: digest::planned(&entries)?,
            entries,
            operations,
        })
    }
}

/// Walk a symbolic link relative to its parent in the declared file tree.
/// Reject any step above the root and check each intermediate directory
/// before consuming the next component. RFC 3986 resolution clamps an
/// escaping path and cannot validate the type of a traversed member.
fn check_link(inputs: &[Input<'_>], link: &Input<'_>, target: &str) -> Result<(), Error> {
    let fail = |problem| Error::Entry {
        term: link.term,
        problem,
    };
    if target.is_empty()
        || target.starts_with('/')
        || target.contains(['\0', '\\'])
        || matches!(target.as_bytes(),[letter,b':',..] if letter.is_ascii_alphabetic())
    {
        return Err(fail(Problem::Escape));
    }
    let mut path = Vec::new();
    path.try_reserve_exact(link.path.len())?;
    path.extend_from_slice(&link.path[..link.path.len() - 1]);
    let mut remaining = target.split('/').peekable();
    while let Some(part) = remaining.next() {
        match part {
            "" | "." => {}
            ".." => {
                path.pop().ok_or_else(|| fail(Problem::Escape))?;
            }
            part => {
                path.try_reserve(1)?;
                path.push(part.as_bytes());
                let index = inputs
                    .binary_search_by(|e| e.path.cmp(&path))
                    .map_err(|_| fail(Problem::Target))?;
                let kind = inputs[index].kind;
                if matches!(kind, Source::Symbolic(_))
                    || (remaining.peek().is_some() && !matches!(kind, Source::Directory))
                {
                    return Err(fail(Problem::Target));
                }
            }
        }
    }
    if link.path.starts_with(&path) {
        return Err(fail(Problem::Escape));
    }
    Ok(())
}
