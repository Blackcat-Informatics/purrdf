// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The projection side of [`purrdf_lex::json::record`].
//!
//! Projection records use the model index for fixed fields and the tag reader
//! for variant payloads. Both retain the strict lexical field rules. Constructor
//! refusals keep the original [`ProjectionError`] inside [`DecodeError`].
//!
//! The re-exports below are the names the LPG and OBO Graphs projections and
//! the DataCite writer read these items by.

use purrdf_lex::json::record::DecodeError;

use super::ProjectionError;

#[cfg(test)]
pub(crate) use purrdf_lex::json::record::to_vec;
pub(crate) use purrdf_lex::json::record::{DecodeError as JsonError, FromJson, ToJson, from_slice};
pub(crate) use purrdf_lex::json_string_enum;

impl From<ProjectionError> for DecodeError {
    fn from(error: ProjectionError) -> Self {
        Self::native(error)
    }
}

/// A complete role map (a newtype over `BTreeMap<Role, String>` whose `new`
/// validates it) is its JSON object of role → binding, and is revalidated by
/// `new` when read, so the JSON reader admits exactly what the constructor
/// admits.
macro_rules! role_map_json {
    ($($type:ty),+ $(,)?) => {$(
        impl purrdf_lex::json::record::FromJson for $type {
            fn from_json(
                value: &purrdf_lex::json::Value,
            ) -> Result<Self, purrdf_lex::json::record::DecodeError> {
                Ok(Self::new(purrdf_lex::json::record::FromJson::from_json(value)?)?)
            }
        }

        impl purrdf_lex::json::record::ToJson for $type {
            fn to_json(&self) -> purrdf_lex::json::Value {
                purrdf_lex::json::record::ToJson::to_json(&self.0)
            }
        }
    )+};
}

pub(crate) use role_map_json;
