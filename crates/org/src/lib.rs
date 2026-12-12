// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Lossless Org syntax under an explicit vocabulary and bounds.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/org.html>

#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

mod graph;
mod scan;

pub use graph::{author, decode_document, project};
use purrdf_core::{BaseIri, ContentDigest};
use purrdf_hash::{Domain, frame::frame_le_into, sha2::Sha256};
use purrdf_lex::allocation::{Memory, Resident};
use std::ops::Range;

const PROFILE_DOMAIN: Domain = Domain::new(b"purrdf-org-profile-v1");
const DOCUMENT_DOMAIN: Domain = Domain::new(b"purrdf-org-document-v1");

/// Original refusal and its context. No document text is included in diagnostics.
#[derive(Debug)]
#[non_exhaustive]
pub enum OrgError {
    /// An invalid absolute identifier.
    Iri(purrdf_core::IriError),
    /// The native dataset rejected a term or statement.
    Rdf(purrdf_core::RdfDiagnostic),
    /// The shared byte cover failed to reconstruct.
    Cover(purrdf_core::cover::ReconstructError),
    /// The allocation account refused growth.
    Storage(purrdf_lex::allocation::StorageError),
    /// Byte offset of the first invalid sequence.
    Utf8(usize),
    /// Invalid configuration.
    Profile(&'static str),
    /// Resource and inclusive maximum.
    Limit(&'static str, usize),
    /// Invalid graph constraint.
    Graph(&'static str),
    /// Missing or ambiguous authored identity.
    Identity,
    /// Revision differs from the caller's base.
    Stale,
    /// Occurrence and violated edit constraint.
    Edit(usize, &'static str),
}

impl std::fmt::Display for OrgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Iri(e) => e.fmt(f),
            Self::Rdf(e) => e.fmt(f),
            Self::Cover(e) => e.fmt(f),
            Self::Storage(e) => e.fmt(f),
            Self::Utf8(at) => write!(f, "invalid Org UTF-8 at byte {at}"),
            Self::Profile(reason) => write!(f, "invalid Org profile: {reason}"),
            Self::Limit(resource, limit) => write!(f, "Org {resource} exceeds {limit}"),
            Self::Graph(rule) => write!(f, "invalid Org graph: {rule}"),
            Self::Identity => f.write_str("Org ID does not identify one heading"),
            Self::Stale => f.write_str("Org revision changed"),
            Self::Edit(at, rule) => write!(f, "Org occurrence {at}: {rule}"),
        }
    }
}

purrdf_hash::error_sources!(OrgError, Iri, Rdf, Cover, Storage);
purrdf_lex::variant_from!(OrgError {
    Iri(purrdf_core::IriError), Rdf(purrdf_core::RdfDiagnostic),
    Cover(purrdf_core::cover::ReconstructError), Storage(purrdf_lex::allocation::StorageError)
});

impl purrdf_hash::error::StructuredError for OrgError {
    purrdf_hash::error_visit! {
        Iri(e) => "org-iri" { "cause" => Cause(e) },
        Rdf(e) => "org-rdf" { "cause" => Cause(e) },
        Cover(e) => "org-cover" { "cause" => Cause(e) },
        Storage(e) => "org-storage" { "cause" => Cause(e) },
        Utf8(at) => "org-utf8" { "at" => ByteCount(*at as u128) },
        Profile(reason) => "org-profile" { "reason" => Text(reason) },
        Limit(resource, limit) => "org-limit" { "resource" => Code(resource), "limit" => Unsigned(*limit as u128) },
        Graph(rule) => "org-graph" { "rule" => Text(rule) },
        Identity => "org-identity" {},
        Stale => "org-stale" {},
        Edit(at, rule) => "org-edit" { "at" => Unsigned(*at as u128), "rule" => Text(rule) },
    }
}

/// Inclusive admission limits for one document.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Total UTF-8 source bytes.
    pub bytes: u32,
    /// Physical lines and structural details combined.
    pub nodes: u32,
    /// Maximum heading star count.
    pub depth: u32,
}

/// Version one binds the vocabulary, TODO vocabulary and resource limits.
#[derive(Debug)]
pub struct Profile<'a> {
    base: &'a str,
    tasks: &'a [&'a str],
    limits: Limits,
    identity: ContentDigest,
}

impl<'a> Profile<'a> {
    /// Select a namespace ending in slash or hash and ordered, case-sensitive TODO words.
    ///
    /// # Errors
    /// Rejects invalid IRIs, empty or duplicate words, whitespace, excessive
    /// configuration size and zero limits.
    pub fn new(base: &'a str, tasks: &'a [&'a str], limits: Limits) -> Result<Self, OrgError> {
        if base.len() > 2048
            || !base.ends_with(['/', '#'])
            || tasks.len() > 256
            || [limits.bytes, limits.nodes, limits.depth].contains(&0)
        {
            return Err(OrgError::Profile("namespace, task count or limit"));
        }
        BaseIri::parse(base)?;
        let mut bytes = Sha256::new();
        frame_le_into(&mut bytes, PROFILE_DOMAIN.as_bytes());
        frame_le_into(&mut bytes, base.as_bytes());
        for (i, word) in tasks.iter().enumerate() {
            if word.is_empty()
                || word.len() > 128
                || word.contains([' ', '\t', '\r', '\n'])
                || tasks[..i].contains(word)
            {
                return Err(OrgError::Profile("invalid task keyword"));
            }
            frame_le_into(&mut bytes, word.as_bytes());
        }
        for value in [limits.bytes, limits.nodes, limits.depth] {
            bytes.update(&value.to_le_bytes());
        }
        Ok(Self {
            base,
            tasks,
            limits,
            identity: ContentDigest::from_raw(bytes.finalize()),
        })
    }
}

/// Structural line or detail. Spelling in the graph is the variant name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// Heading line.
    Heading,
    /// Leading stars.
    Level,
    /// Configured task keyword.
    Todo,
    /// Priority cookie.
    Priority,
    /// Heading title.
    Title,
    /// Individual tag name.
    Tag,
    /// Planning line.
    Planning,
    /// Schedule keyword.
    Scheduled,
    /// Deadline keyword.
    Deadline,
    /// Completion keyword.
    Closed,
    /// Drawer opener.
    Drawer,
    /// Property drawer opener.
    Properties,
    /// Logbook opener.
    Logbook,
    /// Drawer terminator.
    EndDrawer,
    /// Property declaration.
    Property,
    /// Property key.
    Key,
    /// Property value.
    Value,
    /// Authored ID value.
    Id,
    /// Active or inactive timestamp.
    Timestamp,
    /// Repeater token.
    Repeater,
    /// Bracket link.
    Link,
    /// Attachment link.
    Attachment,
    /// Org citation.
    Citation,
    /// List item.
    ListItem,
    /// Checkbox cookie.
    Checkbox,
    /// Table row.
    Table,
    /// Source block opener.
    Source,
    /// Other block opener.
    Block,
    /// Opaque block body.
    Body,
    /// Matching block terminator.
    EndBlock,
    /// Comment line.
    Comment,
    /// Keyword or include.
    Directive,
    /// Diary expression.
    Diary,
    /// Unclassified line.
    Text,
    /// Blank line.
    Blank,
}

/// A physical line covers its ending. Detail spans cover their exact lexical form.
#[derive(Clone, Debug)]
pub struct Node {
    /// Recognized syntax.
    pub kind: Kind,
    /// Half-open byte offsets into the source.
    pub span: Range<usize>,
    /// Index of the containing occurrence, or none at document level.
    pub parent: Option<usize>,
    /// Whether this is a member of the disjoint line cover.
    pub line: bool,
}

/// Immutable source and flat, ordered occurrence arena.
#[derive(Debug)]
pub struct Document<'a> {
    source: &'a str,
    text: &'a str,
    nodes: Vec<Node>,
    profile: ContentDigest,
    id: String,
    digest: ContentDigest,
}

/// A localized substitution selected against one immutable document revision.
#[derive(Debug)]
pub struct Edit<'a> {
    /// Zero-based node ordinal.
    pub index: usize,
    /// Required syntactic type.
    pub kind: Kind,
    /// Exact replacement spelling.
    pub value: &'a str,
}

impl Document<'_> {
    /// Content-addressed revision IRI. The source IRI survives edits.
    pub fn id(&self) -> &str {
        &self.id
    }
    /// Ordered lines and details.
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }
    /// Original spelling for an in-bounds ordinal.
    pub fn spelling(&self, index: usize) -> Option<&str> {
        self.nodes
            .get(index)
            .map(|node| &self.text[node.span.clone()])
    }
    /// Resolve one authored ID to its heading.
    ///
    /// # Errors
    /// Missing, repeated, empty and unowned IDs are ambiguous.
    pub fn heading(&self, id: &str) -> Result<usize, OrgError> {
        let mut hits = self
            .nodes
            .iter()
            .filter(|n| n.kind == Kind::Id && &self.text[n.span.clone()] == id);
        let mut index = hits
            .next()
            .and_then(|n| n.parent)
            .ok_or(OrgError::Identity)?;
        if id.is_empty() || hits.next().is_some() {
            return Err(OrgError::Identity);
        }
        while self.nodes[index].kind != Kind::Heading {
            index = self.nodes[index].parent.ok_or(OrgError::Identity)?;
        }
        Ok(index)
    }

    /// Replace disjoint typed fields in source order and verify the resulting syntax.
    ///
    /// # Errors
    /// Rejects stale bases, unsupported or overlapping edits, limits, and any
    /// change to the occurrence structure or the interpretation of a replacement.
    pub fn edit(
        &self,
        base: &str,
        edits: &[Edit<'_>],
        profile: &Profile<'_>,
    ) -> Result<String, OrgError> {
        if base != self.id || self.profile != profile.identity {
            return Err(OrgError::Stale);
        }
        let mut result = String::new();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut cursor = 0;
        let mut last = None;
        for edit in edits {
            let node = self
                .nodes
                .get(edit.index)
                .ok_or(OrgError::Edit(edit.index, "unknown occurrence"))?;
            if node.kind != edit.kind
                || node.line
                || matches!(node.kind, Kind::Id | Kind::Level | Kind::Key)
                || edit.value.contains(['\r', '\n'])
                || node.span.start < cursor
                || last.is_some_and(|i| edit.index <= i)
            {
                return Err(OrgError::Edit(
                    edit.index,
                    "unsupported, overlapping or unordered field",
                ));
            }
            for part in [&self.text[cursor..node.span.start], edit.value] {
                bounded_append(&mut result, part, profile, &mut memory)?;
            }
            cursor = node.span.end;
            last = Some(edit.index);
        }
        bounded_append(&mut result, &self.text[cursor..], profile, &mut memory)?;
        let parsed = analyze(self.source, result.as_bytes(), profile)?;
        if self.nodes.len() != parsed.nodes.len() {
            return Err(OrgError::Graph("edit changed occurrence count"));
        }
        for (i, (before, after)) in self.nodes.iter().zip(&parsed.nodes).enumerate() {
            if (before.kind, before.parent) != (after.kind, after.parent) {
                return Err(OrgError::Edit(i, "edit changed syntax"));
            }
        }
        for edit in edits {
            if parsed.spelling(edit.index) != Some(edit.value) {
                return Err(OrgError::Edit(edit.index, "ambiguous replacement"));
            }
        }
        Ok(result)
    }
}

fn bounded_append(
    out: &mut String,
    part: &str,
    profile: &Profile<'_>,
    memory: &mut Memory<'_, Resident>,
) -> Result<(), OrgError> {
    let max = profile.limits.bytes as usize;
    if part.len() > max.saturating_sub(out.len()) {
        return Err(OrgError::Limit("bytes", max));
    }
    memory.push_str(out, part)?;
    Ok(())
}

/// Parse UTF-8 without executing Org constructs or reading external state.
///
/// # Errors
/// Rejects invalid or overlong source IRIs, invalid encoding, exhausted limits
/// and storage refusals. Unrecognized syntax retains its exact bytes.
pub fn analyze<'a>(
    source: &'a str,
    bytes: &'a [u8],
    profile: &Profile<'_>,
) -> Result<Document<'a>, OrgError> {
    if source.len() > 8192 {
        return Err(OrgError::Limit("source IRI", 8192));
    }
    BaseIri::parse(source)?;
    if bytes.len() > profile.limits.bytes as usize {
        return Err(OrgError::Limit("bytes", profile.limits.bytes as usize));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| OrgError::Utf8(e.valid_up_to()))?;
    let nodes = scan::parse(text, profile)?;
    let digest = ContentDigest::of(bytes);
    let mut key = Sha256::new();
    frame_le_into(&mut key, DOCUMENT_DOMAIN.as_bytes());
    frame_le_into(&mut key, source.as_bytes());
    key.update(profile.identity.as_bytes());
    key.update(digest.as_bytes());
    let revision = ContentDigest::from_raw(key.finalize());
    let id = Memory::new(&mut Resident).format(&format_args!("urn:purrdf:org:{revision}"))?;
    Ok(Document {
        source,
        text,
        nodes,
        digest,
        id,
        profile: profile.identity,
    })
}
