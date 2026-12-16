// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::{Document, Profile, SourceDocument, analyze};
use purrdf_model::{
    Decode, ModelError, ModelPath, PathStep,
    edit::{self, Edit, conflict, member, token},
};
use std::borrow::Cow;

use crate::syntax::{CollectionStyle, NodeId, NodeKind, SyntaxEntry, SyntaxNode, SyntaxStream};

fn unshared<'a>(arena: &'a SyntaxStream<'_>, id: NodeId) -> Result<&'a SyntaxNode, ModelError> {
    let node = arena
        .node(id)
        .ok_or_else(|| conflict(0, 0, "YAML occurrence"))?;
    if let NodeKind::Alias { target, raw } = &node.kind {
        let origin = arena
            .node(*target)
            .ok_or_else(|| conflict(raw.start, raw.end, "YAML target"))?;
        return Err(conflict(
            origin.span.start,
            raw.start,
            "direct YAML occurrence",
        ));
    }
    if let Some(anchor) = node.anchor
        && let Some((_, alias)) = arena
            .nodes()
            .find(|(_, other)| matches!(other.kind, NodeKind::Alias {target,..} if target == id))
    {
        return Err(conflict(
            anchor.start,
            alias.span.start,
            "unshared YAML anchor",
        ));
    }
    Ok(node)
}

fn lookup(
    arena: &SyntaxStream<'_>,
    entries: &[SyntaxEntry],
    name: &str,
) -> Result<Option<NodeId>, ModelError> {
    let mut found = None;
    for entry in entries {
        let key = unshared(arena, entry.key)?;
        if matches!(&key.kind, NodeKind::Scalar(scalar) if scalar.text == name) {
            if let Some((at, _)) = found {
                return Err(conflict(at, key.span.start, "unique YAML occurrence"));
            }
            found = Some((key.span.start, entry.value));
        }
    }
    Ok(found.map(|(_, id)| id))
}

impl<'a> Document<'a> {
    /// Apply disjoint scalar replacements and at most one new root field.
    /// An empty batch returns the borrowed original. Reparse under the original
    /// profile and decode the revised YAML value before returning any bytes.
    /// # Errors
    /// Returns a located conflict for ambiguous or unsupported changes,
    /// or a profile, storage, syntax or typed decoding failure.
    pub fn edit<T: for<'de> Decode<'de>>(
        &self,
        profile: &Profile,
        edits: &[Edit<'_>],
    ) -> Result<(Cow<'a, str>, T), ModelError> {
        let path = ModelPath::root();
        if self.profile != profile.identity() {
            return Err(ModelError::mismatch(&path, "original document profile"));
        }
        let source = self.syntax().source();
        let max = profile.bounds().syntax.syntax.max_input_bytes as u64;
        let arena = self.syntax();
        let [doc] = arena.documents() else {
            return Err(conflict(0, 0, "one YAML document"));
        };
        let output = edit::apply(source, edits, max, |change| {
            let mut id = doc.root;
            if let Edit::Set(steps, _) = change {
                for step in *steps {
                    let node = unshared(arena, id)?;
                    id = match (&node.kind, *step) {
                        (NodeKind::Sequence { items, .. }, PathStep::Index(index)) => {
                            items.get(index).copied()
                        }
                        (
                            NodeKind::Mapping { entries, .. },
                            PathStep::Key(name) | PathStep::Field(name),
                        ) => lookup(arena, entries, name)?,
                        _ => None,
                    }
                    .ok_or_else(|| {
                        conflict(node.span.start, node.span.end, "existing YAML field")
                    })?;
                }
            }
            let node = unshared(arena, id)?;
            let span = node.span;
            match (change, &node.kind) {
                (Edit::Set(_, value), NodeKind::Scalar(scalar))
                    if scalar.block.is_none() && node.tag.is_none() =>
                {
                    let raw = scalar.raw;
                    if raw.start == raw.end {
                        return Err(conflict(raw.start, raw.end, "explicit YAML scalar"));
                    }
                    Ok((raw.start..raw.end, token(value)?))
                }
                (Edit::Insert(name, value), NodeKind::Mapping { entries, style }) => {
                    if let Some(existing) = lookup(arena, entries, name)? {
                        let found = unshared(arena, existing)?.span;
                        return Err(conflict(found.start, found.end, "absent YAML key"));
                    }
                    if *style == CollectionStyle::Flow {
                        let at = span.start + 1;
                        let suffix = if entries.is_empty() { "" } else { ", " };
                        Ok((at..at, member(name, value, "", ": ", suffix)?))
                    } else {
                        let at = span.start;
                        let indent = source[..at]
                            .rsplit('\n')
                            .next()
                            .unwrap_or_default()
                            .trim_start_matches('\u{feff}');
                        if !indent.trim().is_empty() {
                            return Err(conflict(at, at, "block mapping on its own line"));
                        }
                        let mut text = member(name, value, "", ": ", edit::newline(source))?;
                        purrdf_lex::allocation::Memory::resume(
                            &mut purrdf_lex::allocation::Resident,
                            text.capacity(),
                        )
                        .push_str(&mut text, indent)
                        .map_err(|cause| ModelError::storage(&path, cause))?;
                        Ok((at..at, text))
                    }
                }
                _ => Err(conflict(
                    span.start,
                    span.end,
                    "simple YAML scalar or root mapping",
                )),
            }
        })?;
        if matches!(output, Cow::Owned(_)) {
            analyze(
                SourceDocument {
                    id: self.source().id,
                    bytes: output.as_bytes(),
                },
                profile,
            )
            .map_err(|cause| ModelError::malformed(&path, "revised YAML document", cause))?;
        }
        let value = purrdf_model::yaml::Yaml::default()
            .decode(&output)
            .map_err(|cause| ModelError::malformed(&path, "typed YAML", cause))?;
        Ok((output, value))
    }
}
