// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use core::ops::ControlFlow;
use std::collections::hash_map::Entry;
use std::io;

use super::tree::{BlockCache, Record, Target};
use super::{
    BoundedBytes, NativeAnswer, NativeAnswerGrade, NativeDictionary, NativeTermKey, ScanEvidence,
};
use crate::FastMap;
use crate::v2::fields::push;
use crate::v2::snapshot::{SnapshotError, SnapshotRangeInput, SnapshotReader};

enum Resolved {
    Scalar(Vec<u8>),
    Triple([NonZeroU64; 3]),
}

impl NativeDictionary<'_> {
    /// Resolve a rank to its canonical encoded snapshot term, including every triple component.
    /// Shared components are read once per operation. Their repeated output counts toward
    /// `max_bytes`. A partial encoding is discarded when a component or output space is missing.
    ///
    /// # Errors
    /// Returns an incorrect binding, malformed native data, transport or allocation failure.
    pub fn resolve_term<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        rank: NonZeroU64,
        max_bytes: usize,
    ) -> Result<NativeAnswer<Vec<u8>>, SnapshotError> {
        let mut evidence = ScanEvidence::default();
        push(&mut evidence.verified, self.terms.manifest)?;
        if rank.get() > self.terms.count {
            return Ok(NativeAnswer {
                grade: NativeAnswerGrade::Absent,
                rows: Vec::new(),
                evidence,
            });
        }
        let mut cache = BlockCache::for_expansion();
        let mut memo = FastMap::default();
        let mut pending = Vec::new();
        let mut output = Vec::new();
        push(&mut pending, rank)?;
        while let Some(next) = pending.pop() {
            if memo.len() == memo.capacity() && !memo.contains_key(&next) {
                memo.try_reserve(1)?;
            }
            let value = match memo.entry(next) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let mut node = None;
                    let mut limited = false;
                    let checked = self.terms.read(
                        reader,
                        Some(&mut cache),
                        Target::Rank(next.get() - 1),
                        &mut |_, _, value| {
                            let Record::Term(term) = value else {
                                return Err(SnapshotError::Structure);
                            };
                            node = Some(if let NativeTermKey::Triple(_, children) = term {
                                Resolved::Triple(children)
                            } else {
                                let mut bytes = BoundedBytes(Vec::new(), max_bytes - output.len());
                                if let Err(err) = term.write(&mut bytes) {
                                    if err.kind() == io::ErrorKind::FileTooLarge {
                                        limited = true;
                                        return Ok(ControlFlow::Continue(()));
                                    }
                                    return Err(err.into());
                                }
                                Resolved::Scalar(bytes.0)
                            });
                            Ok(ControlFlow::Continue(()))
                        },
                    )?;
                    evidence.append(checked)?;
                    if !evidence.missing.is_empty() || limited {
                        evidence.output_limited = limited;
                        return Ok(NativeAnswer {
                            grade: NativeAnswerGrade::Incomplete,
                            rows: Vec::new(),
                            evidence,
                        });
                    }
                    entry.insert(node.ok_or(SnapshotError::Structure)?)
                }
            };
            let bytes = match value {
                Resolved::Scalar(s) => s.as_slice(),
                Resolved::Triple(_) => &[0x84, 4],
            };
            if bytes.len() > max_bytes - output.len() {
                evidence.output_limited = true;
                return Ok(NativeAnswer {
                    grade: NativeAnswerGrade::Incomplete,
                    rows: Vec::new(),
                    evidence,
                });
            }
            output.try_reserve(bytes.len())?;
            output.extend_from_slice(bytes);
            if let Resolved::Triple(children) = value {
                pending.try_reserve(3)?;
                pending.extend(children.iter().rev().copied());
            }
        }
        let mut rows = Vec::new();
        push(&mut rows, output)?;
        Ok(NativeAnswer {
            grade: NativeAnswerGrade::Exact,
            rows,
            evidence,
        })
    }
}
