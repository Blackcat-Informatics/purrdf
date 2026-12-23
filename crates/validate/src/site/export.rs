// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Publication of standalone, digest-addressed query objects.

use purrdf_gts::v2::snapshot::{
    HttpObject, PageRequest, ProjectionVariant, SnapshotProjection, native::NativePacking,
};
use purrdf_hash::{blake3, hex};
use purrdf_lex::json::{Value, record::ToJson, write_compact};
use purrdf_rdf::{
    gts::dataset_from_gts_v2_snapshot,
    projections::GraphSelection,
    rete_export::{ReteBinding, ReteExportRequest, ReteLossPolicy, ReteMetadata, export_rete_dump},
};

use super::{Refusal, Release, Route, copy_text};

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
    Discovery(&'a str, &'a str),
}
impl Release {
    /// Add standalone query objects under `/published/<digest>` with extensions
    /// .gts, .rete and .json. Use the GTS digest for the native object,
    /// the Rete output digest for .rete and the digest of the metadata for
    /// .json. Discover these pins at `/published/<state>.<variant>.current.json`.
    /// A failed candidate is discarded before activation.
    ///
    /// # Errors
    /// Rejects an unbound audience, graph or export pin mismatch, output
    /// limit, failed native projection, or lossy Rete mapping.
    pub fn publish(mut self, request: Publication<'_>) -> Result<(Self, Published), Refusal> {
        let Publication {
            authority,
            audience,
            projection,
            dataset,
            descriptors,
            max_bytes,
            rete,
        } = request;
        if projection.dataset_digest() != &dataset
            || !self
                .routes
                .iter()
                .any(|r| r.authority == authority && r.grant == audience)
        {
            return Err(Refusal::Checkpoint);
        }
        let (bytes, publication) = projection.standalone(
            NativePacking {
                inline: false,
                ..NativePacking::default()
            },
            descriptors,
            max_bytes,
            1 << 20,
        )?;
        let mut left = max_bytes;
        let gts = self.add_object(
            authority,
            audience,
            Address::Digest("gts"),
            purrdf_gts::nested::GTS_MEDIA_TYPE,
            bytes,
            &mut left,
        )?;
        let (rete, metadata) = if let Some(rete) = rete {
            if rete.bytes.len() > left {
                return Err(Refusal::PayloadLimit);
            }
            if rete.bytes.is_empty() || blake3::hash(&rete.bytes).as_bytes() != &rete.digest {
                return Err(Refusal::Pin);
            }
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
            let metadata = dump.metadata(&rete.bytes);
            if metadata.dump_digest != hex::encode(&rete.dump) || !metadata.lossless {
                return Err(Refusal::Pin);
            }
            self.add_object(
                authority,
                audience,
                Address::Digest("rete"),
                "application/octet-stream",
                rete.bytes,
                &mut left,
            )?;
            let digest = self.add_object(
                authority,
                audience,
                Address::Digest("json"),
                "application/json",
                write_compact(&metadata.to_json()).into_bytes(),
                &mut left,
            )?;
            (Some(metadata), Some(digest))
        } else {
            (None, None)
        };
        let variant = match projection.variant() {
            ProjectionVariant::Visible => "visible",
            ProjectionVariant::Whole => "whole",
        };
        let state = hex::encode(projection.state());
        let record = Value::object([
            ("publication", Value::from(hex::encode(&publication))),
            ("gts", hex::encode(&gts).into()),
            ("state", state.as_str().into()),
            ("variant", variant.into()),
            ("dataset", hex::encode(&dataset).into()),
            ("audience", audience.into()),
            (
                "metadata",
                metadata.map_or(Value::Null, |d| hex::encode(&d).into()),
            ),
        ]);
        self.add_object(
            authority,
            audience,
            Address::Discovery(&state, variant),
            "application/json",
            write_compact(&record).into_bytes(),
            &mut left,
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
        left: &mut usize,
    ) -> Result<[u8; 32], Refusal> {
        *left = left.checked_sub(bytes.len()).ok_or(Refusal::PayloadLimit)?;
        let digest = *blake3::hash(&bytes).as_bytes();
        let leaf = match address {
            Address::Discovery(state, variant) => {
                format!("published/{state}.{variant}.current.json")
            }
            Address::Digest(extension) => format!("published/{}.{extension}", hex::Lower(&digest)),
        };
        if self
            .routes
            .iter()
            .any(|r| r.authority == authority && r.leaf == leaf)
        {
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
