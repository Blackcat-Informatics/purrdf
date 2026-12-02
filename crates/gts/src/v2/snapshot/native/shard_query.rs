// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use core::ops::ControlFlow;
use purrdf_lex::allocation::{Admission, Memory};

use super::certify_set::{CertifiedShardSet, with_member};
use super::directory::{MissingShard, ShardMember};
use super::rank_translation::{Lookup, RankTranslator, Side};
use super::shards::NativeShardSet;
use super::tree::{BlockCache, Family, Record};
use super::{NativeAnswerGrade, NativeGraphScope, NativePattern, QuadOrder, ScanEvidence};
use crate::v2::fields::push;
use crate::v2::snapshot::{SnapshotError, SnapshotRangeInput, SnapshotReader};

/// Source-verified global rows, deciding publications and incomplete intervals.
#[derive(Debug)]
pub struct ShardAnswer {
    /// Completeness of this query.
    pub grade: NativeAnswerGrade,
    /// Rows have global subject, predicate, object and graph ranks and the requested ordering.
    pub rows: Vec<[u64; 4]>,
    /// Verified native block digests.
    pub verified: Vec<[u8; 32]>,
    /// Unavailable data that could affect the query.
    pub missing: Vec<MissingShard>,
    /// A verified result exceeded the caller's row limit.
    pub output_limited: bool,
}

impl ShardAnswer {
    pub(super) fn record(
        &mut self,
        checked: ScanEvidence,
        member: &ShardMember,
        publication: Option<[u8; 32]>,
    ) -> Result<bool, SnapshotError> {
        let complete = checked.missing.is_empty();
        // Both manifest pins are recorded when their publications are opened.
        self.verified
            .try_reserve(checked.verified.len().saturating_sub(1))?;
        self.verified.extend(checked.verified.into_iter().skip(1));
        self.missing.try_reserve(checked.missing.len())?;
        self.missing
            .extend(checked.missing.into_iter().map(|m| MissingShard {
                interval: member.interval,
                publication,
                block: Some(m.location),
                capacity: m.capacity,
            }));
        self.output_limited |= checked.output_limited;
        Ok(complete)
    }
}

impl NativeShardSet {
    /// Verify the global pattern over every intersecting pinned member, sharing physical
    /// and decoded budgets across all representations. Returned quads use global ranks.
    ///
    /// # Errors
    /// Returns a wrong selection, invalid membership, identity or referring structure,
    /// or a transport or allocation failure.
    pub fn scan<R: SnapshotRangeInput, T: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        trust: &CertifiedShardSet,
        pattern: NativePattern,
        order: QuadOrder,
        max_rows: usize,
        resolve: impl FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
    ) -> Result<ShardAnswer, SnapshotError> {
        self.scan_rows(
            reader,
            trust,
            pattern,
            order,
            max_rows,
            resolve,
            |rows, row| Ok(push(rows, row)?),
        )
    }

    /// Scan a certified set and admit the returned row buffer through the caller's
    /// live account before growing it. The caller owns this admission until the
    /// buffer is destroyed. Wire and decode work use the range reader's limits.
    ///
    /// # Errors
    /// Returns the same selection and range failures as `scan`, or a storage refusal.
    #[allow(
        clippy::too_many_arguments,
        reason = "the scan takes the same independent inputs as scan plus its output account"
    )]
    pub fn scan_with_row_memory<R: SnapshotRangeInput, T: SnapshotRangeInput, A: Admission>(
        &self,
        reader: &mut SnapshotReader<R>,
        trust: &CertifiedShardSet,
        pattern: NativePattern,
        order: QuadOrder,
        max_rows: usize,
        resolve: impl FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
        output: &mut Memory<'_, A>,
    ) -> Result<ShardAnswer, SnapshotError> {
        self.scan_rows(
            reader,
            trust,
            pattern,
            order,
            max_rows,
            resolve,
            |rows, row| output.push(rows, row).map_err(SnapshotError::Storage),
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "preserve the scan inputs while selecting the output storage provider"
    )]
    fn scan_rows<R: SnapshotRangeInput, T: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        trust: &CertifiedShardSet,
        pattern: NativePattern,
        order: QuadOrder,
        max_rows: usize,
        mut resolve: impl FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
        mut append: impl FnMut(&mut Vec<[u64; 4]>, [u64; 4]) -> Result<(), SnapshotError>,
    ) -> Result<ShardAnswer, SnapshotError> {
        if trust.identity() != self.identity {
            return Err(SnapshotError::Selector);
        }
        let mut initial = ScanEvidence::default();
        let absent = if pattern.excluded_by(self.counts) {
            push(&mut initial.verified, self.identity.manifest)?;
            true
        } else if let NativeGraphScope::Named(graph) = pattern.graph
            && pattern.slots == [None; 3]
        {
            let result = self
                .dictionary(trust)?
                .graph_inventory(reader, Some(graph), 1)?;
            initial = result.evidence;
            result.grade == NativeAnswerGrade::Absent || matches!(result.rows.as_slice(), [(_, 0)])
        } else {
            false
        };
        if absent {
            return Ok(ShardAnswer {
                grade: NativeAnswerGrade::Absent,
                rows: Vec::new(),
                verified: initial.verified,
                missing: Vec::new(),
                output_limited: false,
            });
        }
        let inventory = self.inventory(reader, pattern)?;
        let mut answer = ShardAnswer {
            grade: NativeAnswerGrade::Incomplete,
            rows: Vec::new(),
            verified: inventory.verified,
            missing: inventory.missing,
            output_limited: false,
        };
        if !initial.verified.is_empty() {
            initial
                .verified
                .try_reserve(answer.verified.len().saturating_sub(1))?;
            initial.verified.extend(answer.verified.into_iter().skip(1));
            answer.verified = initial.verified;
        }
        let mut set_cache = BlockCache::default();
        for member in inventory.members {
            let result = with_member(
                reader,
                &member,
                self.identity.variant,
                resolve(&member),
                |local, layout, set| {
                    push(&mut answer.verified, member.manifest)?;
                    let mut translator =
                        RankTranslator::new(set, &mut set_cache, self, &member, layout)?;
                    let first_missing = answer.missing.len();
                    let mut unavailable = false;
                    let mut local_pattern = NativePattern {
                        graph: pattern.graph,
                        ..NativePattern::default()
                    };
                    for (slot, global) in pattern.ranks().into_iter().enumerate() {
                        let Some(id) = global.and_then(NonZeroU64::new) else {
                            continue;
                        };
                        match translator.rank(local, &mut answer, Side::Set, id)? {
                            Lookup::Found(rank) if slot == 3 => {
                                local_pattern.graph = NativeGraphScope::Named(rank);
                            }
                            Lookup::Found(rank) => local_pattern.slots[slot] = Some(rank),
                            Lookup::Absent => {
                                // A bound term missing from a member dictionary excludes every row.
                                answer.missing.truncate(first_missing);
                                return Ok(());
                            }
                            Lookup::Unavailable => unavailable = true,
                        }
                    }
                    if unavailable {
                        return Ok(());
                    }
                    let local_order = layout.preferred_order(local_pattern);
                    let local_slots = local_pattern.ranks();
                    let global_slots = pattern.ranks();
                    let checked = layout
                        .family(Family::Quads(local_order))
                        .ok_or(SnapshotError::Structure)?
                        .read(
                            local,
                            None,
                            local_pattern.bounds(local_order),
                            &mut |local, _, record| {
                                let Record::Quad(local_row) = record else {
                                    return Err(SnapshotError::Structure);
                                };
                                if local_slots
                                    .into_iter()
                                    .zip(local_row)
                                    .any(|(slot, n)| slot.is_some_and(|v| v != n))
                                    || (pattern.graph == NativeGraphScope::NamedOnly
                                        && local_row[3] == 0)
                                {
                                    return Ok(ControlFlow::Continue(()));
                                }
                                let mut row = [0; 4];
                                for (i, local_rank) in local_row.into_iter().enumerate() {
                                    if let Some(bound) = global_slots[i] {
                                        row[i] = bound;
                                    } else if let Some(id) = NonZeroU64::new(local_rank) {
                                        match translator.rank(
                                            local,
                                            &mut answer,
                                            Side::Member,
                                            id,
                                        )? {
                                            Lookup::Found(global) => row[i] = global.get(),
                                            Lookup::Unavailable => {
                                                return Ok(ControlFlow::Continue(()));
                                            }
                                            Lookup::Absent => return Err(SnapshotError::Structure),
                                        }
                                    }
                                }
                                let key = super::ShardBound::Key(self.roots.order.key(row));
                                if key < member.interval.lower || key >= member.interval.upper {
                                    return Err(SnapshotError::Structure);
                                }
                                if answer.rows.len() == max_rows {
                                    return Ok(ControlFlow::Break(()));
                                }
                                append(&mut answer.rows, row)?;
                                Ok(ControlFlow::Continue(()))
                            },
                        )?;
                    answer.record(checked, &member, Some(member.publication))?;
                    Ok(())
                },
            );
            match result {
                Err(e @ (SnapshotError::Withheld | SnapshotError::Capacity)) => push(
                    &mut answer.missing,
                    MissingShard {
                        interval: member.interval,
                        publication: Some(member.publication),
                        block: None,
                        capacity: matches!(e, SnapshotError::Capacity),
                    },
                )?,
                other => other?,
            }
            if answer.output_limited {
                break;
            }
        }
        answer.rows.sort_unstable_by_key(|&q| order.key(q));
        if answer.missing.is_empty() && !answer.output_limited {
            answer.grade = if answer.rows.is_empty() {
                NativeAnswerGrade::Absent
            } else {
                NativeAnswerGrade::Exact
            };
        }
        Ok(answer)
    }
}
