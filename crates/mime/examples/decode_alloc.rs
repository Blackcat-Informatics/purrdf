// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Measure verified RDF read-back with the same span count and different binary payload sizes.

use purrdf_mime::{Limits, Profile, SourceDocument, Vocabulary, analyze, decode_document, project};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn main() {
    let profile = Profile::new(
        "original",
        Vocabulary::under("https://example.org/mime#").unwrap(),
        Limits::unbounded(),
    )
    .unwrap();
    for length in [1, 65_536] {
        let mut bytes = b"Content-Transfer-Encoding: binary\r\n\r\n".to_vec();
        bytes.extend(std::iter::repeat_n(0xab, length));
        let model = analyze(
            SourceDocument {
                id: "urn:example:message",
                bytes: &bytes,
            },
            &profile,
        )
        .unwrap();
        let graph = project(&model, &profile).unwrap();
        let window = CurrentThreadWindow::open();
        let decoded = decode_document(&graph, model.id(), &profile).unwrap();
        let measured = window.close();
        assert_eq!(decoded, bytes);
        println!(
            "decode_document bytes={} spans={} {measured}",
            bytes.len(),
            model.cover().spans().len()
        );
    }
}
