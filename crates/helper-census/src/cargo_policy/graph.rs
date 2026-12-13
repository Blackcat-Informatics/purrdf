// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! One resolved package graph, indexed for reachability.

use std::collections::BTreeMap;

use super::evidence::{Error, Metadata};

/// A `cargo metadata` resolution with packages numbered by position.
pub(crate) struct Graph<'a> {
    pub(crate) ids: Vec<&'a str>,
    pub(crate) names: Vec<&'a str>,
    /// A registry or git source; local path crates stay first-party.
    pub(crate) external: Vec<bool>,
    pub(crate) workspace: Vec<bool>,
    /// Workspace members whose `publish` is not `false`.
    pub(crate) published: Vec<bool>,
    pub(crate) build_script: Vec<bool>,
    pub(crate) proc_macro: Vec<bool>,
    /// Outgoing edges with their kind bits.
    pub(crate) edges: Vec<Vec<(usize, u8)>>,
}

impl<'a> Graph<'a> {
    /// Index `metadata`, which must carry a resolution.
    pub(crate) fn new(metadata: &'a Metadata, origin: &str) -> Result<Self, Error> {
        let resolve = metadata.resolve.as_ref().ok_or_else(|| {
            Error::Invariant(format!(
                "{origin}: `resolve` is null; the policy needs the resolved graph"
            ))
        })?;
        let mut index = BTreeMap::new();
        for (position, package) in metadata.packages.iter().enumerate() {
            if index.insert(package.id.as_str(), position).is_some() {
                return Err(Error::Invariant(format!(
                    "{origin}: package id {} appears twice",
                    package.id
                )));
            }
        }
        let find = |id: &str| {
            index
                .get(id)
                .copied()
                .ok_or_else(|| Error::Invariant(format!("{origin}: {id} names no package")))
        };
        let count = metadata.packages.len();
        let mut workspace = vec![false; count];
        for member in &metadata.workspace_members {
            workspace[find(member)?] = true;
        }
        let mut edges = vec![Vec::new(); count];
        for node in resolve {
            let from = find(&node.id)?;
            for dep in &node.deps {
                edges[from].push((find(&dep.pkg)?, dep.kinds));
            }
        }
        let has_kind = |position: usize, kind: &str| {
            metadata.packages[position]
                .targets
                .iter()
                .any(|target| target.kinds.iter().any(|found| found == kind))
        };
        Ok(Self {
            ids: metadata
                .packages
                .iter()
                .map(|package| package.id.as_str())
                .collect(),
            names: metadata
                .packages
                .iter()
                .map(|package| package.name.as_str())
                .collect(),
            external: metadata
                .packages
                .iter()
                .map(|package| package.source.is_some())
                .collect(),
            published: (0..count)
                .map(|position| workspace[position] && !metadata.packages[position].unpublished)
                .collect(),
            build_script: (0..count)
                .map(|position| has_kind(position, "custom-build"))
                .collect(),
            proc_macro: (0..count)
                .map(|position| has_kind(position, "proc-macro"))
                .collect(),
            workspace,
            edges,
        })
    }

    /// The positions set in `flags`.
    pub(crate) fn members(flags: &[bool]) -> impl Iterator<Item = usize> + '_ {
        flags
            .iter()
            .enumerate()
            .filter(|(_, set)| **set)
            .map(|(position, _)| position)
    }

    /// Packages reachable from `roots` (included) over edges carrying any of
    /// `kinds`. `cut_name` removes every edge from a workspace member to a
    /// package of that name.
    pub(crate) fn reach(
        &self,
        roots: impl IntoIterator<Item = usize>,
        kinds: u8,
        cut_name: Option<&str>,
    ) -> Vec<bool> {
        let mut seen = vec![false; self.ids.len()];
        let mut stack = Vec::new();
        for root in roots {
            if !seen[root] {
                seen[root] = true;
                stack.push(root);
            }
        }
        while let Some(current) = stack.pop() {
            for &(dep, dep_kinds) in &self.edges[current] {
                if seen[dep] || dep_kinds & kinds == 0 {
                    continue;
                }
                if cut_name.is_some_and(|name| self.workspace[current] && self.names[dep] == name) {
                    continue;
                }
                seen[dep] = true;
                stack.push(dep);
            }
        }
        seen
    }
}
