// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source authorization and Rete receipts for host-selected publications.

use super::HostResult;
use crate::source::read_raw_bytes_bounded;
use purrdf::gts::v2::{
    ReadGraph, ReadLimits, read_with_limits,
    snapshot::{PageRequest, ProjectionVariant, native::ShardBound},
};
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_hash::{hex, sha2::Sha256};
use purrdf_validate::site::{Partition, Publication, Release, ReteOutput, ShardLayout};

pub(super) struct Export {
    authority: String,
    audience: String,
    source: String,
    source_sha256: String,
    state: String,
    variant: String,
    dataset: String,
    descriptors: Vec<u64>,
    required: Option<bool>,
    shards: Option<Shards>,
    max_bytes: usize,
    rete: Option<Receipt>,
}

purrdf_lex::json_record!(impl FromJson for Export as "approved snapshot" {
    "authority"=>authority:required,"audience"=>audience:required,
    "source"=>source:required,"source_sha256"=>source_sha256:required,"state"=>state:required,
    "variant"=>variant:required,"dataset"=>dataset:required,"descriptors"=>descriptors:required,
    "max_bytes"=>max_bytes:required,"rete"=>rete:optional,
    "required"=>required:optional,"shards"=>shards:optional,
});

struct Shards {
    page_records: usize,
    partitions: Vec<Member>,
}
purrdf_lex::json_record!(impl FromJson for Shards as "public shard layout" {
    "page_records"=>page_records:required,"partitions"=>partitions:required,
});

struct Member {
    source: String,
    source_sha256: String,
    state: String,
    upper: Vec<u64>,
    blank_map: Vec<u64>,
}
purrdf_lex::json_record!(impl FromJson for Member as "approved partition" {
    "source"=>source:required,"source_sha256"=>source_sha256:required,"state"=>state:required,
    "upper"=>upper:required,"blank_map"=>blank_map:required,
});

struct Receipt {
    path: String,
    output_digest: String,
    dump_digest: String,
    mapping_version: String,
}
purrdf_lex::json_record!(impl FromJson for Receipt as "Rete receipt" {
    "path"=>path:required,"output_digest"=>output_digest:required,
    "dump_digest"=>dump_digest:required,"mapping_version"=>mapping_version:required,
});

fn digest(s: &str) -> HostResult<[u8; 32]> {
    hex::decode_32_canonical(s).ok_or_else(|| "expected a lowercase 32-byte digest".into())
}
impl Receipt {
    fn read(&self, budget: usize) -> HostResult<ReteOutput> {
        if self.mapping_version != purrdf_rdf::rete_export::RETE_MAPPING_VERSION || self.path == "-"
        {
            return Err(
                "expected an explicit Rete builder output and current mapping version".into(),
            );
        }
        Ok(ReteOutput {
            dump: digest(&self.dump_digest)?,
            digest: digest(&self.output_digest)?,
            bytes: read_raw_bytes_bounded(&self.path, budget)?,
        })
    }
}

impl Export {
    pub(super) fn publish(&self, release: Release, limits: ReadLimits) -> HostResult<Release> {
        let variant = match self.variant.as_str() {
            "visible" => ProjectionVariant::Visible,
            "whole" => ProjectionVariant::Whole,
            _ => return Err("expected visible or whole projection".into()),
        };
        let mut labels = LabellingCapacity::new(
            limits.second_generation.items,
            limits.second_generation.formed_bytes,
        )
        .with_credit(limits.work.labelling_units, None);
        let mut left = self
            .max_bytes
            .min(limits.first_generation.encoded_input_bytes);
        let mut project = |path: &str, checkpoint: &str, state: &str| -> HostResult<_> {
            if path == "-" || left == 0 {
                return Err("expected a bounded snapshot source file".into());
            }
            let source = read_raw_bytes_bounded(path, left)?;
            left -= source.len();
            purrdf_validate::site::PinField::Source
                .check(digest(checkpoint)?, Sha256::digest(&source))?;
            let ReadGraph::Second(graph) = read_with_limits(&source, limits)? else {
                return Err("expected a registry 3 snapshot source".into());
            };
            let projection =
                graph.snapshot_projection(digest(state)?, variant, Limit::ENGINE, &mut labels)?;
            graph.into_complete_rdf()?;
            Ok(projection)
        };
        let projection = project(&self.source, &self.source_sha256, &self.state)?;
        let shards = if let Some(shards) = &self.shards {
            if self.audience != "public" {
                return Err("shard sets require a public grant".into());
            }
            let mut partitions = Vec::new();
            partitions.try_reserve_exact(shards.partitions.len())?;
            for member in &shards.partitions {
                let upper = match member.upper.as_slice() {
                    [] => ShardBound::End,
                    &[s, p, o, g] => ShardBound::Key([s, p, o, g]),
                    _ => {
                        return Err(
                            "expected a four-rank upper bound or an empty final bound".into()
                        );
                    }
                };
                let (pairs, tail) = member.blank_map.as_chunks::<2>();
                if !tail.is_empty() {
                    return Err("expected pairs of local and global blank positions".into());
                }
                let mut blank_map = Vec::new();
                blank_map.try_reserve_exact(pairs.len())?;
                blank_map.extend(pairs.iter().copied().map(<(u64, u64)>::from));
                partitions.push(Partition {
                    projection: project(&member.source, &member.source_sha256, &member.state)?,
                    upper,
                    blank_map,
                });
            }
            Some(ShardLayout {
                page_records: shards.page_records,
                partitions,
            })
        } else {
            None
        };
        let mut descriptors = Vec::new();
        let (groups, tail) = self.descriptors.as_chunks::<4>();
        if !tail.is_empty() || groups.len() > 6 {
            return Err("expected up to six P10 descriptor groups of four integers".into());
        }
        descriptors.try_reserve_exact(groups.len())?;
        for &group in groups {
            let family = purrdf_validate::shard_query::query_page_family(group)?;
            descriptors.push(PageRequest {
                family,
                required: self.required.unwrap_or(true),
            });
        }
        let rete = self
            .rete
            .as_ref()
            .map(|receipt| receipt.read(self.max_bytes))
            .transpose()?;
        let (release, _) = release.publish(Publication {
            authority: &self.authority,
            audience: &self.audience,
            projection: &projection,
            dataset: digest(&self.dataset)?,
            descriptors: &descriptors,
            shards,
            max_bytes: self.max_bytes,
            rete,
        })?;
        Ok(release)
    }
}
