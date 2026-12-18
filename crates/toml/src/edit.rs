// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::{Document, Profile, SourceDocument, analyze};
use purrdf_lex::allocation::{Memory, Resident};
use purrdf_model::{
    Decode, ModelError, ModelPath, PathStep,
    edit::{self, Edit, Location, conflict},
};
use std::borrow::Cow;

impl<'a> Document<'a> {
    /// Apply disjoint scalar replacements and new fields of existing tables.
    /// An empty batch returns the borrowed original. Reparse under the original
    /// profile and decode the revised TOML value before returning any bytes.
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
        let source = self.text();
        let max = profile.bounds().max_source_bytes;
        let output = edit::apply(source, edits, max, |change| match change {
            Edit::Set(steps, _) => {
                let (_, node) = self.occurrence(steps)?;
                if !matches!(node.kind, crate::Kind::Scalar(_)) {
                    return Err(conflict(node.span.start, node.span.end, "TOML scalar"));
                }
                Ok(Location::Token(node.span.clone()))
            }
            Edit::Insert(steps, name, _) => {
                let address = edit::child_pointer(steps, Some(name))?;
                if let Some(node) = self.nodes().iter().find(|node| node.path == address) {
                    return Err(conflict(node.span.start, node.span.end, "absent TOML key"));
                }
                if steps.is_empty() {
                    let at = source.len() - source.trim_start_matches('\u{feff}').len();
                    return Ok(Location::Member {
                        at,
                        prefix: Cow::Borrowed(""),
                        separator: " = ",
                        suffix: edit::newline(source),
                        indent: Cow::Borrowed(""),
                    });
                }
                let (index, node) = self.occurrence(steps)?;
                match node.kind {
                    crate::Kind::Table(
                        crate::TableOrigin::Explicit | crate::TableOrigin::ArrayElement,
                    ) => {
                        let header = self
                            .statements()
                            .iter()
                            .find(|statement| statement.header && statement.node == index)
                            .ok_or_else(|| {
                                conflict(node.span.start, node.span.end, "TOML table header")
                            })?;
                        // The new entry opens the table's body, on the line after
                        // its header and trailing comment.
                        let end = header.span.end;
                        let (at, prefix) = match source[end..].find('\n') {
                            Some(offset) => (end + offset + 1, ""),
                            None => (source.len(), edit::newline(source)),
                        };
                        Ok(Location::Member {
                            at,
                            prefix: Cow::Borrowed(prefix),
                            separator: " = ",
                            suffix: edit::newline(source),
                            indent: Cow::Borrowed(""),
                        })
                    }
                    crate::Kind::Table(crate::TableOrigin::Inline) => Ok(Location::Member {
                        at: node.span.start + 1,
                        prefix: Cow::Borrowed(""),
                        separator: " = ",
                        suffix: if node.children.is_empty() { "" } else { ", " },
                        indent: Cow::Borrowed(""),
                    }),
                    crate::Kind::Table(crate::TableOrigin::Dotted) => {
                        self.dotted_member(&node.span, node.sealed)
                    }
                    crate::Kind::Table(crate::TableOrigin::Implicit) => {
                        self.implicit_member(index, node)
                    }
                    _ => Err(conflict(node.span.start, node.span.end, "TOML table")),
                }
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
            .map_err(|cause| ModelError::malformed(&path, "revised TOML document", cause))?;
        }
        let value = purrdf_model::decode(
            &crate::typed::Toml::new(profile.bounds()),
            output.as_bytes(),
            purrdf_model::InputLimits {
                max_bytes: output.len(),
            },
        )?;
        Ok((output, value))
    }
}

impl<'a> Document<'a> {
    fn dotted_member(
        &self,
        span: &std::ops::Range<usize>,
        inline: bool,
    ) -> Result<Location<'a>, ModelError> {
        let source = self.text();
        let keys = self.keys();
        let index = keys.partition_point(|key| key.span.start < span.start);
        let [key, next, ..] = &keys[index..] else {
            return Err(conflict(span.start, span.end, "dotted TOML key"));
        };
        if &key.span != span || source[key.span.end..next.span.start].trim_ascii() != "." {
            return Err(conflict(span.start, span.end, "dotted TOML key"));
        }
        // Use one authored dotted path, including its original quoting and
        // separators. Parent nodes may first occur on unrelated lines.
        let mut at = key.span.start;
        for preceding in keys[..index].iter().rev() {
            if source[preceding.span.end..at].trim_ascii() != "." {
                break;
            }
            at = preceding.span.start;
        }
        let (suffix, indent) = if inline {
            (", ", "")
        } else {
            (edit::newline(source), line_indent(source, at))
        };
        Ok(Location::Member {
            at,
            prefix: Cow::Borrowed(&source[at..next.span.start]),
            separator: " = ",
            suffix,
            indent: Cow::Borrowed(indent),
        })
    }

    fn implicit_member(&self, id: usize, node: &crate::Node) -> Result<Location<'a>, ModelError> {
        let source = self.text();
        let statements = self.statements();
        // An explicit declaration would block later dotted writes through this
        // table. Extend one of those writes if the source uses that spelling.
        if let Some(key) = statements
            .iter()
            .filter(|statement| !statement.header)
            .find_map(|statement| {
                let mut assigned = statement.node;
                for key in statement.keys.iter().rev() {
                    if assigned == id {
                        return Some(key);
                    }
                    assigned = self.nodes()[assigned].parent?;
                }
                None
            })
        {
            return self.dotted_member(&key.span, false);
        }
        let index = statements.partition_point(|statement| statement.span.end <= node.span.start);
        let header = statements
            .get(index)
            .filter(|statement| statement.header && statement.span.contains(&node.span.start))
            .ok_or_else(|| conflict(node.span.start, node.span.end, "originating TOML header"))?;
        let first = header
            .keys
            .first()
            .ok_or_else(|| conflict(node.span.start, node.span.end, "TOML header path"))?;
        // A descendant header establishes an implicit parent. Declare that
        // parent immediately before it, leaving the descendant's body in scope.
        let at = header.span.start;
        let indent = line_indent(source, at);
        let newline = edit::newline(source);
        let header_path = &source[first.span.start..node.span.end];
        let prefix = Memory::new(&mut Resident)
            .format(&format_args!("[{header_path}]{newline}{indent}"))
            .map_err(|cause| ModelError::storage(&ModelPath::root(), cause))?;
        Ok(Location::Member {
            at,
            prefix: Cow::Owned(prefix),
            separator: " = ",
            suffix: newline,
            indent: Cow::Borrowed(indent),
        })
    }

    /// The node at `steps` and its arena index, with each step matching its container.
    fn occurrence(&self, steps: &[PathStep<'_>]) -> Result<(usize, &crate::Node), ModelError> {
        let address = edit::pointer(steps)?;
        let (index, node) = self
            .nodes()
            .iter()
            .enumerate()
            .find(|(_, node)| node.path == address)
            .ok_or_else(|| conflict(0, 0, "existing TOML field"))?;
        let mut ancestor = node;
        for step in steps.iter().rev() {
            let Some(parent) = ancestor.parent else {
                return Err(conflict(
                    ancestor.span.start,
                    ancestor.span.end,
                    "parent container",
                ));
            };
            ancestor = &self.nodes()[parent];
            if matches!(step, PathStep::Index(_))
                != matches!(
                    ancestor.kind,
                    crate::Kind::Array | crate::Kind::ArrayOfTables
                )
            {
                return Err(conflict(
                    ancestor.span.start,
                    ancestor.span.end,
                    "index for array or field for mapping",
                ));
            }
        }
        Ok((index, node))
    }
}

fn line_indent(source: &str, at: usize) -> &str {
    let line = source[..at].rsplit(['\r', '\n']).next().unwrap_or_default();
    &line[line.trim_end_matches([' ', '\t']).len()..]
}
