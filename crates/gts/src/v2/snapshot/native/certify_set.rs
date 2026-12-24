// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use core::ops::ControlFlow;

use super::directory::{ShardBound, ShardMember};
use super::shards::{NativeShardSet, ShardSetIdentity};
use super::source::SourceIndex;
use super::tree::{Family, Record, Target};
use super::{NativeManifest, NativePattern, NativeTermKey, ScanEvidence};
use crate::v2::fields::push;
use crate::v2::snapshot::{
    BootstrapRead, ProjectionVariant, SnapshotError, SnapshotProjection, SnapshotRangeInput,
    SnapshotReader, SnapshotSelector,
};

/// Local certification for the exact public shard-set publication and its history.
#[derive(Debug, Clone, Copy)]
pub struct CertifiedShardSet(pub(super) ShardSetIdentity);

impl CertifiedShardSet {
    /// Set, history and projection whose derivation was reconstructed.
    #[must_use]
    pub const fn identity(self) -> ShardSetIdentity {
        self.0
    }

    /// Canonical PurRDF record of a complete P10 §9 reconstruction. Version
    /// one covers a public revision-two set, its complete graph inventory,
    /// partition and blank maps, and all native orders of every member.
    /// A host can append an application certificate before authentication.
    /// This record is external to the GTS wire format.
    #[must_use]
    pub fn receipt_prefix(self) -> [u8; 170] {
        let id = self.identity();
        let mut bytes = [0; 170];
        bytes[..9].copy_from_slice(b"PURRDFGS\x01");
        bytes[9] = id.variant.code();
        for (slot, pin) in bytes[10..].as_chunks_mut::<32>().0.iter_mut().zip([
            id.history,
            id.publication,
            id.state,
            id.dataset,
            id.manifest,
        ]) {
            *slot = pin;
        }
        bytes
    }

    /// Restore a complete public reconstruction under a caller's authority.
    /// The authority must authenticate the entire receipt as the result of
    /// a successful set reconstruction. A publication or a member assertion
    /// alone grants no such authority. Verify freshness independently.
    /// The remaining authenticated bytes belong to the application.
    ///
    /// # Errors
    /// Returns the host's original refusal or a mismatch for any other
    /// profile, history, publication, state, variant, dataset or manifest.
    pub fn reopen<'a>(
        set: &NativeShardSet,
        receipt: &'a [u8],
        authority: &impl purrdf_core::SegmentedReceiptAuthority,
    ) -> Result<(Self, &'a [u8]), purrdf_core::SegmentedError> {
        authority.authenticate(receipt)?;
        let proof = Self(set.identity());
        let application = receipt
            .strip_prefix(&proof.receipt_prefix())
            .ok_or(purrdf_core::SegmentedError::SnapshotMismatch)?;
        Ok((proof, application))
    }
}

/// Inspect a separately pinned member using the operation's cumulative limits even on failure.
pub(super) fn with_member<R: SnapshotRangeInput, T: SnapshotRangeInput, V>(
    set: &mut SnapshotReader<R>,
    member: &ShardMember,
    variant: ProjectionVariant,
    object: Result<Option<(u64, T)>, SnapshotError>,
    use_member: impl FnOnce(
        &mut SnapshotReader<T>,
        &NativeManifest<'_>,
        &mut SnapshotReader<R>,
    ) -> Result<V, SnapshotError>,
) -> Result<V, SnapshotError> {
    let (size, read) = object?.ok_or(SnapshotError::Withheld)?;
    if size != member.extent {
        return Err(SnapshotError::Identity);
    }
    let mut local = SnapshotReader::new(size, set.limits, read);
    local.transcript =
        set.transcript
            .as_ref()
            .map(|trace| crate::v2::snapshot::transport::Transcript {
                consultation: trace.consultation,
                max_ranges: trace.max_ranges,
                publication: member.publication,
                reads: Vec::new(),
            });
    local.continue_from(set);
    let answer = (|| {
        let cat = local.open(BootstrapRead::Exact, Some(member.publication))?;
        let selector = cat
            .default_binding()
            .is_none_or(|b| b.variant != variant || b.manifest.digest != member.manifest)
            .then_some(SnapshotSelector::Manifest(variant, member.manifest));
        let selected = local
            .select(&cat, selector)?
            .ok_or(SnapshotError::Selector)?;
        let b = selected.binding();
        if b.variant != variant
            || b.state != member.state
            || b.manifest.digest != member.manifest
            || selected.dataset() != member.dataset
            || selected.counts()[1] != member.count
        {
            return Err(SnapshotError::Selector);
        }
        use_member(&mut local, &NativeManifest::open(&selected)?, set)
    })();
    set.continue_from(&mut local);
    answer
}

pub(super) fn complete(evidence: &ScanEvidence) -> Result<(), SnapshotError> {
    match evidence.missing.first() {
        Some(m) if m.capacity => Err(SnapshotError::Capacity),
        Some(_) => Err(SnapshotError::Withheld),
        None => Ok(()),
    }
}

pub(in crate::v2) fn translate_key<'a>(
    key: NativeTermKey<'a>,
    blanks: &[(u64, u64)],
    previous: &[NonZeroU64],
) -> Option<NativeTermKey<'a>> {
    Some(match key {
        NativeTermKey::Blank(local) => {
            let i = blanks.binary_search_by_key(&local, |p| p.0).ok()?;
            NativeTermKey::Blank(blanks[i].1)
        }
        NativeTermKey::Triple(depth, ids) => {
            let rank = |id: NonZeroU64| previous.get(usize::try_from(id.get() - 1).ok()?).copied();
            NativeTermKey::Triple(depth, [rank(ids[0])?, rank(ids[1])?, rank(ids[2])?])
        }
        scalar => scalar,
    })
}

fn translate_rank(rank: u64, ranks: &[NonZeroU64]) -> Result<u64, SnapshotError> {
    if rank == 0 {
        return Ok(0);
    }
    let i = usize::try_from(rank - 1).map_err(|_| SnapshotError::Structure)?;
    Ok(ranks.get(i).ok_or(SnapshotError::Structure)?.get())
}

pub(super) fn translate_row(
    row: [u64; 4],
    ranks: &[NonZeroU64],
) -> Result<[u64; 4], SnapshotError> {
    let mut out = [0; 4];
    for (dst, rank) in out.iter_mut().zip(row) {
        *dst = translate_rank(rank, ranks)?;
    }
    Ok(out)
}

pub(super) fn compare_partition(
    expected: &mut SourceIndex<'_>,
    global: &SourceIndex<'_>,
    mapping: &[(u64, u64)],
    order: super::QuadOrder,
    upper: ShardBound,
    covered: &mut usize,
) -> Result<bool, SnapshotError> {
    if mapping.windows(2).any(|p| p[0].0 >= p[1].0) {
        return Ok(false);
    }
    let mut ranks = Vec::new();
    ranks.try_reserve_exact(expected.terms.len())?;
    let mut blank_count = 0;
    for &(key, _) in &expected.terms {
        blank_count += usize::from(matches!(key, NativeTermKey::Blank(_)));
        let Some(translated) = translate_key(key, mapping, &ranks) else {
            return Ok(false);
        };
        let Ok(index) = global.terms.binary_search_by_key(&translated, |&(k, _)| k) else {
            return Ok(false);
        };
        ranks.push(NonZeroU64::new(index as u64 + 1).ok_or(SnapshotError::Structure)?);
    }
    if blank_count != mapping.len() {
        return Ok(false);
    }
    let mut distinct = Vec::new();
    distinct.try_reserve_exact(mapping.len())?;
    distinct.extend(mapping.iter().map(|p| p.1));
    distinct.sort_unstable();
    if distinct.windows(2).any(|a| a[0] == a[1]) {
        return Ok(false);
    }
    // An empty local graph can name a term used only as a subject or object
    // globally. Quad equality alone would allow that extra declaration.
    for &(name, _) in &expected.graphs {
        let graph = translate_rank(name, &ranks)?;
        if global.graphs.binary_search_by_key(&graph, |g| g.0).is_err() {
            return Ok(false);
        }
    }
    for row in &mut expected.quads {
        *row = translate_row(*row, &ranks)?;
    }
    expected.quads.sort_unstable_by_key(|&q| order.key(q));
    let end = global
        .quads
        .partition_point(|&q| ShardBound::Key(order.key(q)) < upper);
    let matched = global.quads.get(*covered..end) == Some(expected.quads.as_slice());
    *covered = end;
    Ok(matched)
}

impl NativeShardSet {
    fn certified_blanks<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        member: &ShardMember,
    ) -> Result<Option<Vec<(u64, u64)>>, SnapshotError> {
        let mut rows = Vec::new();
        let Some(map) = member.mapping else {
            return Ok(Some(rows));
        };
        let tree = |root| self.family(Family::BlankMap, root, map.count);
        let forward = tree(map.forward).walk(reader, Target::All, &mut |_, record| {
            let Record::BlankMapping(local, global) = record else {
                return Err(SnapshotError::Structure);
            };
            push(&mut rows, (local, global))?;
            Ok(ControlFlow::Continue(()))
        })?;
        complete(&forward)?;
        if let Some(root) = map.inverse {
            // Both trees have the same count and strictly increasing keys. Matching
            // every inverse record to a forward pair therefore proves equality.
            let mut agrees = true;
            let inverse = tree(root).walk(reader, Target::All, &mut |_, record| {
                let Record::BlankMapping(global, local) = record else {
                    return Err(SnapshotError::Structure);
                };
                agrees &= rows.binary_search(&(local, global)).is_ok();
                Ok(ControlFlow::Continue(()))
            })?;
            complete(&inverse)?;
            if !agrees {
                return Ok(None);
            }
        }
        Ok(Some(rows))
    }

    /// Compare the complete pinned set, every member, and all blank mappings with
    /// independently selected P3 projections. The resolver supplies each publication's
    /// actual byte extent and its local source. The returned token retains no rank table.
    ///
    /// # Errors
    /// Returns malformed, missing or capacity-limited evidence as an error. A completed
    /// semantic disagreement returns `None`.
    pub fn reconstruct<'p, R: SnapshotRangeInput, T: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        projection: &SnapshotProjection,
        mut resolve: impl FnMut(
            &ShardMember,
        )
            -> Result<Option<(u64, T, &'p SnapshotProjection)>, SnapshotError>,
    ) -> Result<Option<CertifiedShardSet>, SnapshotError> {
        if self.identity.state != *projection.state()
            || self.identity.variant != projection.variant()
        {
            return Err(SnapshotError::Selector);
        }
        let mut global = SourceIndex::new(projection)?;
        if self.identity.dataset != *projection.dataset_digest()
            || self.counts
                != [
                    global.terms.len() as u64,
                    global.quads.len() as u64,
                    global.graphs.len() as u64,
                ]
        {
            return Ok(None);
        }
        for (family, root, count) in [
            (Family::Terms, self.roots.dictionary, self.counts[0]),
            (Family::Graphs, self.roots.graphs, self.counts[2]),
        ] {
            let mut agrees = true;
            let checked = self.family(family, root, count).walk(
                reader,
                Target::All,
                &mut |index, record| {
                    let i = usize::try_from(index).map_err(|_| SnapshotError::Structure)?;
                    agrees &= match record {
                        Record::Term(key) => global.terms.get(i).is_some_and(|(v, _)| *v == key),
                        Record::Graph(id, count) => global.graphs.get(i) == Some(&(id, count)),
                        _ => return Err(SnapshotError::Structure),
                    };
                    Ok(ControlFlow::Continue(()))
                },
            )?;
            complete(&checked)?;
            if !agrees {
                return Ok(None);
            }
        }
        let inventory = self.inventory(reader, NativePattern::default())?;
        if let Some(m) = inventory.missing.first() {
            return Err(if m.capacity {
                SnapshotError::Capacity
            } else {
                SnapshotError::Withheld
            });
        }
        let order = self.roots.order;
        global.quads.sort_unstable_by_key(|&q| order.key(q));
        let mut covered = 0;
        for member in inventory.members {
            let (size, obj, part) = resolve(&member)?.ok_or(SnapshotError::Withheld)?;
            if *part.state() != member.state || part.variant() != self.identity.variant {
                return Err(SnapshotError::Selector);
            }
            let Some(mapping) = self.certified_blanks(reader, &member)? else {
                return Ok(None);
            };
            let agrees = with_member(
                reader,
                &member,
                self.identity.variant,
                Ok(Some((size, obj))),
                |local, layout, _| {
                    let mut expected = SourceIndex::new(part)?;
                    if !layout.matches_source(local, part, &mut expected)? {
                        return Ok(false);
                    }
                    compare_partition(
                        &mut expected,
                        &global,
                        &mapping,
                        order,
                        member.interval.upper,
                        &mut covered,
                    )
                },
            )?;
            if !agrees {
                return Ok(None);
            }
        }
        Ok((covered == global.quads.len()).then_some(CertifiedShardSet(self.identity)))
    }
}
