// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;

use purrdf_core::{BlankScope, RdfTextDirection, TermGuard, TermRef, TermValue};
use purrdf_gts::v2::snapshot::native::{
    NativeDictionary, NativeLiteralForm, NativeTermKey, ShardMember,
};
use purrdf_gts::v2::snapshot::{SnapshotError, SnapshotRangeInput, SnapshotReader};
use purrdf_hash::hex;
use purrdf_iri::vocab::rdf;

use super::{
    Account, Grant, Id, ShardDatasetView, ShardQueryError, ShardTermId, StrictShardProjection,
    complete,
};

/// One resolved term, retaining its admitted lexical bytes for the lifetime of the guard.
#[derive(Debug)]
pub struct ShardTermGuard {
    value: Value,
    _storage: Grant,
}

#[derive(Debug)]
enum Value {
    Iri(String),
    Blank(String),
    Literal {
        lexical: String,
        datatype: ShardTermId,
        language: Option<String>,
        direction: Option<RdfTextDirection>,
    },
    Triple([ShardTermId; 3]),
}

impl TermGuard<ShardTermId> for ShardTermGuard {
    fn term(&self) -> TermRef<'_, ShardTermId> {
        match &self.value {
            Value::Iri(s) => TermRef::Iri(s),
            Value::Blank(label) => TermRef::Blank {
                label,
                scope: BlankScope::DEFAULT,
            },
            Value::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => TermRef::Literal {
                lexical,
                datatype: *datatype,
                language: language.as_deref(),
                direction: *direction,
            },
            Value::Triple([s, p, o]) => TermRef::Triple {
                s: *s,
                p: *p,
                o: *o,
            },
        }
    }
}

impl StrictShardProjection {
    fn guard_term(
        &self,
        key: NativeTermKey<'_>,
        mut storage: Grant,
    ) -> Result<ShardTermGuard, ShardQueryError> {
        let mut memory = storage.memory();
        let value = match key {
            NativeTermKey::Iri(text) => Value::Iri(memory.string(text)?),
            NativeTermKey::Blank(position) => {
                let mut label = String::new();
                memory.reserve_string(&mut label, self.blank_prefix.len() + 16)?;
                label.push_str(&self.blank_prefix);
                hex::encode_into(&position.to_be_bytes(), &mut label);
                Value::Blank(label)
            }
            NativeTermKey::Literal(lexical, form, qualifier) => {
                let (datatype, language, direction) = match form {
                    NativeLiteralForm::Typed => (qualifier, None, None),
                    NativeLiteralForm::Language => (rdf::LANG_STRING, Some(qualifier), None),
                    NativeLiteralForm::LeftToRight => (
                        rdf::DIR_LANG_STRING,
                        Some(qualifier),
                        Some(RdfTextDirection::Ltr),
                    ),
                    NativeLiteralForm::RightToLeft => (
                        rdf::DIR_LANG_STRING,
                        Some(qualifier),
                        Some(RdfTextDirection::Rtl),
                    ),
                };
                Value::Literal {
                    datatype: self.datatype(datatype).ok_or(ShardQueryError::Term)?,
                    lexical: memory.string(lexical)?,
                    language: language.map(|s| memory.string(s)).transpose()?,
                    direction,
                }
            }
            NativeTermKey::Triple(_, parts) => {
                Value::Triple(parts.map(|n| ShardTermId(Id::Wire(n))))
            }
        };
        Ok(ShardTermGuard {
            value,
            _storage: storage,
        })
    }

    fn leaf_key<'a>(&self, value: &'a TermValue) -> Option<NativeTermKey<'a>> {
        match value {
            TermValue::Iri(text) => Some(NativeTermKey::Iri(text)),
            TermValue::Blank { label, scope } if *scope == BlankScope::DEFAULT => {
                let digits = label.strip_prefix(&self.blank_prefix)?;
                let mut bytes = [0; 8];
                if digits.len() != 16 {
                    return None;
                }
                hex::decode_canonical_to_slice(digits, &mut bytes).ok()?;
                Some(NativeTermKey::Blank(u64::from_be_bytes(bytes)))
            }
            TermValue::Literal {
                lexical_form,
                datatype,
                language,
                direction,
            } => {
                let (form, qualifier) = match (language.as_deref(), direction) {
                    (None, None) => (NativeLiteralForm::Typed, datatype.as_str()),
                    (Some(tag), None) if datatype == rdf::LANG_STRING => {
                        (NativeLiteralForm::Language, tag)
                    }
                    (Some(tag), Some(dir)) if datatype == rdf::DIR_LANG_STRING => (
                        match dir {
                            RdfTextDirection::Ltr => NativeLiteralForm::LeftToRight,
                            RdfTextDirection::Rtl => NativeLiteralForm::RightToLeft,
                        },
                        tag,
                    ),
                    _ => return None,
                };
                Some(NativeTermKey::Literal(lexical_form, form, qualifier))
            }
            _ => None,
        }
    }
}

fn rank<R: SnapshotRangeInput>(
    dictionary: &NativeDictionary<'_>,
    reader: &mut SnapshotReader<R>,
    key: NativeTermKey<'_>,
    account: &Account,
) -> Result<Option<ShardTermId>, ShardQueryError> {
    let answer = match key {
        NativeTermKey::Literal(lexical, form, tag)
            if form != NativeLiteralForm::Typed
                && !purrdf_iri::langtag::is_identity_folded(tag) =>
        {
            let mut scratch = account.grant();
            let folded =
                purrdf_iri::langtag::identity_fold_with_memory(tag, &mut scratch.memory())?;
            dictionary.term_rank(reader, NativeTermKey::Literal(lexical, form, &folded))?
        }
        other => dictionary.term_rank(reader, other)?,
    };
    match complete(answer, Some(account))?.as_slice() {
        [] => Ok(None),
        [n] => Ok(Some(ShardTermId(Id::Wire(
            NonZeroU64::new(*n).ok_or(ShardQueryError::Term)?,
        )))),
        _ => Err(ShardQueryError::Term),
    }
}

impl<R: SnapshotRangeInput, F, T: SnapshotRangeInput> ShardDatasetView<'_, R, F, T>
where
    F: FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
{
    pub(super) fn resolve_id(&self, id: ShardTermId) -> Result<ShardTermGuard, ShardQueryError> {
        self.read(|op| {
            let n = match id.0 {
                Id::Wire(n) => n,
                Id::Datatype(i) => {
                    let (iri, _) = self
                        .proof
                        .datatypes
                        .get(i)
                        .filter(|(_, term)| *term == id)
                        .ok_or(ShardQueryError::Term)?;
                    return self
                        .proof
                        .guard_term(NativeTermKey::Iri(iri), self.account.grant());
                }
            };
            let dictionary = self.set.dictionary(&self.proof.trust)?;
            let answer = dictionary.with_term_key(&mut op.reader, n, |key| {
                self.proof.guard_term(key, self.account.grant())
            })?;
            complete(answer, Some(&self.account))?
                .pop()
                .ok_or(ShardQueryError::Term)?
        })
    }
    pub(super) fn lookup_value(
        &self,
        value: &TermValue,
    ) -> Result<Option<ShardTermId>, ShardQueryError> {
        self.read(|op| {
            let dictionary = self.set.dictionary(&self.proof.trust)?;
            if !matches!(value, TermValue::Triple { .. }) {
                if let TermValue::Iri(name) = value
                    && let Some(id) = self.proof.datatype(name)
                {
                    return Ok(Some(id));
                }
                return match self.proof.leaf_key(value) {
                    Some(key) => rank(&dictionary, &mut op.reader, key, &self.account),
                    None => Ok(None),
                };
            }
            enum Task<'a> {
                Visit(&'a TermValue),
                Triple,
            }
            let mut tasks = purrdf_lex::walk::WorkList::<_, 8>::with(Task::Visit(value));
            let mut values: Vec<(NonZeroU64, u64)> = Vec::new();
            let mut storage = self.account.grant();
            let mut memory = storage.memory();
            while let Some(task) = tasks.pop() {
                match task {
                    Task::Visit(TermValue::Triple { s, p, o }) => {
                        for task in [Task::Triple, Task::Visit(o), Task::Visit(p), Task::Visit(s)] {
                            tasks.try_push_admitted(task, &mut memory)?;
                        }
                    }
                    Task::Visit(node) => {
                        let Some(key) = self.proof.leaf_key(node) else {
                            return Ok(None);
                        };
                        let Some(ShardTermId(Id::Wire(n))) =
                            rank(&dictionary, &mut op.reader, key, &self.account)?
                        else {
                            return Ok(None);
                        };
                        memory.push(&mut values, (n, 0))?;
                    }
                    Task::Triple => {
                        let [.., (s, ds), (p, dp), (o, do_)] = *values.as_slice() else {
                            return Err(ShardQueryError::Term);
                        };
                        let depth = ds
                            .max(dp)
                            .max(do_)
                            .checked_add(1)
                            .and_then(NonZeroU64::new)
                            .ok_or(ShardQueryError::Term)?;
                        let Some(ShardTermId(Id::Wire(n))) = rank(
                            &dictionary,
                            &mut op.reader,
                            NativeTermKey::Triple(depth, [s, p, o]),
                            &self.account,
                        )?
                        else {
                            return Ok(None);
                        };
                        values.truncate(values.len() - 3);
                        values.push((n, depth.get()));
                    }
                }
            }
            Ok(values.pop().map(|(n, _)| ShardTermId(Id::Wire(n))))
        })
    }
}
