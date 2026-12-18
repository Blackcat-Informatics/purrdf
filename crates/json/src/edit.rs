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
        let mut found = self.values().iter().filter(|item| item.path() == address);
        let item = found
            .next()
            .ok_or_else(|| conflict(0, 0, "existing JSON field"))?;
        if let Some(other) = found.next() {
            return Err(conflict(
                item.span().start,
                other.span().start,
                "unique JSON occurrence",
            ));
        }
        let mut ancestor = item;
        for step in steps.iter().rev() {
            let Some(parent) = ancestor.parent else {
                return Err(conflict(
                    ancestor.span.start,
                    ancestor.span.end,
                    "parent container",
                ));
            };
            ancestor = &self.values()[parent];
            if matches!(step, PathStep::Index(_)) != matches!(ancestor.kind, crate::Kind::Array) {
                return Err(conflict(
                    ancestor.span.start,
                    ancestor.span.end,
                    "index for array or field for mapping",
                ));
            }
        }
        Ok(item)
    }
}
