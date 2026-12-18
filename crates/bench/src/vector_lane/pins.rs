// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The pinned external corpus: one committed machine-readable file the lane reads.

use purrdf_lex::json::record::FromJson;

use super::error::{LaneError, LaneResult};

/// The pin file, embedded so the digests the lane enforces are the committed ones.
const PIN_FILE: &str = include_str!("../../pins/glove-25-angular.json");

/// One raw array of the corpus, as `h5dump -b LE -d /<name>` writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrayPin {
    /// The HDF5 dataset name.
    pub name: String,
    /// `f32` or `i32`, little-endian.
    pub dtype: String,
    /// Row count.
    pub rows: u64,
    /// Column count.
    pub columns: u64,
    /// SHA-256 of the raw little-endian bytes, lowercase base16.
    pub sha256: String,
}
purrdf_model::json_record!(ArrayPin as "array pin" {
    "name" => name: required, "dtype" => dtype: required, "rows" => rows: required,
    "columns" => columns: required, "sha256" => sha256: required,
});

impl ArrayPin {
    /// The exact byte length of the raw array: every element is four bytes wide.
    pub fn byte_length(&self) -> Option<u64> {
        self.rows.checked_mul(self.columns)?.checked_mul(4)
    }
}

/// The corpus pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pins {
    /// The corpus name.
    pub corpus: String,
    /// Where the whole file is fetched from.
    pub url: String,
    /// The producer revision the file's construction is pinned to.
    pub producer_revision: String,
    /// The producer's metric name.
    pub metric: String,
    /// The whole file's byte length.
    pub file_bytes: u64,
    /// SHA-256 of the whole file, lowercase base16.
    pub file_sha256: String,
    /// The four raw arrays.
    pub arrays: Vec<ArrayPin>,
}
purrdf_model::json_record!(Pins as "corpus pins" {
    "corpus" => corpus: required, "url" => url: required,
    "producer_revision" => producer_revision: required, "metric" => metric: required,
    "file_bytes" => file_bytes: required, "file_sha256" => file_sha256: required,
    "arrays" => arrays: required,
});

impl Pins {
    /// Read the committed pin file.
    ///
    /// # Errors
    ///
    /// [`LaneError::Shape`] when the committed file is not valid pin JSON.
    pub fn committed() -> LaneResult<Self> {
        Self::parse(PIN_FILE)
    }

    /// Parse pin JSON.
    ///
    /// # Errors
    ///
    /// [`LaneError::Shape`] for malformed JSON, a missing or duplicate array name, or a
    /// digest that is not 64 lowercase hexadecimal digits.
    pub fn parse(text: &str) -> LaneResult<Self> {
        let value = purrdf_lex::json::read(text)
            .map_err(|error| LaneError::shape("the pin file", error.to_string()))?;
        let pins = Self::from_json(&value)
            .map_err(|error| LaneError::shape("the pin file", error.to_string()))?;
        let digest_ok = |digest: &str| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };
        if !digest_ok(&pins.file_sha256) {
            return Err(LaneError::shape(
                "the pin file",
                "the whole-file digest is not 64 lowercase hexadecimal digits",
            ));
        }
        for (index, array) in pins.arrays.iter().enumerate() {
            if !digest_ok(&array.sha256) {
                return Err(LaneError::shape(
                    format!("the pin for array {}", array.name),
                    "the digest is not 64 lowercase hexadecimal digits",
                ));
            }
            if !matches!(array.dtype.as_str(), "f32" | "i32") || array.byte_length().is_none() {
                return Err(LaneError::shape(
                    format!("the pin for array {}", array.name),
                    "the element type must be f32 or i32 and the shape must fit",
                ));
            }
            if pins.arrays[..index]
                .iter()
                .any(|seen| seen.name == array.name)
            {
                return Err(LaneError::shape(
                    "the pin file",
                    format!("array {} is pinned twice", array.name),
                ));
            }
        }
        Ok(pins)
    }

    /// The pin of the array named `name`.
    ///
    /// # Errors
    ///
    /// [`LaneError::Shape`] when the pin file does not name it.
    pub fn array(&self, name: &str) -> LaneResult<&ArrayPin> {
        self.arrays
            .iter()
            .find(|array| array.name == name)
            .ok_or_else(|| LaneError::shape("the pin file", format!("array {name} is not pinned")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The committed pins parse and name the four arrays the lane reads.
    #[test]
    fn committed_pins_name_every_array_the_lane_reads() {
        let pins = Pins::committed().expect("the committed pins are valid");
        for name in ["train", "test", "neighbors", "distances"] {
            assert!(pins.array(name).is_ok(), "{name} is pinned");
        }
        assert_eq!(
            pins.array("train").expect("train is pinned").rows,
            1_183_514
        );
    }

    /// A refusal is proved with its valid neighbour: a malformed digest is refused and the
    /// committed text, unchanged, is accepted.
    #[test]
    fn a_malformed_digest_is_refused_and_the_committed_text_is_not() {
        let committed = Pins::committed().expect("the committed pins are valid");
        let damaged = PIN_FILE.replacen(&committed.file_sha256, "NOT-A-DIGEST", 1);
        assert!(Pins::parse(&damaged).is_err());
        assert!(Pins::parse(PIN_FILE).is_ok());
    }
}
