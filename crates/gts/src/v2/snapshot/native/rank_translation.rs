// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use core::ops::ControlFlow;

use super::directory::ShardMember;
use super::shard_query::ShardAnswer;
use super::shards::NativeShardSet;
use super::tree::{BlockCache, Family, FamilyTree, Key, Record, ScanEvidence, Target};
use super::{BoundedBytes, NativeManifest, NativeTermKey};
use crate::FastMap;
use crate::v2::fields::{Fields, push};
use crate::v2::snapshot::{SnapshotError, SnapshotRangeInput, SnapshotReader};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lookup<T> {
    Found(T),
    Absent,
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    Set,
    Member,
}

impl Side {
    const fn other(self) -> Self {
        match self {
            Self::Set => Self::Member,
            Self::Member => Self::Set,
        }
    }
}

enum Task {
    Visit(NonZeroU64),
    Triple {
        id: NonZeroU64,
        depth: NonZeroU64,
        components: [NonZeroU64; 3],
    },
}

struct Paths<'a, 'm, R> {
    set: &'a mut SnapshotReader<R>,
    set_cache: &'a mut BlockCache,
    member_cache: BlockCache,
    member: &'m ShardMember,
    terms: [FamilyTree<'m>; 2],
    manifest: &'m NativeShardSet,
}

impl<R: SnapshotRangeInput> Paths<'_, '_, R> {
    fn walk<T: SnapshotRangeInput>(
        &mut self,
        local: &mut SnapshotReader<T>,
        side: Side,
        tree: FamilyTree<'_>,
        target: Target<'_>,
        mut visit: impl FnMut(u64, Record<'_>) -> Result<ControlFlow<()>, SnapshotError>,
    ) -> Result<ScanEvidence, SnapshotError> {
        match side {
            Side::Member => tree.read(
                local,
                Some(&mut self.member_cache),
                target,
                &mut |_, i, r| visit(i, r),
            ),
            Side::Set => {
                self.set.continue_from(local);
                let result = tree.read(self.set, Some(self.set_cache), target, &mut |_, i, r| {
                    visit(i, r)
                });
                local.continue_from(self.set);
                result
            }
        }
    }

    fn locate<T: SnapshotRangeInput>(
        &mut self,
        local: &mut SnapshotReader<T>,
        answer: &mut ShardAnswer,
        side: Side,
        key: NativeTermKey<'_>,
    ) -> Result<Lookup<NonZeroU64>, SnapshotError> {
        let key = Key::Term(key);
        let mut result = Lookup::Absent;
        let checked = self.walk(
            local,
            side,
            self.terms[side as usize],
            Target::Keys(key, key),
            |i, _| {
                result = Lookup::Found(NonZeroU64::new(i + 1).ok_or(SnapshotError::Structure)?);
                Ok(ControlFlow::Continue(()))
            },
        )?;
        if !answer.record(
            checked,
            self.member,
            (side == Side::Member).then_some(self.member.publication),
        )? {
            result = Lookup::Unavailable;
        }
        Ok(result)
    }

    fn blank<T: SnapshotRangeInput>(
        &mut self,
        local: &mut SnapshotReader<T>,
        answer: &mut ShardAnswer,
        source: Side,
        position: u64,
    ) -> Result<Lookup<u64>, SnapshotError> {
        let Some(map) = self.member.mapping else {
            return Ok(Lookup::Absent);
        };
        let key = Key::Graph(position);
        let (root, target) = match (source, map.inverse) {
            (Side::Member, _) => (map.forward, Target::Keys(key, key)),
            (Side::Set, Some(inverse)) => (inverse, Target::Keys(key, key)),
            (Side::Set, None) => (map.forward, Target::All),
        };
        let tree = self.manifest.family(Family::BlankMap, root, map.count);
        let mut result = Lookup::Absent;
        let mut checked = self.walk(local, Side::Set, tree, target, |_, r| {
            let Record::BlankMapping(a, b) = r else {
                return Err(SnapshotError::Structure);
            };
            let (from, to) = if matches!(target, Target::All) {
                (b, a)
            } else {
                (a, b)
            };
            if from == position {
                result = Lookup::Found(to);
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        })?;
        if matches!(result, Lookup::Found(_)) {
            // Independent certification proved injectivity. A verified inverse witness
            // settles the lookup even when another map subtree was unavailable.
            checked.missing.clear();
            checked.output_limited = false;
        }
        if !answer.record(checked, self.member, None)? {
            result = Lookup::Unavailable;
        }
        Ok(result)
    }
}

/// Translate only the deciding compact keys between two independently ranked dictionaries.
pub(super) struct RankTranslator<'a, 'm, R> {
    paths: Paths<'a, 'm, R>,
    known: [FastMap<NonZeroU64, Lookup<NonZeroU64>>; 2],
    scratch: BoundedBytes,
    pending: Vec<Task>,
}

impl<'a, 'm, R: SnapshotRangeInput> RankTranslator<'a, 'm, R> {
    pub(super) fn new(
        set: &'a mut SnapshotReader<R>,
        set_cache: &'a mut BlockCache,
        manifest: &'m NativeShardSet,
        member: &'m ShardMember,
        layout: &'m NativeManifest<'_>,
    ) -> Result<Self, SnapshotError> {
        let limit = usize::try_from(set.limits.decoded).unwrap_or(usize::MAX);
        Ok(Self {
            paths: Paths {
                set,
                set_cache,
                member_cache: BlockCache::default(),
                member,
                terms: [
                    manifest.family(Family::Terms, manifest.roots.dictionary, manifest.counts[0]),
                    layout
                        .family(Family::Terms)
                        .ok_or(SnapshotError::Structure)?,
                ],
                manifest,
            },
            known: Default::default(),
            scratch: BoundedBytes(Vec::new(), limit),
            pending: Vec::new(),
        })
    }

    fn remember(
        &mut self,
        side: Side,
        id: NonZeroU64,
        translated: Lookup<NonZeroU64>,
    ) -> Result<(), SnapshotError> {
        if translated == Lookup::Absent && side == Side::Member {
            // Every term in a certified member has a global equivalent.
            return Err(SnapshotError::Structure);
        }
        let forward = &mut self.known[side as usize];
        forward.try_reserve(1)?;
        forward.insert(id, translated);
        if let Lookup::Found(other) = translated {
            let reverse = &mut self.known[side.other() as usize];
            reverse.try_reserve(1)?;
            reverse.insert(other, Lookup::Found(id));
        }
        Ok(())
    }

    pub(super) fn rank<T: SnapshotRangeInput>(
        &mut self,
        local: &mut SnapshotReader<T>,
        answer: &mut ShardAnswer,
        side: Side,
        rank: NonZeroU64,
    ) -> Result<Lookup<NonZeroU64>, SnapshotError> {
        let mut task = Some(Task::Visit(rank));
        while let Some(current) = task.take().or_else(|| self.pending.pop()) {
            let id = match current {
                Task::Visit(id) | Task::Triple { id, .. } => id,
            };
            if self.known[side as usize].contains_key(&id) {
                continue;
            }
            let key = match current {
                Task::Visit(_) => {
                    self.scratch.0.clear();
                    let tree = self.paths.terms[side as usize];
                    let checked = self.paths.walk(
                        local,
                        side,
                        tree,
                        Target::Rank(id.get() - 1),
                        |_, r| {
                            let Record::Term(k) = r else {
                                return Err(SnapshotError::Structure);
                            };
                            k.write(&mut self.scratch)?;
                            Ok(ControlFlow::Continue(()))
                        },
                    )?;
                    if !answer.record(
                        checked,
                        self.paths.member,
                        (side == Side::Member).then_some(self.paths.member.publication),
                    )? {
                        self.remember(side, id, Lookup::Unavailable)?;
                        continue;
                    }
                    let mut f = Fields::new(&self.scratch.0);
                    match NativeTermKey::read(&mut f)? {
                        NativeTermKey::Triple(depth, components) => {
                            push(
                                &mut self.pending,
                                Task::Triple {
                                    id,
                                    depth,
                                    components,
                                },
                            )?;
                            for component in components.into_iter().rev() {
                                push(&mut self.pending, Task::Visit(component))?;
                            }
                            continue;
                        }
                        NativeTermKey::Blank(n) => {
                            match self.paths.blank(local, answer, side, n)? {
                                Lookup::Found(other) => NativeTermKey::Blank(other),
                                Lookup::Absent => {
                                    self.remember(side, id, Lookup::Absent)?;
                                    continue;
                                }
                                Lookup::Unavailable => {
                                    self.remember(side, id, Lookup::Unavailable)?;
                                    continue;
                                }
                            }
                        }
                        scalar => scalar,
                    }
                }
                Task::Triple {
                    depth, components, ..
                } => {
                    let mut ids = [NonZeroU64::MIN; 3];
                    let mut missing = false;
                    let mut absent = false;
                    for (slot, child) in ids.iter_mut().zip(components) {
                        match self.known[side as usize]
                            .get(&child)
                            .ok_or(SnapshotError::Structure)?
                        {
                            Lookup::Found(n) => *slot = *n,
                            Lookup::Absent => absent = true,
                            Lookup::Unavailable => missing = true,
                        }
                    }
                    if absent || missing {
                        self.remember(
                            side,
                            id,
                            if absent {
                                Lookup::Absent
                            } else {
                                Lookup::Unavailable
                            },
                        )?;
                        continue;
                    }
                    NativeTermKey::Triple(depth, ids)
                }
            };
            let translated = self.paths.locate(local, answer, side.other(), key)?;
            self.remember(side, id, translated)?;
        }
        self.known[side as usize]
            .get(&rank)
            .copied()
            .ok_or(SnapshotError::Structure)
    }
}
