// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::{Document, Profile, SourceDocument, analyze};
use purrdf_model::{
    Decode, ModelError, ModelPath, PathStep,
    edit::{self, Edit, Location, conflict},
};
use std::borrow::Cow;

impl<'a> Document<'a> {
    /// Apply disjoint scalar replacements and at most one new root field.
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
                let address = edit::pointer(steps)?;
                let node = self
                    .nodes()
                    .iter()
                    .find(|node| node.path == address)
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
                if !matches!(node.kind, crate::Kind::Scalar(_)) {
                    return Err(conflict(node.span.start, node.span.end, "TOML scalar"));
                }
                Ok(Location::Token(node.span.clone()))
            }
            Edit::Insert(name, _) => {
                let address = edit::pointer(&[PathStep::Key(name)])?;
                if let Some(node) = self.nodes().iter().find(|node| node.path == address) {
                    return Err(conflict(node.span.start, node.span.end, "absent TOML key"));
                }
                let at = source.len() - source.trim_start_matches('\u{feff}').len();
                Ok(Location::Member {
                    at,
                    prefix: "",
                    separator: " = ",
                    suffix: edit::newline(source),
                    indent: "",
                })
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
