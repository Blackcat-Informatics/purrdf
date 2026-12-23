// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source authorization and Rete receipts for host-selected publications.

use super::HostResult;
use crate::source::read_raw_bytes_bounded;
use purrdf::gts::v2::{
    ReadGraph, ReadLimits, read_with_limits,
    snapshot::{PageRequest, ProjectionVariant},
};
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_hash::{hex, sha2::Sha256};
use purrdf_validate::site::{Publication, Release, ReteOutput};

pub(super) struct Export {
    authority: String,
    audience: String,
    source: String,
    source_sha256: String,
    state: String,
    variant: String,
    dataset: String,
    descriptors: Vec<u64>,
    max_bytes: usize,
    rete: Option<Receipt>,
}

purrdf_lex::json_record!(impl FromJson for Export as "approved snapshot" {
    "authority"=>authority:required,"audience"=>audience:required,
    "source"=>source:required,"source_sha256"=>source_sha256:required,"state"=>state:required,
    "variant"=>variant:required,"dataset"=>dataset:required,"descriptors"=>descriptors:required,
    "max_bytes"=>max_bytes:required,"rete"=>rete:optional,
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
        if self.source == "-" || self.max_bytes == 0 {
            return Err("expected a bounded snapshot source file".into());
        }
        let source = read_raw_bytes_bounded(&self.source, self.max_bytes)?;
        if Sha256::digest(&source) != digest(&self.source_sha256)? {
            return Err("snapshot source checkpoint mismatch".into());
        }
        let variant = match self.variant.as_str() {
            "visible" => ProjectionVariant::Visible,
            "whole" => ProjectionVariant::Whole,
            _ => return Err("expected visible or whole projection".into()),
        };
        let ReadGraph::Second(graph) = read_with_limits(&source, limits)? else {
            return Err("expected a registry 3 snapshot source".into());
        };
        let mut labels = LabellingCapacity::new(
            limits.second_generation.items,
            limits.second_generation.formed_bytes,
        )
        .with_credit(limits.work.labelling_units, None);
        let projection =
            graph.snapshot_projection(digest(&self.state)?, variant, Limit::ENGINE, &mut labels)?;
        graph.into_complete_rdf()?;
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
                required: true,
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
            max_bytes: self.max_bytes,
            rete,
        })?;
        Ok(release)
    }
}
