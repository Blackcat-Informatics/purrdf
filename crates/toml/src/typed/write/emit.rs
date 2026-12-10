// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::fmt;

use purrdf_lex::json_escape::{JsonEscapes, try_escape_body};
use purrdf_model::{ModelError, ModelPath, Sink};

use super::{Account, Body, Node};
use crate::{Bounds, Float, Scalar};

pub(super) fn document<S: Sink + ?Sized>(
    sink: &mut S,
    nodes: &[Node],
    root: usize,
    account: &mut Account,
    bounds: Bounds,
    path: &ModelPath<'_>,
) -> Result<(), ModelError> {
    let mut out = Output {
        sink,
        path,
        left: bounds.max_source_bytes,
        maximum: bounds.max_source_bytes,
        error: None,
    };
    let mut table_pages = Vec::new();
    let mut fields = Vec::new();
    let mut names = Vec::new();
    let mut inline = Vec::new();
    account.admit(path, |memory| memory.push(&mut table_pages, root))?;
    while let Some(table) = table_pages.pop() {
        if table != root {
            out.put("[[")?;
            out.key_path(nodes, table, root, account, &mut names)?;
            out.put("]]\n")?;
        }
        // A header changes the meaning of subsequent assignments. Complete
        // this page's dotted assignments before declaring any child arrays.
        let pending = table_pages.len();
        account.admit(path, |memory| {
            memory.extend(&mut fields, nodes[table].children.iter().rev().copied())
        })?;
        while let Some(index) = fields.pop() {
            let node = &nodes[index];
            if matches!(node.body, Body::Table) && !node.children.is_empty() {
                account.admit(path, |memory| {
                    memory.extend(&mut fields, node.children.iter().rev().copied())
                })?;
            } else if matches!(node.body, Body::Array)
                && !node.children.is_empty()
                && node
                    .children
                    .iter()
                    .all(|&child| matches!(nodes[child].body, Body::Table))
            {
                account.admit(path, |memory| {
                    memory.extend(&mut table_pages, node.children.iter().copied())
                })?;
            } else {
                out.key_path(nodes, index, table, account, &mut names)?;
                out.put(" = ")?;
                out.value(nodes, index, account, &mut inline)?;
                out.put("\n")?;
            }
        }
        table_pages[pending..].reverse();
    }
    Ok(())
}

struct InlineFrame {
    node: usize,
    next: usize,
    table: bool,
}

struct Output<'out, 'path, S: ?Sized> {
    sink: &'out mut S,
    path: &'path ModelPath<'path>,
    left: u64,
    maximum: u64,
    error: Option<ModelError>,
}

impl<S: Sink + ?Sized> Output<'_, '_, S> {
    fn put(&mut self, text: &str) -> Result<(), ModelError> {
        self.left = self
            .left
            .checked_sub(text.len() as u64)
            .ok_or_else(|| super::super::limit(self.path, "output bytes", self.maximum))?;
        self.sink
            .write_all_bytes(text.as_bytes())
            .map_err(|cause| ModelError::sink(self.path, cause))
    }

    fn number(&mut self, arguments: fmt::Arguments<'_>) -> Result<(), ModelError> {
        fmt::write(self, arguments).map_err(|_| {
            self.error
                .take()
                .unwrap_or_else(|| ModelError::mismatch(self.path, "formattable TOML number"))
        })
    }

    fn string(&mut self, text: &str) -> Result<(), ModelError> {
        self.put("\"")?;
        // This shared spelling escapes DEL and emits neither surrogate pairs
        // nor slash escapes, so all its pieces are valid in TOML basic strings.
        try_escape_body(text, JsonEscapes::Controls, |piece| self.put(piece))?;
        self.put("\"")
    }

    fn key_path(
        &mut self,
        nodes: &[Node],
        mut at: usize,
        stop: usize,
        account: &mut Account,
        names: &mut Vec<usize>,
    ) -> Result<(), ModelError> {
        while at != stop {
            if nodes[at].key.is_some() {
                account.admit(self.path, |memory| memory.push(names, at))?;
            }
            at = nodes[at]
                .parent
                .ok_or_else(|| ModelError::mismatch(self.path, "TOML table ancestor"))?;
        }
        while let Some(index) = names.pop() {
            self.key(&nodes[index])?;
            if !names.is_empty() {
                self.put(".")?;
            }
        }
        Ok(())
    }

    fn key(&mut self, node: &Node) -> Result<(), ModelError> {
        let key = node
            .key
            .as_deref()
            .ok_or_else(|| ModelError::mismatch(self.path, "named TOML member"))?;
        self.string(key)
    }

    fn value(
        &mut self,
        nodes: &[Node],
        index: usize,
        account: &mut Account,
        frames: &mut Vec<InlineFrame>,
    ) -> Result<(), ModelError> {
        self.inline_start(nodes, index, account, frames)?;
        while let Some(frame) = frames.last_mut() {
            let Some(&child) = nodes[frame.node].children.get(frame.next) else {
                let end = if frame.table { "}" } else { "]" };
                frames.pop();
                self.put(end)?;
                continue;
            };
            if frame.next != 0 {
                self.put(", ")?;
            }
            if frame.table {
                self.key(&nodes[child])?;
                self.put(" = ")?;
            }
            frame.next += 1;
            self.inline_start(nodes, child, account, frames)?;
        }
        Ok(())
    }

    fn inline_start(
        &mut self,
        nodes: &[Node],
        node: usize,
        account: &mut Account,
        frames: &mut Vec<InlineFrame>,
    ) -> Result<(), ModelError> {
        match &nodes[node].body {
            Body::Atom(value) => self.atom(value),
            Body::Time(value) => self.put(value),
            Body::Table | Body::Array => {
                let table = matches!(nodes[node].body, Body::Table);
                self.put(if table { "{" } else { "[" })?;
                account.admit(self.path, |memory| {
                    memory.push(
                        frames,
                        InlineFrame {
                            node,
                            next: 0,
                            table,
                        },
                    )
                })
            }
        }
    }

    fn atom(&mut self, value: &Scalar) -> Result<(), ModelError> {
        match value {
            Scalar::String(text) => self.string(text),
            Scalar::Integer(value) => self.number(format_args!("{value}")),
            Scalar::Boolean(value) => self.put(if *value { "true" } else { "false" }),
            // Debug's round-trippable spelling includes a decimal point or
            // exponent even for integer-valued floats, including signed zero.
            Scalar::Float(Float::Finite(value)) => self.number(format_args!("{value:?}")),
            Scalar::Float(Float::Infinity { negative: false }) => self.put("inf"),
            Scalar::Float(Float::Infinity { negative: true }) => self.put("-inf"),
            Scalar::Float(Float::Nan { negative: false }) => self.put("nan"),
            Scalar::Float(Float::Nan { negative: true }) => self.put("-nan"),
            Scalar::OffsetDateTime(text)
            | Scalar::LocalDateTime(text)
            | Scalar::LocalDate(text)
            | Scalar::LocalTime(text) => self.put(text),
        }
    }
}

impl<S: Sink + ?Sized> fmt::Write for Output<'_, '_, S> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.put(text).map_err(|error| {
            self.error = Some(error);
            fmt::Error
        })
    }
}
