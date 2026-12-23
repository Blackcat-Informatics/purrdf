// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::{Document, Profile, SourceDocument, analyze};
use purrdf_lex::allocation::{Memory, Resident};
use purrdf_model::{
    Decode, ModelError, ModelPath, PathStep,
    edit::{self, Edit, Location, conflict},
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

// A node span includes its properties. Skip the last property and its
// contiguous presentation bytes without scanning inside tags or comments.
fn mapping_start(arena: &SyntaxStream<'_>, node: &SyntaxNode) -> usize {
    let Some(mut at) = node
        .tag
        .into_iter()
        .chain(node.anchor)
        .map(|span| span.end)
        .max()
    else {
        return node.span.start;
    };
    let trivia = arena.trivia();
    for item in &trivia[trivia.partition_point(|item| item.span.start < at)..] {
        if item.span.start != at {
            break;
        }
        at = item.span.end;
    }
    at
}

fn lookup(
    arena: &SyntaxStream<'_>,
    entries: &[SyntaxEntry],
    name: &str,
) -> Result<Option<NodeId>, ModelError> {
    let mut found = None;
    for entry in entries {
        let key = arena
            .resolve_alias(entry.key)
            .and_then(|id| arena.node(id))
            .ok_or_else(|| conflict(0, 0, "YAML key"))?;
        if matches!(&key.kind, NodeKind::Scalar(scalar) if scalar.text == name) {
            let key = unshared(arena, entry.key)?;
            if let Some((at, _)) = found {
                return Err(conflict(at, key.span.start, "unique YAML occurrence"));
            }
            found = Some((key.span.start, entry.value));
        }
    }
    Ok(found.map(|(_, id)| id))
}

impl<'a> Document<'a> {
    /// Apply disjoint scalar replacements and new fields of existing mappings.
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
            for step in change.path() {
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
                .ok_or_else(|| conflict(node.span.start, node.span.end, "existing YAML field"))?;
            }
            let node = unshared(arena, id)?;
            let span = node.span;
            match (change, &node.kind) {
                (Edit::Set(_, _), NodeKind::Scalar(scalar))
                    if scalar.block.is_none() && node.tag.is_none() =>
                {
                    let raw = scalar.raw;
                    if raw.start == raw.end {
                        return Err(conflict(raw.start, raw.end, "explicit YAML scalar"));
                    }
                    Ok(Location::Token(raw.start..raw.end))
                }
                (Edit::Insert(_, name, _), NodeKind::Mapping { entries, style }) => {
                    if let Some(existing) = lookup(arena, entries, name)? {
                        let found = unshared(arena, existing)?.span;
                        return Err(conflict(found.start, found.end, "absent YAML key"));
                    }
                    let at = mapping_start(arena, node);
                    if *style == CollectionStyle::Flow {
                        // A single pair in a flow sequence can omit the braces.
                        if source.as_bytes().get(at) != Some(&b'{') {
                            // The explicit key indicator belongs inside the new braces.
                            let start = entries
                                .first()
                                .and_then(|entry| arena.node(entry.key))
                                .and_then(|key| key.explicit_key)
                                .map_or(at, |question| question.start);
                            return Ok(Location::FlowPair(start..span.end));
                        }
                        let at = at + 1;
                        let suffix = if entries.is_empty() { "" } else { ", " };
                        Ok(Location::Member {
                            at,
                            prefix: Cow::Borrowed(""),
                            separator: ": ",
                            suffix,
                            indent: Cow::Borrowed(""),
                        })
                    } else {
                        // The first entry follows indentation and any sequence
                        // indicators on its line.
                        let indent = source[..at]
                            .rsplit(['\r', '\n'])
                            .next()
                            .unwrap_or_default()
                            .trim_start_matches('\u{feff}');
                        if !indent.chars().all(|c| matches!(c, ' ' | '\t' | '-')) {
                            return Err(conflict(at, at, "block mapping on its own line"));
                        }
                        let indent = if indent.contains('-') {
                            let mut column = String::new();
                            Memory::new(&mut Resident)
                                .reserve_string(&mut column, indent.len())
                                .map_err(|cause| ModelError::storage(&path, cause))?;
                            // Every admitted character takes one byte. Replacing
                            // a dash with a space preserves the reserved length.
                            for character in indent.chars() {
                                column.push(if character == '-' { ' ' } else { character });
                            }
                            Cow::Owned(column)
                        } else {
                            Cow::Borrowed(indent)
                        };
                        Ok(Location::Member {
                            at,
                            prefix: Cow::Borrowed(""),
                            separator: ": ",
                            suffix: edit::newline(source),
                            indent,
                        })
                    }
                }
                _ => Err(conflict(
                    span.start,
                    span.end,
                    "simple YAML scalar or mapping",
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
