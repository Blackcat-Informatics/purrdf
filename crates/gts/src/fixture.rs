// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The ONE definition of the GTS test fixtures this crate's tests and the
//! `purrdf-rdf` GTS tests share.
//!
//! A `tests/` target of this crate and a `tests/` target of `purrdf-rdf` are
//! separate crates that can only share code through a library, and `purrdf-rdf`
//! depends on this crate, so the shared fixtures live here. It is `#[doc(hidden)]`
//! at the crate root: shipped, but not public API, part of no stability promise,
//! and called by no shipping code path (the `purrdf_rdf::gts_fixtures` precedent).

use purrdf_ed25519::SigningKey;

use crate::dict::raw_content_dict;
use crate::model::Graph;

/// A fixed, deterministic Ed25519 signing key whose 32 secret bytes are all
/// `byte` (RFC 8032 signing is deterministic per key and message, so tests stay
/// byte-reproducible).
#[must_use]
pub fn fixed_key(byte: u8) -> SigningKey {
    SigningKey::from_bytes(&[byte; 32])
}

/// Dedicated composite fixture key shared by GTS and RDF integration tests.
/// These fixed seeds are test inputs, never production entropy claims.
pub fn fixed_composite_key(seed: u8) -> crate::cose::composite::SigningKey {
    let mut seeds = [seed; 64];
    seeds[32..].fill(seed + 1);
    let key = crate::cose::composite::SigningKey::from_bytes(&seeds).unwrap();
    purrdf_ed25519::wipe_secret(&mut seeds);
    key
}

/// The lexical value of the object of the first quad of `graph` whose predicate
/// is the IRI `predicate_iri`.
#[must_use]
pub fn object_literal(graph: &Graph, predicate_iri: &str) -> Option<String> {
    let p = graph
        .terms
        .iter()
        .position(|t| t.value.as_deref() == Some(predicate_iri))?;
    graph
        .quads
        .iter()
        .find(|&&(_, pred, _, _)| pred == p)
        .and_then(|&(_, _, o, _)| graph.terms[o].value.clone())
}

/// A caller's SHIPPED raw-content dictionary: derived from a vocabulary that has
/// nothing to do with any pack a test compacts, so "the pack pinned my bytes"
/// cannot pass by accidentally re-deriving the same dictionary.
///
/// # Panics
///
/// Never for this fixed corpus: the dictionary builder refuses only an empty one.
#[must_use]
pub fn shipped_dictionary() -> Vec<u8> {
    let corpus: Vec<Vec<u8>> = (0..400u32)
        .map(|i| {
            format!(
                "<https://example.org/slice/logic#c{}> <https://example.org/p/grounds> \
                 \"a shipped-vocabulary sentence unrelated to any packed content, {}\" .\n",
                i % 23,
                i
            )
            .into_bytes()
        })
        .collect();
    let refs: Vec<&[u8]> = corpus.iter().map(Vec::as_slice).collect();
    raw_content_dict(&refs, 8192).expect("the shipped dictionary builds")
}

/// Read the visible projection at a frozen fixture's selected P5 commit.
///
/// # Panics
/// Panics if the hex identifier, GTS v2 input or selected projection is invalid,
/// or if the fixture exceeds the snapshot conformance labelling allowance.
#[must_use]
pub fn visible_snapshot_projection(
    file: &[u8],
    state_hex: &str,
) -> crate::v2::snapshot::SnapshotProjection {
    use crate::v2::{ReadCapacity, ReadGraph, read};
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

    let ReadGraph::Second(source) = read(file, ReadCapacity::default()).expect("valid GTS fixture")
    else {
        panic!("expected GTS v2 fixture")
    };
    source
        .snapshot_projection(
            purrdf_hash::hex::decode_32(state_hex).expect("fixture commit digest"),
            crate::v2::snapshot::ProjectionVariant::Visible,
            Limit::new(1_000_000),
            &mut LabellingCapacity::new(1_000_000, 16_000_000),
        )
        .expect("visible projection of the selected fixture commit")
}
