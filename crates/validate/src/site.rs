// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Atomic site admission over a single independently pinned GTS Files release.
//! The host authenticates each request and supplies the exact current audience.
//! No archive path, key, socket, filesystem or clock survives in a route table.

mod export;
pub use export::{Publication, Published, ReteOutput};
use purrdf_gts::v2::{
    self, FilesEntry, Line, LiteralValue, OrderedContent, Referent, ResolvedLeaf, Term, TermId,
    ValueName,
    snapshot::{HttpObject, HttpRead, HttpReply},
};
use purrdf_hash::sha2::Sha256;
use purrdf_shapes::shapes::Shapes;
use std::collections::TryReserveError;
use std::io;

/// Caller-selected application predicates in the release default graph.
#[derive(Debug)]
pub struct Vocabulary {
    /// Release to mount.
    pub mount: String,
    /// Mount to logical name.
    pub origin: String,
    /// Mount to requested role.
    pub request: String,
    /// Mount to directory.
    pub root: String,
    /// Mount to entry point.
    pub entry: String,
    /// Mount to browser client.
    pub client: String,
    /// Mount to allowed file.
    pub file: String,
    /// Object media type.
    pub media: String,
    /// P4 algorithm code.
    pub algorithm: String,
    /// P4 length.
    pub length: String,
    /// P4 digest.
    pub digest: String,
}

/// Independent grant for one file or client.
#[derive(Debug, PartialEq, Eq)]
pub struct Pin {
    /// Default-graph subject.
    pub iri: String,
    /// Exact MIME type.
    pub media: String,
    /// P4 name of the bytes.
    pub name: ValueName,
}

/// One leaf permitted below a pinned directory.
#[derive(Debug)]
pub struct Asset {
    /// Exact ASCII component without a slash.
    pub leaf: String,
    /// Expected file identity.
    pub pin: Pin,
}

/// Host policy for one logical origin.
#[derive(Debug)]
pub struct Mount {
    /// Subject of the mount.
    pub iri: String,
    /// Logical origin and first path component.
    pub origin: String,
    /// Exact requested audience, also checked for disabled mounts.
    pub request: String,
    /// Real lowercase DNS authority. Absence disables the mount.
    pub authority: Option<String>,
    /// Directory subject.
    pub root: String,
    /// File subject, also listed in the allowlist.
    pub entry: String,
    /// Whether the host permits / as an alias for this entry.
    pub default_document: bool,
    /// Disable scripts at this origin. Only static sites may share a client pin.
    pub static_only: bool,
    /// Client identity, never published as an asset.
    pub client: Pin,
    /// Exhaustive selection of publishable files.
    pub files: Vec<Asset>,
}

/// Independent operator checkpoint. All mounts, including disabled ones, are mandatory.
#[derive(Debug)]
pub struct Policy {
    /// SHA-256 of the complete archive.
    pub sha256: [u8; 32],
    /// P6 identifier of the sole trusted publisher.
    pub publisher: [u8; 32],
    /// Final authenticated commit.
    pub commit: [u8; 32],
    /// Chosen release IRI.
    pub release: String,
    /// Application predicates.
    pub vocabulary: Vocabulary,
    /// Ordered grants.
    pub mounts: Vec<Mount>,
    /// Maximum archive length.
    pub max_archive: usize,
    /// Maximum distinct bytes including clients and disabled files.
    pub max_staged: usize,
}

/// Failure before candidate publication. No partial route table is returned.
#[derive(Debug)]
pub enum Refusal {
    /// The native snapshot writer refused the export.
    Publication(v2::snapshot::SnapshotError),
    /// The Rete exporter could not preserve the selected projection.
    Rete(purrdf_rdf::rete_export::ReteExportError),
    /// A P7 work stop or other native failure.
    Read(Box<v2::ReadError>),
    /// Unable to order the complete fold.
    Order(v2::SegmentWriteError),
    /// Integrity evidence or file listing failed.
    Evidence(io::Error),
    /// Allocation refused.
    Capacity(TryReserveError),
    /// RDF projection failed.
    Projection(purrdf_rdf::RdfDiagnostic),
    /// SHACL validation failed.
    Validation(purrdf_shapes::ShapesError),
    /// Missing or violated SHACL contract.
    Shapes,
    /// Bad operator checkpoint or publisher.
    Checkpoint,
    /// Input exceeds the agreed size.
    ArchiveLimit,
    /// Distinct payloads exceed the agreed size.
    PayloadLimit,
    /// The selected state or suppression history is unavailable.
    Unavailable,
    /// Files profile or segment integrity failure.
    Integrity,
    /// Missing binding in a complete fold.
    MissingBinding,
    /// A required binding was suppressed.
    HiddenBinding,
    /// No locally verified bytes.
    MissingBytes,
    /// A path or file type is unsafe.
    Path,
    /// Ambiguous authority, client or destination.
    Conflict,
    /// Two signed mount IRIs claim the same logical origin.
    ConflictingMount {
        /// First mount in admission order.
        first: String,
        /// Second mount in admission order.
        second: String,
        /// Logical origin claimed by both mounts.
        origin: String,
    },
    /// Invalid mount or entry.
    Manifest,
    /// Pin, client or media mismatch.
    Pin,
}
impl From<v2::ReadError> for Refusal {
    fn from(error: v2::ReadError) -> Self {
        purrdf_lex::allocation::try_boxed(error).map_or_else(Self::Capacity, Self::Read)
    }
}
purrdf_lex::variant_from!(Refusal { Publication(v2::snapshot::SnapshotError), Rete(purrdf_rdf::rete_export::ReteExportError), Order(v2::SegmentWriteError), Evidence(io::Error), Capacity(TryReserveError), Projection(purrdf_rdf::RdfDiagnostic), Validation(purrdf_shapes::ShapesError) });

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Read(e) => return e.fmt(f),
            Self::Order(e) => return e.fmt(f),
            Self::Publication(e) => return e.fmt(f),
            Self::Rete(e) => return e.fmt(f),
            Self::Evidence(e) => return e.fmt(f),
            Self::Capacity(e) => return e.fmt(f),
            Self::Projection(e) => return e.fmt(f),
            Self::Validation(e) => return e.fmt(f),
            Self::Shapes => "missing or violated site shapes",
            Self::Checkpoint => "untrusted release checkpoint or publisher",
            Self::ArchiveLimit => "archive byte limit exceeded",
            Self::PayloadLimit => "site byte limit exceeded",
            Self::Unavailable => "selected release unavailable",
            Self::Integrity => "Files integrity check failed",
            Self::MissingBinding => "missing binding",
            Self::HiddenBinding => "inaccessible binding",
            Self::MissingBytes => "required bytes unavailable",
            Self::Path => "unsafe path or file type",
            Self::Conflict => "conflicting site grants",
            Self::ConflictingMount {
                first,
                second,
                origin,
            } => {
                return write!(
                    f,
                    "conflicting mount {first} and {second} for origin {origin}"
                );
            }
            Self::Manifest => "invalid site manifest or entry point",
            Self::Pin => "asset pin or metadata mismatch",
        })
    }
}
impl std::error::Error for Refusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(e) => Some(e.as_ref()),
            Self::Order(e) => Some(e),
            Self::Publication(e) => Some(e),
            Self::Rete(e) => Some(e),
            Self::Evidence(e) => Some(e),
            Self::Capacity(e) => Some(e),
            Self::Projection(e) => Some(e),
            Self::Validation(e) => Some(e),
            _ => None,
        }
    }
}

impl purrdf_hash::error::StructuredError for Refusal {
    purrdf_hash::error_visit! {
        Publication(e) => "site-publication" { "cause" => Cause(e) },
        Rete(e) => "site-rete" { "cause" => Cause(e) },
        Read(e) => "site-read" { "cause" => Cause(e.as_ref()) },
        Order(e) => "site-order" { "cause" => Cause(e) },
        Evidence(e) => "site-evidence" { "cause" => Cause(e) },
        Capacity(e) => "site-capacity" { "cause" => Cause(e) },
        Projection(e) => "site-projection" { "cause" => Cause(e) },
        Validation(e) => "site-validation" { "cause" => Cause(e) },
        Shapes => "site-shapes" {},
        Checkpoint => "site-checkpoint" {},
        ArchiveLimit => "site-archive-limit" {},
        PayloadLimit => "site-payload-limit" {},
        Unavailable => "site-unavailable" {},
        Integrity => "site-integrity" {},
        MissingBinding => "site-missing-binding" {},
        HiddenBinding => "site-hidden-binding" {},
        MissingBytes => "site-missing-bytes" {},
        Path => "site-path" {},
        Conflict => "site-conflict" {},
        ConflictingMount { first, second, origin } => "site-conflicting-mount" {
            "first" => Text(first), "second" => Text(second), "origin" => Text(origin)
        },
        Manifest => "site-manifest" {},
        Pin => "site-pin" {},
    }
}

fn copy_text(input: &str) -> Result<String, TryReserveError> {
    purrdf_lex::allocation::string_with_reserve(input, String::try_reserve_exact)
}

impl Mount {
    fn conflicts(&self, other: &Self) -> bool {
        let duplicate_client =
            self.client.iri == other.client.iri || self.client.name == other.client.name;
        let separate_clients = self.authority.is_some()
            && other.authority.is_some()
            && (!self.static_only
                || !other.static_only
                || self.request != "public"
                || other.request != "public");
        let overlap = matches!((&self.authority,&other.authority),(Some(a),Some(b)) if a==b || a.strip_suffix(b).is_some_and(|s|s.ends_with('.')) || b.strip_suffix(a).is_some_and(|s|s.ends_with('.')));
        self.origin == other.origin
            || self.iri == other.iri
            || self.root == other.root
            || (duplicate_client && (self.client != other.client || separate_clients))
            || overlap
    }
}
struct Route {
    authority: String,
    leaf: String,
    default_document: bool,
    static_only: bool,
    media: String,
    grant: String,
    object: usize,
}

/// A validated candidate. Replace the whole value in one operation on activation.
pub struct Release {
    routes: Vec<Route>,
    objects: Vec<([u8; 32], HttpObject<'static>)>,
    staged: usize,
}
purrdf_hash::debug_non_exhaustive!(Release { staged });

/// Authorized representation and exact response. Omit Content-Length on 304.
#[derive(Debug)]
pub struct Response<'a> {
    /// Enforce a script-free content policy for this response.
    pub static_only: bool,
    /// Validated media type.
    pub media: &'a str,
    /// Response for the current request.
    pub reply: HttpReply<'a>,
}

fn component(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn authority(s: &str) -> bool {
    s.len() <= 253
        && s.contains('.')
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        && s.rsplit('.')
            .next()
            .is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_lowercase()))
}

impl Release {
    /// Select a GET or HEAD by exact host and raw request target. The grant
    /// must come from a trusted host channel on every request. Return None
    /// for absent and denied routes alike, before considering any validator.
    #[must_use]
    pub fn plan(
        &self,
        host: &str,
        target: &str,
        grant: &str,
        request: HttpRead<'_>,
        if_none_match: Option<&str>,
        max_body: usize,
    ) -> Option<Response<'_>> {
        let leaf = target.strip_prefix('/')?;
        let route = self.routes.iter().find(|r| {
            r.authority == host && (r.leaf == leaf || (leaf.is_empty() && r.default_document))
        })?;
        // Each asset can have several aliases across independently authorized
        // sites. Authorize its route before exposing any response information.
        let reply = self.objects[route.object].1.conditional_reply(
            request,
            if_none_match,
            max_body,
            |_| route.grant == grant,
        );
        if reply.status == 404 {
            return None;
        }
        Some(Response {
            static_only: route.static_only,
            media: &route.media,
            reply,
        })
    }

    /// Verify the full candidate once. Supply exactly one independently held
    /// and trusted publisher. Each disabled mount is checked before omission.
    ///
    /// # Errors
    /// Returns the first read, checkpoint, profile, manifest or shape failure.
    pub fn admit(
        bytes: &[u8],
        policy: &Policy,
        shapes: &Shapes,
        publisher: v2::HeldKey<'_>,
        sealing: Option<&v2::sealing::SealingInputs>,
        limits: v2::ReadLimits,
    ) -> Result<Self, Refusal> {
        if bytes.len() > policy.max_archive {
            return Err(Refusal::ArchiveLimit);
        }
        if !limits.is_finite()
            || publisher.key_id != policy.publisher
            || Sha256::digest(bytes) != policy.sha256
        {
            return Err(Refusal::Checkpoint);
        }
        let keys = v2::SignatureInputs::try_new(vec![policy.publisher], vec![publisher])?;
        let read = v2::read_second_profile(bytes, v2::Profile::Files, limits, &keys, sealing)?;
        let v2::WholeFileRead::Opened(file) = read else {
            return Err(Refusal::Unavailable);
        };
        let v2::ReadGraph::Second(graph) = file.graph else {
            return Err(Refusal::Unavailable);
        };
        graph.require_current_registry()?;
        if !matches!(
            graph.visibility,
            v2::Visibility::Complete {
                unauthenticated_suppress: 0
            }
        ) || graph.left_out != 0
        {
            return Err(Refusal::Unavailable);
        }
        let [auth] = graph.segment_authentication.as_slice() else {
            return Err(Refusal::Checkpoint);
        };
        if graph.end != v2::FileEnd::AtAuthenticatedCommit
            || auth.authenticity != v2::Authenticity::Authenticated
            || auth.head != policy.commit
        {
            return Err(Refusal::Checkpoint);
        }
        if !graph.intact_profile(v2::Profile::Files)? {
            return Err(Refusal::Integrity);
        }
        let order = graph.ordered_content()?.ok_or(Refusal::Unavailable)?;
        let entries = order.files_entries()?;
        let manifest = Manifest {
            order: &order,
            entries: &entries,
            graph: &graph,
            v: &policy.vocabulary,
        };
        let mut candidate = Self {
            routes: Vec::new(),
            objects: Vec::new(),
            staged: 0,
        };
        manifest.check(policy, &mut candidate)?;
        if shapes.node_shapes.is_empty() || order.visible_lines().count() != order.lines().len() {
            return Err(Refusal::Shapes);
        }
        let dataset = purrdf_rdf::gts::dataset_from_gts_v2_fold(&graph.rdf)?;
        if !purrdf_shapes::engine::validate_dataset(&dataset, shapes)?.conforms {
            return Err(Refusal::Shapes);
        }
        Ok(candidate)
    }
}

struct Manifest<'a, 'b, 'c> {
    order: &'a OrderedContent<'b, 'c>,
    entries: &'a [FilesEntry<'b>],
    graph: &'b v2::RdfGraph<'c>,
    v: &'a Vocabulary,
}

impl Manifest<'_, '_, '_> {
    fn iri(&self, id: TermId) -> Option<&str> {
        if let Some(Term::Iri(s)) = self.order.term(id) {
            Some(s)
        } else {
            None
        }
    }

    fn objects<'a>(
        &'a self,
        subject: &'a str,
        predicate: &'a str,
    ) -> impl Iterator<Item = TermId> + 'a {
        self.order.visible_lines().filter_map(move |line| {
            let Line::Quad([s, p, o], None) = line else {
                return None;
            };
            (self.iri(s) == Some(subject) && self.iri(p) == Some(predicate)).then_some(o)
        })
    }

    fn one(&self, subject: &str, predicate: &str) -> Result<TermId, Refusal> {
        let mut values = self.objects(subject, predicate);
        let id = values.next().ok_or(Refusal::Manifest)?;
        if values.next().is_some() {
            return Err(Refusal::Manifest);
        }
        Ok(id)
    }

    fn string(&self, subject: &str, predicate: &str) -> Result<&str, Refusal> {
        let Some(Term::Typed { lexical, datatype }) =
            self.order.term(self.one(subject, predicate)?)
        else {
            return Err(Refusal::Manifest);
        };
        if self.iri(*datatype) != Some(purrdf_xsd::datatype::XSD_STRING) {
            return Err(Refusal::Manifest);
        }
        Ok(lexical)
    }

    fn value(&self, subject: &str, predicate: &str) -> Result<&LiteralValue, Refusal> {
        let wanted = self.one(subject, predicate)?;
        self.order
            .values()
            .find_map(|(id, value)| (*id == wanted).then_some(value))
            .ok_or(Refusal::Pin)
    }

    fn check(&self, p: &Policy, candidate: &mut Release) -> Result<(), Refusal> {
        let v = self.v;
        let names = [
            &v.mount,
            &v.origin,
            &v.request,
            &v.root,
            &v.entry,
            &v.client,
            &v.file,
            &v.media,
            &v.algorithm,
            &v.length,
            &v.digest,
        ];
        if names
            .iter()
            .enumerate()
            .any(|(i, s)| names[..i].contains(s) || !matches!(purrdf_iri::is_absolute(s), Ok(true)))
            || p.mounts.is_empty()
            || self.objects(&p.release, &v.mount).count() != p.mounts.len()
        {
            return Err(Refusal::Manifest);
        }
        // Check the signed claims as a group before comparing individual
        // mounts with the approved paths and grants.
        let mut claims = Vec::new();
        claims.try_reserve_exact(p.mounts.len())?;
        for id in self.objects(&p.release, &v.mount) {
            let iri = self.iri(id).ok_or(Refusal::Manifest)?;
            let origin = self.string(iri, &v.origin)?;
            if let Some(&(first, _)) = claims.iter().find(|(_, name)| *name == origin) {
                return Err(Refusal::ConflictingMount {
                    first: copy_text(first)?,
                    second: copy_text(iri)?,
                    origin: copy_text(origin)?,
                });
            }
            claims.push((iri, origin));
        }
        for (idx, m) in p.mounts.iter().enumerate() {
            if !component(&m.origin)
                || !component(&m.request)
                || m.authority
                    .as_deref()
                    .is_some_and(|host| !authority(host) || m.request == "disabled")
            {
                return Err(Refusal::Path);
            }
            let preceding = &p.mounts[..idx];
            if preceding.iter().any(|prev| m.conflicts(prev)) {
                return Err(Refusal::Conflict);
            }
            if !claims.contains(&(m.iri.as_str(), m.origin.as_str())) {
                return Err(Refusal::Manifest);
            }
            self.mount(m, p, candidate)?;
            if !preceding.iter().any(|prev| prev.client == m.client) {
                self.stage(&m.client, p, candidate)?;
            }
        }
        if candidate.routes.is_empty() {
            return Err(Refusal::Manifest);
        }
        Ok(())
    }

    fn mount(&self, m: &Mount, p: &Policy, candidate: &mut Release) -> Result<(), Refusal> {
        let v = self.v;
        if self.string(&m.iri, &v.request)? != m.request
            || self.iri(self.one(&m.iri, &v.root)?) != Some(&m.root)
            || self.iri(self.one(&m.iri, &v.entry)?) != Some(&m.entry)
            || !m.files.iter().any(|a| a.pin.iri == m.entry)
            || self.objects(&m.iri, &v.file).count() != m.files.len()
        {
            return Err(Refusal::Manifest);
        }
        if self.iri(self.one(&m.iri, &v.client)?) != Some(&m.client.iri) {
            return Err(Refusal::Pin);
        }
        if !self.entries.iter().any(|e| {
            e.kind == Some(v2::FileKind::Directory)
                && self.iri(e.term) == Some(&m.root)
                && e.path.as_slice() == [m.origin.as_bytes()]
        }) {
            return Err(Refusal::Path);
        }
        for (idx, a) in m.files.iter().enumerate() {
            if !component(&a.leaf)
                || matches!(
                    a.leaf.as_str(),
                    "xrpc"
                        | "oauth"
                        | "consent"
                        | "sparql"
                        | "gts"
                        | "admin"
                        | "sign"
                        | "published"
                )
                || !self.entries.iter().any(|e| {
                    e.kind == Some(v2::FileKind::RegularFile)
                        && self.iri(e.term) == Some(&a.pin.iri)
                        && e.path.as_slice() == [m.origin.as_bytes(), a.leaf.as_bytes()]
                })
            {
                return Err(Refusal::Path);
            }
            if m.files[..idx]
                .iter()
                .any(|f| f.leaf == a.leaf || f.pin.iri == a.pin.iri)
                || !self
                    .objects(&m.iri, &v.file)
                    .any(|id| self.iri(id) == Some(&a.pin.iri))
                || p.mounts
                    .iter()
                    .any(|other| other.client.iri == a.pin.iri || other.client.name == a.pin.name)
            {
                return Err(Refusal::Conflict);
            }
            let object = self.stage(&a.pin, p, candidate)?;
            if let Some(host) = &m.authority {
                candidate.routes.try_reserve(1)?;
                candidate.routes.push(Route {
                    authority: copy_text(host)?,
                    leaf: copy_text(&a.leaf)?,
                    default_document: m.default_document && a.pin.iri == m.entry,
                    static_only: m.static_only,
                    media: copy_text(&a.pin.media)?,
                    grant: copy_text(&m.request)?,
                    object,
                });
            }
        }
        Ok(())
    }

    fn stage(&self, pin: &Pin, p: &Policy, candidate: &mut Release) -> Result<usize, Refusal> {
        let v = self.v;
        let id = &pin.iri;
        if !pin.media.split_once('/').is_some_and(|parts| {
            <[&str; 2]>::from(parts).iter().all(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'+'))
            })
        }) || self.string(id, &v.media)? != pin.media
            || self.value(id, &v.algorithm)? != &LiteralValue::Unsigned(1)
            || self.value(id, &v.length)? != &LiteralValue::Unsigned(pin.name.length)
            || !matches!(self.value(id,&v.digest)?,LiteralValue::Octets(bytes) if bytes.as_slice()==pin.name.digest)
        {
            return Err(Refusal::Pin);
        }
        let selected = |b: &&v2::Binding<ResolvedLeaf>| matches!(b.term,ResolvedLeaf::Named(t) if self.iri(t)==Some(id));
        let mut bindings = self.order.visible_bindings().filter(selected);
        let Some(binding) = bindings.next() else {
            return Err(if self.order.bindings().any(|b| selected(&b)) {
                Refusal::HiddenBinding
            } else {
                Refusal::MissingBinding
            });
        };
        if bindings.next().is_some() || binding.referent != Referent::Blob(pin.name.digest) {
            return Err(Refusal::Pin);
        }
        if !self
            .order
            .visible_blobs()
            .any(|b| b.name == pin.name && b.present)
        {
            return Err(Refusal::MissingBytes);
        }
        if let Some(idx) = candidate
            .objects
            .iter()
            .position(|(digest, _)| *digest == pin.name.digest)
        {
            return Ok(idx);
        }
        let data = self
            .graph
            .blobs
            .iter()
            .find(|b| b.name == pin.name)
            .ok_or(Refusal::MissingBytes)?;
        candidate.staged = candidate
            .staged
            .checked_add(data.bytes.len())
            .filter(|&size| size <= p.max_staged)
            .ok_or(Refusal::PayloadLimit)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(data.bytes.len())?;
        bytes.extend_from_slice(&data.bytes);
        let idx = candidate.objects.len();
        candidate.objects.try_reserve(1)?;
        candidate
            .objects
            .push((pin.name.digest, HttpObject::owned(bytes, copy_text(id)?)));
        Ok(idx)
    }
}

use purrdf_lex::json::{
    Value,
    record::{DecodeError, FromJson, Record},
};

purrdf_lex::json_record!(impl FromJson for Vocabulary as "site vocabulary" {
    "mount"=>mount:required,"origin"=>origin:required,"request"=>request:required,"root"=>root:required,
    "entry"=>entry:required,"client"=>client:required,"file"=>file:required,"media"=>media:required,
    "algorithm"=>algorithm:required,"length"=>length:required,"digest"=>digest:required,
});

purrdf_lex::json_record!(impl FromJson for Asset as "allowed site file" {
    "leaf"=>leaf:required,"pin"=>pin:required,
});

purrdf_lex::json_record!(impl FromJson for Mount as "site mount" {
    "iri"=>iri:required,"origin"=>origin:required,"request"=>request:required,"root"=>root:required,
    "authority"=>authority:optional,"entry"=>entry:required,"client"=>client:required,"files"=>files:required,
    "default_document"=>default_document:required,
    "static_only"=>static_only:required,
});

fn digest(fields: &mut Record<'_>, name: &'static str) -> Result<[u8; 32], DecodeError> {
    purrdf_hash::hex::decode_32_canonical(&fields.required::<String>(name)?)
        .ok_or_else(|| DecodeError::custom(format!("invalid {name} digest")))
}

impl FromJson for Pin {
    fn from_json(value: &Value) -> Result<Self, DecodeError> {
        let mut fields = Record::new(value, "P4 pin")?;
        let pin = Self {
            iri: fields.required("iri")?,
            media: fields.required("media")?,
            name: ValueName {
                digest: digest(&mut fields, "digest")?,
                length: fields.required("length")?,
            },
        };
        fields.deny_unknown()?;
        Ok(pin)
    }
}

impl FromJson for Policy {
    fn from_json(value: &Value) -> Result<Self, DecodeError> {
        let mut fields = Record::new(value, "site policy")?;
        let policy = Self {
            sha256: digest(&mut fields, "sha256")?,
            publisher: digest(&mut fields, "publisher")?,
            commit: digest(&mut fields, "commit")?,
            release: fields.required("release")?,
            vocabulary: fields.required("vocabulary")?,
            mounts: fields.required("mounts")?,
            max_archive: fields.required("max_archive")?,
            max_staged: fields.required("max_staged")?,
        };
        fields.deny_unknown()?;
        Ok(policy)
    }
}
