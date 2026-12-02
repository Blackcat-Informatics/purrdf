// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;

use super::tree::BlockCache;
use super::{NativeAnswer, NativeAnswerGrade, NativeDictionary, NativeTermKey, ScanEvidence};
use crate::v2::fields::{Fields, push};
use crate::v2::snapshot::{SnapshotError, SnapshotRangeInput, SnapshotReader};

#[derive(Clone, Copy)]
enum Match {
    Present(NonZeroU64, u64),
    Absent,
    Incomplete,
}

struct Triple {
    ids: [NonZeroU64; 3],
    count: usize,
    depth: u64,
    absent: bool,
    incomplete: bool,
}

impl NativeDictionary<'_> {
    /// Look up a complete canonical snapshot term, including nested triple components.
    /// A certified component miss excludes every containing triple. The traversal uses
    /// a depth stack and retains deciding pages under the reader's shared range budgets.
    ///
    /// # Errors
    /// Returns invalid term encoding, incorrect certification, transport or allocation failure.
    pub fn lookup_term<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        term: &[u8],
    ) -> Result<NativeAnswer<u64>, SnapshotError> {
        let mut fields = Fields::new(term);
        if !term.starts_with(&[0x84, 4]) {
            let scalar = NativeTermKey::read(&mut fields)?;
            fields.finish()?;
            if matches!(scalar, NativeTermKey::Triple(..)) {
                return Err(SnapshotError::Structure);
            }
            return self.term_rank(reader, scalar);
        }
        let mut cache = BlockCache::default();
        let mut parents: Vec<Triple> = Vec::new();
        let mut evidence = ScanEvidence::default();
        let mut lookup = |key, depth| -> Result<Match, SnapshotError> {
            let answer = self.rank_with_cache(reader, key, Some(&mut cache))?;
            evidence.append(answer.evidence)?;
            Ok(match (answer.grade, answer.rows.as_slice()) {
                (NativeAnswerGrade::Absent, []) => Match::Absent,
                (NativeAnswerGrade::Incomplete, []) => Match::Incomplete,
                (NativeAnswerGrade::Exact, [id]) => {
                    Match::Present(NonZeroU64::new(*id).ok_or(SnapshotError::Structure)?, depth)
                }
                _ => return Err(SnapshotError::Structure),
            })
        };
        let result = 'term: loop {
            let absent = parents.last().is_some_and(|t| t.absent);
            if fields.remaining().starts_with(&[0x84, 4]) {
                fields.record(4)?;
                fields.uint()?;
                push(
                    &mut parents,
                    Triple {
                        ids: [NonZeroU64::MIN; 3],
                        count: 0,
                        depth: 0,
                        absent,
                        incomplete: false,
                    },
                )?;
                continue;
            }
            let scalar = NativeTermKey::read(&mut fields)?;
            if matches!(scalar, NativeTermKey::Triple(..)) {
                return Err(SnapshotError::Structure);
            }
            let mut found = if absent {
                Match::Absent
            } else {
                lookup(scalar, 0)?
            };
            loop {
                let Some(parent) = parents.last_mut() else {
                    break 'term found;
                };
                match found {
                    Match::Present(id, depth) => {
                        parent.ids[parent.count] = id;
                        parent.depth = parent.depth.max(depth);
                    }
                    Match::Incomplete => parent.incomplete = true,
                    Match::Absent => parent.absent = true,
                }
                parent.count += 1;
                if parent.count < 3 {
                    break;
                }
                found = if parent.absent {
                    Match::Absent
                } else if parent.incomplete {
                    Match::Incomplete
                } else {
                    let depth = parent
                        .depth
                        .checked_add(1)
                        .and_then(NonZeroU64::new)
                        .ok_or(SnapshotError::Capacity)?;
                    lookup(NativeTermKey::Triple(depth, parent.ids), depth.get())?
                };
                parents.pop();
            }
        };
        fields.finish()?;
        let mut rows = Vec::new();
        let grade = match result {
            Match::Present(id, _) => {
                push(&mut rows, id.get())?;
                NativeAnswerGrade::Exact
            }
            Match::Absent => {
                // A conclusive component miss makes earlier unavailable siblings immaterial.
                evidence.missing.clear();
                NativeAnswerGrade::Absent
            }
            Match::Incomplete => NativeAnswerGrade::Incomplete,
        };
        Ok(NativeAnswer {
            grade,
            rows,
            evidence,
        })
    }
}
