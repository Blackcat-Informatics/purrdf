// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{
    BoundedBytes, Child, NativePacking, SnapshotError, SnapshotLocation, SnapshotWriter,
    frame_error,
};
use crate::v2::fields::push;
use crate::v2::parity::RecordingWriter;
use purrdf_lex::cbor::head::{self, ARRAY, UNSIGNED};
use std::io::{self, Write};

#[derive(Default)]
struct Level<'a> {
    children: Vec<Child<'a>>,
    // Complete child records, counting each backward distance at its maximum nine bytes.
    maximum: u128,
}

impl<'a> Level<'a> {
    fn add(&mut self, child: Child<'a>, maximum: u128) -> Result<(), SnapshotError> {
        push(&mut self.children, child)?;
        self.maximum += maximum;
        Ok(())
    }

    /// The children at one height are emitted in increasing physical order.
    /// Four binary searches recover the exact aggregate CBOR width of their distances.
    fn current_bytes(&self, parent: u64) -> u128 {
        let mut bytes = self.maximum - 8 * self.children.len() as u128;
        for (limit, extra) in [(23, 1), (255, 1), (65_535, 2), (u64::from(u32::MAX), 4)] {
            let first = parent.saturating_sub(limit);
            let n = self.children.partition_point(|c| c.location.start < first);
            bytes += n as u128 * extra;
        }
        bytes
    }

    fn emit<W: Write>(
        &mut self,
        writer: &mut SnapshotWriter<W>,
        page: &mut BoundedBytes,
        id: u8,
        height: usize,
    ) -> Result<Child<'a>, SnapshotError> {
        if height > 64 {
            return Err(SnapshotError::Capacity);
        }
        let first = *self.children.first().ok_or(SnapshotError::Structure)?;
        page.0.clear();
        page.write_all(&[0x84, 2, id]).map_err(frame_error)?;
        head::write_head(page, UNSIGNED, height as u64).map_err(frame_error)?;
        head::write_head(page, ARRAY, self.children.len() as u64).map_err(frame_error)?;
        let parent = writer.position();
        for &child in &self.children {
            child.write(page, parent).map_err(frame_error)?;
        }
        let location = writer.append_block(&page.0)?;
        self.children.clear();
        self.maximum = 0;
        Ok(Child { location, ..first })
    }
}

/// One incomplete directory per height. Each full directory immediately supplies
/// its own parent with one summary, so leaf count never sizes the retained frontier.
pub(super) struct Directories<'a> {
    id: u8,
    packing: NativePacking,
    hard: usize,
    levels: Vec<Level<'a>>,
}

impl<'a> Directories<'a> {
    pub(super) fn new(id: u8, packing: NativePacking, hard: usize) -> Self {
        Self {
            id,
            packing,
            hard,
            levels: Vec::new(),
        }
    }

    pub(super) fn add<W: Write>(
        &mut self,
        writer: &mut SnapshotWriter<W>,
        page: &mut BoundedBytes,
        mut level: usize,
        mut child: Child<'a>,
    ) -> Result<(), SnapshotError> {
        loop {
            if self.levels.len() == level {
                push(&mut self.levels, Level::default())?;
            }
            let group = &mut self.levels[level];
            let parent = writer.position();
            let mut current = 0;
            child.write(
                &mut RecordingWriter {
                    sink: &mut io::sink(),
                    recorder: None,
                    length: Some(&mut current),
                },
                parent,
            )?;
            let current = u128::from(current);
            let maximum = current + 9 - head::head_len(parent - child.location.start) as u128;
            let n = group.children.len();
            let height = level + 1;
            let header =
                5 + head::head_len(height as u64) as u128 + head::head_len(n as u64 + 1) as u128;
            let future = header + group.maximum + maximum;
            let limit = if n < 2 {
                self.hard
            } else {
                self.hard.min(self.packing.target_bytes)
            };
            if n > 0
                && future > limit as u128
                && header + group.current_bytes(parent) + current > limit as u128
            {
                // This child begins the next directory. A non-root page may have a single
                // child when two complete records exceed the hard bound.
                let previous = group.emit(writer, page, self.id, height)?;
                group.add(child, maximum)?;
                child = previous;
            } else {
                group.add(child, maximum)?;
                if group.children.len() < self.packing.fanout
                    && (n == 0 || future <= self.hard as u128)
                {
                    return Ok(());
                }
                // An address can get wider while other levels are emitted. A group
                // that fits now but could exceed the hard limit must be emitted now.
                child = group.emit(writer, page, self.id, height)?;
            }
            level += 1;
        }
    }

    pub(super) fn finish<W: Write>(
        mut self,
        writer: &mut SnapshotWriter<W>,
        page: &mut BoundedBytes,
    ) -> Result<SnapshotLocation, SnapshotError> {
        let mut level = 0;
        while level < self.levels.len() {
            let last = level + 1 == self.levels.len();
            let group = &mut self.levels[level];
            if !group.children.is_empty() {
                // Reuse a lone completed subtree as the root. An interior root always branches.
                if last && group.children.len() == 1 {
                    return Ok(group.children[0].location);
                }
                let parent = group.emit(writer, page, self.id, level + 1)?;
                self.add(writer, page, level + 1, parent)?;
            }
            level += 1;
        }
        Err(SnapshotError::Structure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::snapshot::native::tree::Key;

    #[test]
    fn a_directory_fitting_only_at_its_current_distance_is_emitted_in_time() {
        fn write(hard: usize, later_frames: usize) -> Result<SnapshotLocation, SnapshotError> {
            let mut writer = SnapshotWriter::new(io::sink(), 0, hard as u64)?;
            let mut directories = Directories::new(1, NativePacking::default(), hard);
            let mut scratch = BoundedBytes(Vec::new(), hard - 2);
            for id in [1, 2] {
                let location = writer.append_block(&[0x83, 3, 1, 0x81, 0x82, id as u8, 0])?;
                directories.add(
                    &mut writer,
                    &mut scratch,
                    0,
                    Child {
                        first: id - 1,
                        key: Key::Graph(id),
                        location,
                    },
                )?;
            }
            for _ in 0..later_frames {
                writer.append_block(&[0x83, 3, 1, 0x80])?;
            }
            directories.finish(&mut writer, &mut scratch)
        }
        let exact = usize::try_from(write(4096, 0).unwrap().decoded).unwrap();
        assert_eq!(write(exact, 4).unwrap().decoded as usize, exact);
        assert!(matches!(write(exact - 1, 4), Err(SnapshotError::Capacity)));
    }

    #[test]
    fn pending_directory_summaries_grow_with_tree_height() {
        let packing = NativePacking {
            fanout: 4,
            ..NativePacking::default()
        };
        for (pages, height) in [(64, 3), (4096, 6)] {
            let mut writer = SnapshotWriter::new(io::sink(), 0, 4096).unwrap();
            let mut directories = Directories::new(1, packing, 4096);
            let mut scratch = BoundedBytes(Vec::new(), 4094);
            let mut peak = 0;
            for ordinal in 0..pages {
                scratch.0.clear();
                scratch.write_all(&[0x83, 3, 1, 0x81, 0x82]).unwrap();
                head::write_head(&mut scratch, UNSIGNED, ordinal + 1).unwrap();
                scratch.write_all(&[0]).unwrap();
                let location = writer.append_block(&scratch.0).unwrap();
                directories
                    .add(
                        &mut writer,
                        &mut scratch,
                        0,
                        Child {
                            first: ordinal,
                            key: Key::Graph(ordinal + 1),
                            location,
                        },
                    )
                    .unwrap();
                peak = peak.max(
                    directories
                        .levels
                        .iter()
                        .map(|g| g.children.len())
                        .sum::<usize>(),
                );
            }
            assert!(
                peak <= height * (packing.fanout - 1),
                "{pages} pages retained {peak} child summaries"
            );
            assert_eq!(directories.levels.len(), height + 1);
            let reserved: usize = directories
                .levels
                .iter()
                .map(|g| g.children.capacity())
                .sum();
            assert!(
                reserved <= 2 * packing.fanout * (height + 1),
                "{pages} pages kept storage for {reserved} child summaries"
            );
            let root = directories.finish(&mut writer, &mut scratch).unwrap();
            assert_eq!(root.start + root.encoded, writer.position());
        }
    }
}
