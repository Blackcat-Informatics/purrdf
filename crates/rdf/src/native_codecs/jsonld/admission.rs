// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Locate a refused JSON-LD member only on the error path. The semantic walk
//! decides which members are RDF, including aliases and opaque JSON literals.

use super::{JsonLdDocumentLimits, YamlLdOptions};
use crate::{RdfDiagnostic, RdfProduction};
use purrdf_lex::{
    json::{self, Event, Value},
    yaml,
};

#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    pub bytes: &'a [u8],
    pub yaml: Option<YamlLdOptions>,
}

#[derive(Clone, Copy)]
pub(super) struct Admission<'a> {
    pub source: Source<'a>,
    pub root: &'a Value,
}

impl Admission<'_> {
    pub(super) fn refuse(self, production: RdfProduction, value: &Value) -> RdfDiagnostic {
        let result = || {
            let text = std::str::from_utf8(self.source.bytes)
                .map_err(|error| crate::native_codecs::stream::utf8_error(&error, 0))?;
            let Some(options) = self.source.yaml else {
                return Ok(production.in_source(text, json_offset(text, self.root, value)?));
            };
            let position = yaml_position(text, options, self.root, value)?;
            Ok(production
                .at(
                    u64::try_from(position.line).unwrap_or(u64::MAX),
                    u32::try_from(position.column).unwrap_or(u32::MAX),
                )
                .into())
        };
        result().unwrap_or_else(std::convert::identity)
    }
}

fn missing() -> RdfDiagnostic {
    RdfDiagnostic::error("jsonld-source", "refused member has no source occurrence")
}

/// Context terms can carry nested scoped contexts, including context arrays.
pub(super) fn direction<'a, A: purrdf_lex::allocation::Admission>(
    roots: impl IntoIterator<Item = &'a Value>,
    memory: &mut purrdf_lex::allocation::Memory<'_, A>,
) -> Result<Option<&'a Value>, RdfDiagnostic> {
    let mut pending = purrdf_lex::walk::WorkList::<_, 8>::new();
    for root in roots {
        pending.try_push_admitted(root, memory)?;
        while let Some(value) = pending.pop() {
            match value {
                Value::Object(map) => {
                    if let Some(field) = map.get("@direction") {
                        pending.release_admitted(memory)?;
                        return Ok(Some(field));
                    }
                    for child in map.values() {
                        pending.try_push_admitted(child, memory)?;
                    }
                }
                Value::Array(items) => {
                    for item in items {
                        pending.try_push_admitted(item, memory)?;
                    }
                }
                _ => {}
            }
        }
    }
    pending.release_admitted(memory)?;
    Ok(None)
}

fn json_offset(source: &str, root: &Value, target: &Value) -> Result<usize, RdfDiagnostic> {
    let limits = JsonLdDocumentLimits::DEFAULT;
    let mut reader = json::Reader::new(
        source,
        json::Limits {
            max_depth: limits.max_depth,
            max_values: limits.max_values as u64,
            max_string_bytes: limits.max_string_bytes,
            unique_members: false,
        },
    );
    let mut parents: Vec<(&Value, usize)> = Vec::new();
    parents
        .try_reserve_exact(limits.max_depth)
        .map_err(|_| purrdf_lex::allocation::StorageError::AllocationFailed)?;
    let read_error = |cause| RdfDiagnostic::from_native_cause("jsonld-json-input", cause);
    let mut next = Some(root);
    loop {
        let event = reader.next_event().map_err(read_error)?;
        match event {
            Event::Key(key) => {
                let name = key.decode().map_err(read_error)?;
                let child = parents
                    .last()
                    .and_then(|(obj, _)| obj.get(&name))
                    .ok_or_else(missing)?;
                if std::ptr::eq(child, target) {
                    return Ok(key.span().start - 1);
                }
                next = Some(child);
            }
            Event::EndArray { .. } | Event::EndObject { .. } => {
                parents.pop();
            }
            Event::End => return Err(missing()),
            _ => {
                let current = if let Some(value) = next.take() {
                    value
                } else {
                    let (array, index) = parents.last_mut().ok_or_else(missing)?;
                    let child = array
                        .as_array()
                        .and_then(|items| items.get(*index))
                        .ok_or_else(missing)?;
                    *index += 1;
                    child
                };
                if matches!(event, Event::BeginArray { .. } | Event::BeginObject { .. }) {
                    parents.push((current, 0));
                }
            }
        }
    }
}

fn yaml_position(
    source: &str,
    options: YamlLdOptions,
    root: &Value,
    target: &Value,
) -> Result<yaml::Position, RdfDiagnostic> {
    use purrdf_lex::allocation::{Memory, Resident};
    let stream =
        yaml::read_syntax_stream_with(source, options.syntax, yaml::SyntaxKeyPolicy::Deferred)
            .map_err(super::yaml::yaml_error)?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut pending = Vec::new();
    let roots = if options.extract_all_scripts {
        root.as_array().ok_or_else(missing)?.as_slice()
    } else {
        std::slice::from_ref(root)
    };
    for (doc, value) in stream.documents().iter().zip(roots) {
        memory.push(&mut pending, (doc.root, value))?;
    }
    let resolved = |id| {
        stream
            .resolve_alias(id)
            .and_then(|target| stream.node(target))
            .ok_or_else(missing)
    };
    while let Some((id, value)) = pending.pop() {
        match (&resolved(id)?.kind, value) {
            (yaml::NodeKind::Mapping { entries, .. }, Value::Object(object)) => {
                for entry in entries {
                    let yaml::NodeKind::Scalar(name) = &resolved(entry.key)?.kind else {
                        return Err(missing());
                    };
                    let child = object.get(&name.text).ok_or_else(missing)?;
                    if std::ptr::eq(child, target) {
                        // The anchor supplies the name. Diagnose the use of that name here.
                        let key = stream.node(entry.key).ok_or_else(missing)?;
                        return stream.position(key.span.start).ok_or_else(missing);
                    }
                    memory.push(&mut pending, (entry.value, child))?;
                }
            }
            (yaml::NodeKind::Sequence { items, .. }, Value::Array(values)) => {
                for (&child, element) in items.iter().zip(values) {
                    memory.push(&mut pending, (child, element))?;
                }
            }
            _ => {}
        }
    }
    Err(missing())
}
