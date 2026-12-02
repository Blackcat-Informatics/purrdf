// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use std::collections::TryReserveError;
use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::{ContentError, Digest, Fields, FrameType, WireError, index_frame_type, push};
use crate::v2::Row;
use crate::v2::rows::graph_name;
use crate::{FastMap, FastSet};

type PackLocation = (Digest, u64, u64);
type GraphName = Option<u64>;
type RunStart = (GraphName, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) struct DirectoryRange {
    pub(in crate::v2) kind: u64,
    pub(in crate::v2) frame: u64,
    pub(in crate::v2) row: u64,
    pub(in crate::v2) count: u128,
}

impl DirectoryRange {
    pub(in crate::v2) fn read(
        fields: &mut Fields<'_>,
        registry: NonZeroU64,
    ) -> Result<Self, ContentError> {
        fields.record(4)?;
        Ok(Self {
            kind: index_frame_type(fields, registry, false)?,
            frame: fields.uint()?,
            row: fields.uint()?,
            count: u128::from(fields.uint()?),
        })
    }
}

#[derive(Debug, Default)]
struct GraphDirectory {
    ranges: FastMap<GraphName, Vec<DirectoryRange>>,
    last: [Option<RunStart>; 4],
}

impl GraphDirectory {
    fn record(
        &mut self,
        rows: impl IntoIterator<Item = Row>,
        frame: u64,
    ) -> Result<(), TryReserveError> {
        for (position, row) in rows.into_iter().enumerate() {
            let (slot, kind, graph) = match row {
                Row::Quad(_, graph) => (0, FrameType::Quads, graph),
                Row::ReifierBinding(_, graph) => (1, FrameType::ReifierBindings, graph),
                Row::Annotation(_, _, graph) => (2, FrameType::Annotations, graph),
                Row::EmptyGraph(graph) => (3, FrameType::EmptyGraphs, Some(graph)),
            };
            if let Some((preceding, index)) = self.last[slot]
                && preceding == graph
            {
                self.ranges
                    .get_mut(&graph)
                    .expect("a run belongs to its recorded graph")[index]
                    .count += 1;
                continue;
            }
            if !self.ranges.contains_key(&graph) {
                self.ranges.try_reserve(1)?;
            }
            let ranges = self.ranges.entry(graph).or_default();
            let index = ranges.len();
            push(
                ranges,
                DirectoryRange {
                    kind: kind as u64,
                    frame,
                    row: position as u64,
                    count: 1,
                },
            )?;
            self.last[slot] = Some((graph, index));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(in crate::v2) struct IndexContent {
    directory: Option<GraphDirectory>,
    pack_members: Option<FastSet<PackLocation>>,
    pub(in crate::v2) predicates: PredicateCounts,
    // Pending rows count only when readable without a later commit.
    pub(in crate::v2) pending_predicates: PredicateCounts,
}

#[derive(Debug, Default)]
pub(in crate::v2) struct PredicateCounts {
    counts: FastMap<u64, u128>,
    total: u128,
}

impl PredicateCounts {
    pub(in crate::v2) fn record(&mut self, predicate: u64) -> Result<(), TryReserveError> {
        if let Some(count) = self.counts.get_mut(&predicate) {
            *count += 1;
        } else {
            self.counts.try_reserve(1)?;
            self.counts.insert(predicate, 1);
        }
        // At most one u64 row count per u64 frame position contributes.
        self.total += 1;
        Ok(())
    }

    pub(in crate::v2) fn clear(&mut self) {
        if self.total != 0 {
            self.counts.clear();
            self.total = 0;
        }
    }
}

impl Default for IndexContent {
    fn default() -> Self {
        Self {
            directory: Some(GraphDirectory::default()),
            pack_members: Some(FastSet::default()),
            predicates: PredicateCounts::default(),
            pending_predicates: PredicateCounts::default(),
        }
    }
}

impl IndexContent {
    pub(super) fn predicate_rows(&self, predicate: u64) -> u128 {
        self.predicates.counts.get(&predicate).copied().unwrap_or(0)
            + self
                .pending_predicates
                .counts
                .get(&predicate)
                .copied()
                .unwrap_or(0)
    }

    pub(super) fn total_predicate_rows(&self) -> u128 {
        self.predicates.total + self.pending_predicates.total
    }

    pub(in crate::v2) fn opaque_frame(&mut self, kind: Option<FrameType>) {
        match kind {
            Some(
                FrameType::Quads
                | FrameType::ReifierBindings
                | FrameType::Annotations
                | FrameType::EmptyGraphs,
            ) => self.directory = None,
            Some(FrameType::Pack) => self.pack_members = None,
            _ => {}
        }
    }

    pub(in crate::v2) fn record_rows(
        &mut self,
        rows: impl IntoIterator<Item = Row>,
        frame: u64,
    ) -> Result<(), TryReserveError> {
        if let Some(directory) = &mut self.directory {
            directory.record(rows, frame)?;
        }
        Ok(())
    }

    pub(in crate::v2) fn record_unit(
        &mut self,
        digest: Digest,
        frame: u64,
        member: usize,
    ) -> Result<(), TryReserveError> {
        if let Some(members) = &mut self.pack_members {
            members.try_reserve(1)?;
            members.insert((digest, frame, member as u64));
        }
        Ok(())
    }

    pub(in crate::v2) fn write_directory(&self, output: &mut impl Write) -> io::Result<()> {
        let directory = self.written_directory()?;
        let mut graphs = Vec::new();
        graphs
            .try_reserve_exact(directory.ranges.len())
            .map_err(io::Error::other)?;
        graphs.extend(directory.ranges.iter());
        graphs.sort_unstable_by_key(|(graph, _)| **graph);
        head::write_head(output, head::ARRAY, graphs.len() as u64)?;
        for (&graph, runs) in graphs {
            head::write_head(output, head::ARRAY, 2)?;
            super::super::fields::write_option(output, graph, |output, id| {
                head::write_head(output, head::UNSIGNED, id)
            })?;
            head::write_head(output, head::ARRAY, runs.len() as u64)?;
            for run in runs {
                head::write_head(output, head::ARRAY, 4)?;
                let count = u64::try_from(run.count).map_err(io::Error::other)?;
                for value in [run.kind, run.frame, run.row, count] {
                    head::write_head(output, head::UNSIGNED, value)?;
                }
            }
        }
        Ok(())
    }

    pub(in crate::v2) fn write_statistics(
        &self,
        output: &mut impl Write,
        counts: [u64; 3],
    ) -> io::Result<()> {
        let mut predicates = Vec::new();
        predicates
            .try_reserve_exact(self.predicates.counts.len())
            .map_err(io::Error::other)?;
        predicates.extend(self.predicates.counts.iter());
        predicates.sort_unstable_by_key(|(predicate, _)| **predicate);
        head::write_head(output, head::ARRAY, 4)?;
        for count in counts {
            head::write_head(output, head::UNSIGNED, count)?;
        }
        head::write_head(output, head::ARRAY, predicates.len() as u64)?;
        for (&predicate, &count) in predicates {
            head::write_head(output, head::ARRAY, 2)?;
            head::write_head(output, head::UNSIGNED, predicate)?;
            head::write_head(
                output,
                head::UNSIGNED,
                u64::try_from(count).map_err(io::Error::other)?,
            )?;
        }
        Ok(())
    }

    pub(in crate::v2) fn write_pack_members(&self, output: &mut impl Write) -> io::Result<()> {
        let members = self
            .pack_members
            .as_ref()
            .ok_or_else(|| io::Error::other("GTS pack observations are incomplete"))?;
        let mut sorted: Vec<&PackLocation> = Vec::new();
        sorted
            .try_reserve_exact(members.len())
            .map_err(io::Error::other)?;
        sorted.extend(members);
        sorted.sort_unstable();
        write_member_table(output, sorted.into_iter())
    }

    fn written_directory(&self) -> io::Result<&GraphDirectory> {
        self.directory
            .as_ref()
            .ok_or_else(|| io::Error::other("GTS row observations are incomplete"))
    }
}

pub(super) fn check_graph_directory(
    fields: &mut Fields<'_>,
    registry: NonZeroU64,
    history: Option<&IndexContent>,
) -> Result<Option<bool>, ContentError> {
    let directory = history.and_then(|history| history.directory.as_ref());
    let count = fields.array()?;
    let mut matches = directory.is_some_and(|directory| count == directory.ranges.len() as u64);
    let mut last_graph = None;
    for _ in 0..count {
        let (graph, count) = read_graph_entry(fields, registry)?;
        matches &= last_graph.is_none_or(|last| last < graph);
        last_graph = Some(graph);
        let expected = directory.and_then(|directory| directory.ranges.get(&graph));
        matches &= expected.is_some_and(|ranges| count == ranges.len() as u64);
        let mut runs = expected.into_iter().flatten();
        for _ in 0..count {
            let observed = DirectoryRange::read(fields, registry)?;
            matches &= runs.next() == Some(&observed);
        }
    }
    Ok(directory.map(|_| matches))
}

pub(in crate::v2) fn write_member_table<'a>(
    output: &mut impl Write,
    sorted: impl ExactSizeIterator<Item = &'a PackLocation>,
) -> io::Result<()> {
    head::write_head(output, head::ARRAY, sorted.len() as u64)?;
    for (digest, frame, member) in sorted {
        head::write_head(output, head::ARRAY, 3)?;
        head::write_bytes(output, digest)?;
        head::write_head(output, head::UNSIGNED, *frame)?;
        head::write_head(output, head::UNSIGNED, *member)?;
    }
    Ok(())
}

pub(super) fn check_pack_members(
    fields: &mut Fields<'_>,
    history: Option<&IndexContent>,
) -> Result<Option<bool>, WireError> {
    let members = history.and_then(|history| history.pack_members.as_ref());
    let count = fields.array()?;
    let mut matches = members.is_some_and(|members| count == members.len() as u64);
    let mut previous = None;
    for _ in 0..count {
        let location = read_pack_member(fields)?;
        matches &= previous.is_none_or(|previous| previous < location)
            && members.is_some_and(|members| members.contains(&location));
        previous = Some(location);
    }
    Ok(members.map(|_| matches))
}

pub(in crate::v2) fn read_graph_entry(
    fields: &mut Fields<'_>,
    registry: NonZeroU64,
) -> Result<(GraphName, u64), ContentError> {
    fields.record(2)?;
    Ok((graph_name(fields, registry)?, fields.array()?))
}

pub(in crate::v2) fn read_pack_member(fields: &mut Fields<'_>) -> Result<PackLocation, WireError> {
    fields.record(3)?;
    Ok((*fields.fixed_bytes()?, fields.uint()?, fields.uint()?))
}
