// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Compare canonical runtime ledgers without rendering them.

use super::{
    LossDetail, LossEntry, LossGraphName, LossLedger, LossPathStep, LossSite, LossSubject,
    LossTerm, LossValue,
};
use crate::ir::{Nested, try_fold_nested_with_memory};
use purrdf_hash::error::ErrorValue;
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use std::borrow::Cow;

/// The first differing entry in canonical ledger order. A missing entry
/// indicates the original ledger ended at this position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LossDifference {
    /// Zero-based canonical position.
    pub index: usize,
    /// Entry count in the expected ledger.
    pub expected_len: usize,
    /// Entry count in the observed ledger.
    pub actual_len: usize,
    /// Original expected entry, if present.
    pub expected: Option<Box<LossEntry>>,
    /// Original observed entry, if present.
    pub actual: Option<Box<LossEntry>>,
}

impl purrdf_hash::error::StructuredError for LossDifference {
    purrdf_hash::error_visit! {
        @record self {index,expected_len,actual_len,expected,actual}=>"loss-entry-mismatch"{
            "index"=>Unsigned(self.index as u128),
            "expected_len"=>Unsigned(self.expected_len as u128),
            "actual_len"=>Unsigned(self.actual_len as u128),
            "expected"=>Value(self.expected.as_deref().map_or(ErrorValue::Absent,|entry|ErrorValue::Record(entry))),
            "actual"=>Value(self.actual.as_deref().map_or(ErrorValue::Absent,|entry|ErrorValue::Record(entry))),
        }
    }
}

impl LossEntry {
    pub(super) fn canonical_cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            &self.from,
            &self.to,
            &self.code,
            &self.site,
            &self.subject,
            &self.detail,
        )
            .cmp(&(
                &other.from,
                &other.to,
                &other.code,
                &other.site,
                &other.subject,
                &other.detail,
            ))
    }
}

impl LossLedger {
    fn ordered<'a>(
        &'a self,
        memory: &mut Memory<'_, Resident>,
    ) -> Result<Vec<(usize, &'a LossEntry)>, StorageError> {
        let mut entries = memory.collect(self.entries().iter().enumerate())?;
        entries.sort_unstable_by(|(i, left), (j, right)| {
            left.canonical_cmp(right).then_with(|| i.cmp(j))
        });
        Ok(entries)
    }

    /// Compare entries in the same order as [`Self::render_json`], preserving
    /// insertion order between entries with equal sort keys. The result owns
    /// both differing entries independently of their source ledgers.
    ///
    /// # Errors
    /// Returns a storage refusal when ordering or retaining the entries fails.
    pub fn first_difference(&self, other: &Self) -> Result<Option<LossDifference>, StorageError> {
        if self == other {
            return Ok(None);
        }
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let expected = self.ordered(&mut memory)?;
        let actual = other.ordered(&mut memory)?;
        for index in 0..expected.len().max(actual.len()) {
            let left = expected.get(index).map(|(_, entry)| *entry);
            let right = actual.get(index).map(|(_, entry)| *entry);
            if left != right {
                return Ok(Some(LossDifference {
                    index,
                    expected_len: expected.len(),
                    actual_len: actual.len(),
                    expected: left.map(|e| retain(e, &mut memory)).transpose()?,
                    actual: right.map(|e| retain(e, &mut memory)).transpose()?,
                }));
            }
        }
        Ok(None)
    }
}

#[allow(
    clippy::ptr_arg,
    reason = "retain static borrows without allocating and copy only owned text"
)]
fn text(
    value: &Cow<'static, str>,
    memory: &mut Memory<'_, Resident>,
) -> Result<Cow<'static, str>, StorageError> {
    match value {
        Cow::Borrowed(text) => Ok(Cow::Borrowed(text)),
        Cow::Owned(text) => memory.string(text).map(Cow::Owned),
    }
}
fn optional(
    value: Option<&str>,
    memory: &mut Memory<'_, Resident>,
) -> Result<Option<String>, StorageError> {
    value.map(|text| memory.string(text)).transpose()
}
fn graph(
    value: &LossGraphName,
    memory: &mut Memory<'_, Resident>,
) -> Result<LossGraphName, StorageError> {
    Ok(match value {
        LossGraphName::Default => LossGraphName::Default,
        LossGraphName::Iri(iri) => LossGraphName::Iri(memory.string(iri)?),
        LossGraphName::Blank { label, scope } => LossGraphName::Blank {
            label: memory.string(label)?,
            scope: optional(scope.as_deref(), memory)?,
        },
    })
}
fn term(value: &LossTerm, memory: &mut Memory<'_, Resident>) -> Result<LossTerm, StorageError> {
    try_fold_nested_with_memory(
        value,
        &mut (),
        |(), value, memory| {
            Ok(Nested::Leaf(match value {
                LossTerm::Iri(iri) => LossTerm::Iri(memory.string(iri)?),
                LossTerm::Blank { label, scope } => LossTerm::Blank {
                    label: memory.string(label)?,
                    scope: optional(scope.as_deref(), memory)?,
                },
                LossTerm::Literal {
                    lexical,
                    datatype,
                    language,
                    direction,
                } => LossTerm::Literal {
                    lexical: memory.string(lexical)?,
                    datatype: memory.string(datatype)?,
                    language: optional(language.as_deref(), memory)?,
                    direction: *direction,
                },
                LossTerm::Indexed(index) => LossTerm::Indexed(*index),
                LossTerm::Triple {
                    subject,
                    predicate,
                    object,
                } => return Ok(Nested::Triple(subject, predicate, object)),
            }))
        },
        |(), _, subject, predicate, object, memory| {
            Ok(LossTerm::Triple {
                subject: memory.boxed(subject)?,
                predicate: memory.boxed(predicate)?,
                object: memory.boxed(object)?,
            })
        },
        |(), answer, _| drop(answer),
        |cause, _| cause,
        memory,
    )
}
fn subject(
    value: &LossSubject,
    memory: &mut Memory<'_, Resident>,
) -> Result<LossSubject, StorageError> {
    Ok(match value {
        LossSubject::Absent => LossSubject::Absent,
        LossSubject::Term(value) => LossSubject::Term(term(value, memory)?),
        LossSubject::Graph(value) => LossSubject::Graph(graph(value, memory)?),
        LossSubject::Row { kind, digest } => LossSubject::Row {
            kind: memory.string(kind)?,
            digest: *digest,
        },
        LossSubject::Resource { kind, identifier } => LossSubject::Resource {
            kind: memory.string(kind)?,
            identifier: memory.string(identifier)?,
        },
        LossSubject::Pointer(tokens) => {
            let mut copy = Vec::new();
            memory.reserve(&mut copy, tokens.len())?;
            for token in tokens {
                copy.push(memory.string(token)?);
            }
            LossSubject::Pointer(copy)
        }
        LossSubject::Path(steps) => {
            let mut copy = Vec::new();
            memory.reserve(&mut copy, steps.len())?;
            for step in steps {
                copy.push(match step {
                    LossPathStep::Element { name, position } => LossPathStep::Element {
                        name: memory.string(name)?,
                        position: *position,
                    },
                    LossPathStep::Attribute { name } => LossPathStep::Attribute {
                        name: memory.string(name)?,
                    },
                });
            }
            LossSubject::Path(copy)
        }
    })
}

fn retain(
    entry: &LossEntry,
    memory: &mut Memory<'_, Resident>,
) -> Result<Box<LossEntry>, StorageError> {
    let mut detail = Vec::new();
    memory.reserve(&mut detail, entry.detail.len())?;
    for item in &entry.detail {
        let value = match &item.value {
            LossValue::Count(count) => LossValue::Count(*count),
            LossValue::Identifier(id) => LossValue::Identifier(memory.string(id)?),
            LossValue::Term(value) => LossValue::Term(term(value, memory)?),
            LossValue::Graph(value) => LossValue::Graph(graph(value, memory)?),
        };
        detail.push(LossDetail {
            name: text(&item.name, memory)?,
            value,
        });
    }
    let site = match &entry.site {
        LossSite::Unspecified => LossSite::Unspecified,
        LossSite::Document { path, line, column } => LossSite::Document {
            path: optional(path.as_deref(), memory)?,
            line: *line,
            column: *column,
        },
        LossSite::Stage { name } => LossSite::Stage {
            name: memory.string(name)?,
        },
        LossSite::Gts {
            segment,
            frame,
            term,
            quad,
            reifier,
        } => LossSite::Gts {
            segment: *segment,
            frame: *frame,
            term: *term,
            quad: *quad,
            reifier: *reifier,
        },
    };
    let entry = LossEntry {
        code: text(&entry.code, memory)?,
        from: text(&entry.from, memory)?,
        to: text(&entry.to, memory)?,
        note: text(&entry.note, memory)?,
        site,
        subject: subject(&entry.subject, memory)?,
        detail,
    };
    memory.boxed(entry)
}
