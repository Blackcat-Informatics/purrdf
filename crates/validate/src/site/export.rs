// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Publication of standalone, digest-addressed query objects.

use purrdf_gts::v2::snapshot::{
    BootstrapRead, HttpObject, PageRequest, ProjectionVariant, SnapshotBounds, SnapshotProjection,
    SnapshotReader, SnapshotSelection,
    native::{NativePacking, ShardBound, ShardInput},
};
use purrdf_hash::{
    blake3,
    hex::{self, Digest32},
};
use purrdf_lex::json::record::record_string;
use purrdf_rdf::{
    gts::dataset_from_gts_v2_snapshot,
    projections::GraphSelection,
    rete_export::{ReteBinding, ReteExportRequest, ReteLossPolicy, ReteMetadata, export_rete_dump},
};

use super::{PinField, Refusal, Release, Route, charge, copy_text};

/// One complete, independently approved public partition.
#[derive(Debug)]
pub struct Partition {
    /// Selected local projection.
    pub projection: SnapshotProjection,
    /// Exclusive upper bound in global SPOG ranks.
    pub upper: ShardBound,
    /// Local and global blank positions in ascending local order.
    pub blank_map: Vec<(u64, u64)>,
}

/// Ordered public partitions and the set's leaf packing limit.
#[derive(Debug)]
pub struct ShardLayout {
    /// Maximum number of records in each leaf.
    pub page_records: usize,
    /// All partitions in SPOG order.
    pub partitions: Vec<Partition>,
}

fn select(bytes: &[u8], pin: [u8; 32]) -> Result<SnapshotSelection, Refusal> {
    let extent = bytes.len() as u64;
    let bounds = SnapshotBounds {
        blocks: 2,
        requests: 4,
        physical: extent,
        decoded: 4 << 20,
        per_frame: 1 << 20,
        per_encoded_frame: extent,
        per_request: extent,
        range_output: extent,
    };
    let mut input = SnapshotReader::new(extent, bounds, |start: u64, dst: &mut [u8]| {
        use std::io::{ErrorKind, Read as _};
        let mut tail = usize::try_from(start)
            .ok()
            .and_then(|at| bytes.get(at..))
            .ok_or(ErrorKind::UnexpectedEof)?;
        tail.read_exact(dst)?;
        Ok(Some(dst.len()))
    });
    let catalog = input.open(BootstrapRead::Exact, Some(pin))?;
    input.select(&catalog, None)?.ok_or(Refusal::Publication(
        purrdf_gts::v2::snapshot::SnapshotError::Selector,
    ))
}

/// Approved output from the external Rete builder. Supply both digests
/// independently of the bytes. A matching output digest alone is insufficient.
#[derive(Debug)]
pub struct ReteOutput {
    /// Digest of the canonical input to the qualified builder.
    pub dump: [u8; 32],
    /// BLAKE3 of the builder output.
    pub digest: [u8; 32],
    /// The exact approved output.
    pub bytes: Vec<u8>,
}

/// One explicit grant for the entire projected dataset. The host checks
/// source provenance before creating the selected projection.
#[derive(Debug)]
pub struct Publication<'a> {
    /// Exact site authority.
    pub authority: &'a str,
    /// Exact current audience of the site.
    pub audience: &'a str,
    /// Selected source and projection variant.
    pub projection: &'a SnapshotProjection,
    /// Independent digest of the approved graph scope.
    pub dataset: [u8; 32],
    /// Paged query descriptors to include in this standalone layout.
    pub descriptors: &'a [PageRequest],
    /// Optional complete public shard layout. Private grants use an unsharded projection.
    pub shards: Option<ShardLayout>,
    /// Total representation budget, including any Rete output and metadata.
    pub max_bytes: usize,
    /// Optional authorized Rete representation.
    pub rete: Option<ReteOutput>,
}

/// Identities of authorized objects. Keep this discovery record behind
/// the same authorization check as the representations.
#[derive(Debug)]
pub struct Published {
    /// P5 publication pin.
    pub publication: [u8; 32],
    /// BLAKE3 of the standalone GTS object.
    pub gts: [u8; 32],
    /// Digest of the optional Rete metadata.
    pub metadata: Option<[u8; 32]>,
    /// Exact export binding when supplied.
    pub rete: Option<ReteMetadata>,
}

#[derive(Clone, Copy)]
enum Address<'a> {
    Digest(&'static str),
    Discovery(&'a [u8; 32], &'static str),
}
struct OutputBudget {
    used: usize,
    limit: usize,
}

struct Member {
    publication: Digest32,
    state: Digest32,
    gts: Digest32,
    length: usize,
}

purrdf_lex::json_record!(impl ToJson for Member {
    "publication" => publication, "state" => state, "gts" => gts, "length" => length,
});

struct Discovery<'a> {
    publication: Digest32,
    gts: Digest32,
    state: Digest32,
    variant: &'static str,
    dataset: Digest32,
    audience: &'a str,
    members: Vec<Member>,
    length: usize,
    metadata: Option<Digest32>,
}

purrdf_lex::json_record!(impl ToJson for Discovery<'_> {
    "publication" => publication, "gts" => gts, "state" => state,
    "variant" => variant, "dataset" => dataset, "audience" => audience,
    "members" => members, "length" => length, "metadata" => metadata,
});

impl Release {
    /// Add standalone query objects under `/published/<digest>` with extensions
    /// .gts, .rete and .json. Use the GTS digest for the native object,
    /// the Rete output digest for .rete and the digest of the metadata for
    /// .json. Discover these pins at `/published/<state>.<variant>.current.json`.
    /// A failed candidate is discarded before activation.
    ///
    /// # Errors
    /// Rejects an unbound audience, graph or export pin mismatch, output
    /// limit, failed native projection, storage refusal or lossy Rete mapping.
    pub fn publish(mut self, request: Publication<'_>) -> Result<(Self, Published), Refusal> {
        let Publication {
            authority,
            audience,
            projection,
            dataset,
            descriptors,
            shards,
            max_bytes,
            rete,
        } = request;
        if !self
            .routes
            .iter()
            .any(|r| r.authority == authority && r.grant == audience)
        {
            return Err(Refusal::Grant);
        }
        PinField::Dataset.check(dataset, *projection.dataset_digest())?;
        let mut budget = OutputBudget {
            used: 0,
            limit: max_bytes,
        };
        let mut members = Vec::new();
        let mut packing = NativePacking {
            inline: false,
            ..NativePacking::default()
        };
        let (bytes, publication) = if let Some(layout) = shards {
            if audience != "public" || layout.partitions.is_empty() || layout.page_records == 0 {
                return Err(Refusal::Manifest);
            }
            packing.page_records = layout.page_records;
            // One source state and dataset under this variant and packing
            // produce one immutable member. Intervals can reuse it with
            // independent blank maps, including two empty partitions.
            let key =
                |part: &Partition| (*part.projection.state(), *part.projection.dataset_digest());
            let mut selections = purrdf_core::FastMap::default();
            let mut inputs = Vec::new();
            selections.try_reserve(layout.partitions.len())?;
            inputs.try_reserve_exact(layout.partitions.len())?;
            members.try_reserve_exact(layout.partitions.len())?;
            for partition in &layout.partitions {
                let std::collections::hash_map::Entry::Vacant(slot) =
                    selections.entry(key(partition))
                else {
                    continue;
                };
                let (object, pin) = partition.projection.standalone(
                    packing,
                    &[],
                    max_bytes - budget.used,
                    1 << 20,
                )?;
                slot.insert(select(&object, pin)?);
                let length = object.len();
                let name = self.add_object(
                    authority,
                    audience,
                    Address::Digest("gts"),
                    purrdf_gts::nested::GTS_MEDIA_TYPE,
                    object,
                    &mut budget,
                )?;
                members.push(Member {
                    publication: pin.into(),
                    state: (*partition.projection.state()).into(),
                    gts: name.into(),
                    length,
                });
            }
            for part in &layout.partitions {
                inputs.push(ShardInput {
                    selected: selections.get(&key(part)).ok_or(Refusal::Manifest)?,
                    source: &part.projection,
                    upper: part.upper,
                    blank_map: &part.blank_map,
                });
            }
            projection.standalone_shards(
                &inputs,
                packing,
                descriptors,
                max_bytes - budget.used,
                1 << 20,
            )?
        } else {
            projection.standalone(packing, descriptors, max_bytes, 1 << 20)?
        };
        let length = bytes.len();
        let gts = self.add_object(
            authority,
            audience,
            Address::Digest("gts"),
            purrdf_gts::nested::GTS_MEDIA_TYPE,
            bytes,
            &mut budget,
        )?;
        let (rete, metadata) = if let Some(rete) = rete {
            charge(budget.used, rete.bytes.len(), max_bytes)?;
            if rete.bytes.is_empty() {
                return Err(Refusal::EmptyRete);
            }
            PinField::Rete.check(rete.digest, *blake3::hash(&rete.bytes).as_bytes())?;
            let import = dataset_from_gts_v2_snapshot(projection)?;
            let dump = export_rete_dump(
                &import,
                &ReteExportRequest {
                    selection: GraphSelection::All,
                    policy: ReteLossPolicy::lossless(),
                    binding: ReteBinding {
                        gts_digest: gts,
                        audience: copy_text(audience)?,
                    },
                    max_dump_bytes: max_bytes,
                },
            )?;
            let metadata = dump.metadata(&rete.bytes)?;
            PinField::Dump.check(
                rete.dump,
                hex::decode_32_canonical(&metadata.dump_digest).ok_or(Refusal::DigestType)?,
            )?;
            if !metadata.lossless {
                return Err(Refusal::Lossy);
            }
            self.add_object(
                authority,
                audience,
                Address::Digest("rete"),
                "application/octet-stream",
                rete.bytes,
                &mut budget,
            )?;
            let digest = self.add_object(
                authority,
                audience,
                Address::Digest("json"),
                "application/json",
                record_string(&metadata)?.into_bytes(),
                &mut budget,
            )?;
            (Some(metadata), Some(digest))
        } else {
            (None, None)
        };
        let variant = match projection.variant() {
            ProjectionVariant::Visible => "visible",
            ProjectionVariant::Whole => "whole",
        };
        let record = Discovery {
            publication: publication.into(),
            gts: gts.into(),
            state: (*projection.state()).into(),
            variant,
            dataset: dataset.into(),
            audience,
            members,
            length,
            metadata: metadata.map(Digest32::new),
        };
        self.add_object(
            authority,
            audience,
            Address::Discovery(projection.state(), variant),
            "application/json",
            record_string(&record)?.into_bytes(),
            &mut budget,
        )?;
        Ok((
            self,
            Published {
                publication,
                gts,
                metadata,
                rete,
            },
        ))
    }

    fn add_object(
        &mut self,
        authority: &str,
        audience: &str,
        address: Address<'_>,
        media: &str,
        bytes: Vec<u8>,
        budget: &mut OutputBudget,
    ) -> Result<[u8; 32], Refusal> {
        budget.used = charge(budget.used, bytes.len(), budget.limit)?;
        let digest = *blake3::hash(&bytes).as_bytes();
        let (pin, extension, suffix) = match address {
            Address::Discovery(state, variant) => (state, variant, ".current.json"),
            Address::Digest(extension) => (&digest, extension, ""),
        };
        let prefix = "published/";
        let mut leaf = String::new();
        leaf.try_reserve_exact(prefix.len() + 2 * pin.len() + 1 + extension.len() + suffix.len())?;
        leaf.push_str(prefix);
        hex::encode_into(pin, &mut leaf);
        leaf.push('.');
        leaf.push_str(extension);
        leaf.push_str(suffix);
        if let Some(route) = self
            .routes
            .iter()
            .find(|r| r.authority == authority && r.leaf == leaf)
        {
            if matches!(address, Address::Digest(_))
                && route.grant == audience
                && route.media == media
            {
                let object = &self.objects[route.object].1;
                let existing = object.reply(
                    purrdf_gts::v2::snapshot::HttpRead::default(),
                    bytes.len(),
                    |grant| grant == audience,
                );
                if existing.status == 200 && existing.body == bytes {
                    return Ok(digest);
                }
            }
            return Err(Refusal::Conflict);
        }
        self.routes.try_reserve(1)?;
        self.objects.try_reserve(1)?;
        self.routes.push(Route {
            authority: copy_text(authority)?,
            leaf,
            default_document: false,
            static_only: true,
            media: copy_text(media)?,
            grant: copy_text(audience)?,
            object: self.objects.len(),
        });
        self.objects
            .push((digest, HttpObject::owned(bytes, copy_text(audience)?)));
        Ok(digest)
    }
}
