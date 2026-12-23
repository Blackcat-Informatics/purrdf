// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::{Document, Profile, SourceDocument, analyze};
use purrdf_model::{
    Decode, ModelError, ModelPath, PathStep,
    edit::{self, Edit, Location, conflict},
};
use std::borrow::Cow;

impl<'a> Document<'a> {
    /// Apply disjoint scalar replacements and new fields of existing objects.
    /// An empty batch returns the borrowed original. Reparse under the original
    /// profile and decode the revised JSON value before returning any bytes.
    /// # Errors
    /// Returns a located conflict for ambiguous or unsupported changes,
    /// or a profile, storage, syntax or typed decoding failure.
    pub fn edit<T: for<'de> Decode<'de>>(
        &self,
        profile: &Profile,
        edits: &[Edit<'_>],
    ) -> Result<(Cow<'a, str>, T), ModelError> {
        let path = ModelPath::root();
        if self.profile_id != profile.identity() {
            return Err(ModelError::mismatch(&path, "original document profile"));
        }
        let source = self.text();
        let max = profile.bounds().max_source_bytes;
        let output = edit::apply(source, edits, max, |change| {
            let item = self.occurrence(change.path())?;
            match change {
                Edit::Set(..) => {
                    let mut span = item.span();
                    if !item.kind().is_scalar() {
                        return Err(conflict(span.start, span.end, "JSON scalar"));
                    }
                    if item.kind() == crate::Kind::String {
                        span = span.start - 1..span.end + 1;
                    }
                    Ok(Location::Token(span))
                }
                Edit::Insert(steps, name, _) => {
                    if item.kind() != crate::Kind::Object {
                        return Err(conflict(item.span().start, item.span().end, "JSON object"));
                    }
                    let address = edit::child_pointer(steps, Some(name))?;
                    if let Some(existing) = self.values().iter().find(|item| item.path() == address)
                    {
                        return Err(conflict(
                            existing.span().start,
                            existing.span().end,
                            "absent JSON key",
                        ));
                    }
                    let prefix = if item.size() == Some(0) { "" } else { "," };
                    Ok(Location::Member {
                        at: item.span().end - 1,
                        prefix: Cow::Borrowed(prefix),
                        separator: ":",
                        suffix: "",
                        indent: Cow::Borrowed(""),
                    })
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
            .map_err(|cause| ModelError::malformed(&path, "revised JSON document", cause))?;
        }
        let value = purrdf_model::decode(
            &purrdf_model::json::Json::default(),
            output.as_bytes(),
            purrdf_model::InputLimits {
                max_bytes: output.len(),
            },
        )?;
        Ok((output, value))
    }
}

impl Document<'_> {
    /// The one occurrence at `steps`, with each step matching its container.
    fn occurrence(&self, steps: &[PathStep<'_>]) -> Result<&crate::Value, ModelError> {
        let address = edit::pointer(steps)?;
        let values = self.values();
        // An analyzed JSON document has exactly one root, first in preorder.
        let mut parent = 0;
        let mut end = 0;
        for (step, token) in steps.iter().zip(address.split('/').skip(1)) {
            end += 1 + token.len();
            let container = &values[parent];
            if !matches!(
                (step, container.kind),
                (PathStep::Index(_), crate::Kind::Array)
                    | (PathStep::Field(_) | PathStep::Key(_), crate::Kind::Object)
            ) {
                return Err(conflict(
                    container.span.start,
                    container.span.end,
                    "index for array or field for mapping",
                ));
            }
            let mut current = parent + 1;
            let mut found: Option<usize> = None;
            while let Some(item) = values
                .get(current)
                .filter(|item| item.parent == Some(parent))
            {
                if item.path() == &address[..end] {
                    if let Some(first) = found {
                        return Err(conflict(
                            values[first].span.start,
                            item.span.start,
                            "unique JSON occurrence",
                        ));
                    }
                    found = Some(current);
                }
                current += 1;
                // Preorder and nonoverlapping sibling spans let us skip each
                // child's descendants without revisiting unrelated paths.
                if !item.kind.is_scalar() {
                    current += values[current..]
                        .partition_point(|descendant| descendant.span.start < item.span.end);
                }
            }
            parent = found.ok_or_else(|| conflict(0, 0, "existing JSON field"))?;
        }
        Ok(&values[parent])
    }
}
