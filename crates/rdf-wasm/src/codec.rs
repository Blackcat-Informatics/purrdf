// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Format-name resolution for the native text codecs.
//!
//! Delegates to the ONE core registry (`purrdf::classify`), so the wasm surface accepts
//! exactly the spellings every other first-party surface does — including JSON-LD and
//! YAML-LD — and there is no second, drifting format table. The codecs ride purrdf's
//! wasm-clean native codec stack — no persistent store and no purrdf-gts RDF-codec feature.

/// Resolve a caller-supplied format string to a canonical media type.
///
/// Keeps the host's advice and the original registry diagnostic.
pub(crate) fn resolve_media_type(format: &str) -> Result<&'static str, purrdf::RdfDiagnostic> {
    resolve_format(format).map(purrdf::NativeRdfFormat::media_type)
}

/// Resolve a caller-supplied format string to the typed
/// [`NativeRdfFormat`](purrdf::NativeRdfFormat).
///
/// The typed twin of [`resolve_media_type`], for the call sites that must ask the
/// format a QUESTION — most importantly `supports_datasets()`, which decides whether a
/// graph-carrying result can be serialized at all. Re-deriving that from the media-type
/// string would be a second, drifting format table; this is the same single `classify`
/// registry, one step earlier.
pub(crate) fn resolve_format(
    format: &str,
) -> Result<purrdf::NativeRdfFormat, purrdf::RdfDiagnostic> {
    purrdf::classify(format).map_err(|cause| {
        if cause.storage_error().is_some() {
            return cause;
        }
        purrdf::RdfDiagnostic::from_native_error(
            "native-codec-unsupported-format",
            format!(
                "unsupported RDF format {format:?} (use turtle/ntriples/nquads/trig/rdfxml/\
             trix/hextuples/jsonld/yamlld or their media types)"
            ),
            cause,
        )
        .unwrap_or_else(Into::into)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_names_and_media_types_resolve() {
        assert_eq!(resolve_media_type("ttl").unwrap(), "text/turtle");
        assert_eq!(resolve_media_type("Turtle").unwrap(), "text/turtle");
        assert_eq!(resolve_media_type("text/turtle").unwrap(), "text/turtle");
        assert_eq!(resolve_media_type("nq").unwrap(), "application/n-quads");
        // Both RDF/XML spellings the wasm resolver historically accepted still resolve
        // (absorbed into the core registry), so delegation drops nothing.
        assert_eq!(
            resolve_media_type("rdf/xml").unwrap(),
            "application/rdf+xml"
        );
        assert_eq!(resolve_media_type("rdfxml").unwrap(), "application/rdf+xml");
    }

    #[test]
    fn jsonld_and_yamlld_now_resolve() {
        assert_eq!(resolve_media_type("jsonld").unwrap(), "application/ld+json");
        assert_eq!(
            resolve_media_type("application/ld+json").unwrap(),
            "application/ld+json"
        );
        assert_eq!(
            resolve_media_type("yaml-ld").unwrap(),
            "application/ld+yaml"
        );
        assert_eq!(resolve_media_type("yamlld").unwrap(), "application/ld+yaml");
    }

    #[test]
    fn unknown_format_is_an_error() {
        assert!(resolve_media_type("application/json").is_err());
    }
}
