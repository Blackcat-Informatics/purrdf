<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Map an application model to XML

Select `purrdf_model::xml::Xml` for application data. The adapter uses the
same `Encode`, `Decode` and `Describe` contracts as other model codecs. Its
layout specifies the root element and how XML names and content map to the
application's fields. It needs neither an RDF vocabulary nor a dataset.

```rust
use purrdf_model::xml::{Element, Limits, Name, Xml};
use purrdf_model::{InputLimits, decode, encode};

static LABEL: Element = Element::Scalar(Name {
    namespace: Some("https://example.org/labels"),
    local: "label",
});
let xml = Xml::new(&LABEL, Limits::default());
let limits = InputLimits { max_bytes: 4_096 };
let value: String = decode(
    &xml,
    br#"<d:label xmlns:d="https://example.org/labels">cat &amp; dog</d:label>"#,
    limits,
)?;
assert_eq!(value, "cat & dog");
let mut fresh = Vec::new();
encode(&xml, &value, &mut fresh)?;
assert_eq!(decode::<String>(&xml, &fresh, limits)?, value);
# Ok::<(), purrdf_model::ModelError>(())
```

`Element::Scalar` reads or writes text alone. `Element::Record` maps
attributes and element content separately. A name is a namespace and a local
name. Prefixes are not identities, and unprefixed attributes never inherit the
default namespace. An absent attribute or single child leaves its model field
absent. A repeated child maps to a sequence, including an empty sequence.

- `Content::Text` maps the whole character value to one field and rejects
  child elements.
- `Content::Children` maps consecutive child groups in layout order. XML
  whitespace in that element is treated as formatting. Other text and
  unrepresented children are refused at their source offsets.
- `Content::Ordered` maps each run of text and each child to a newtype variant
  of a single sequence. Text and children retain their order, including
  whitespace. Empty or adjacent text variants are refused on output because
  XML cannot recover those separate runs. Map each child on its expanded name
  and each alternative on its model variant name.

XML text arrives as owned strings, or as a primitive chosen by the model.
Boolean and numeric fields use their Rust lexical forms. Comments,
processing instructions, the original prefix spelling and formatting are
not model data. Use the lexical document reader for applications that need
its additional XML information. XML output is fresh UTF-8 with deterministic
prefixes. A sink failure or a later serialization error can leave a prefix.

The native reader accepts its supported encodings, checks XML well-formedness
and resolves namespaces. The model adapter refuses a document type declaration.
It takes a separate bound on staged model storage and XML depth. The caller
also sets a byte ceiling through `InputLimits`. A model mapping refusal retains
its reason and the byte offset in the original encoded input.

## RDF/XML

For RDF data, select `NativeRdfFormat::RdfXml` on the native
[`purrdf-rdf` codec](../rdf/README.md). That API interprets RDF statements
instead of mapping application fields.

```rust
use purrdf_rdf::{NativeRdfFormat, dataset_from_bytes};

let input = br#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
                         xmlns:ex="https://example.org/">
  <rdf:Description rdf:about="https://example.org/item">
    <ex:label>cat</ex:label>
  </rdf:Description>
</rdf:RDF>"#;
let dataset = dataset_from_bytes(input, NativeRdfFormat::RdfXml)?;
assert_eq!(dataset.quad_count(), 1);
# Ok::<(), purrdf_rdf::RdfDiagnostic>(())
```

Run the executable examples with `cargo test -p purrdf-model --doc xml` and
`cargo test -p purrdf-rdf --doc dataset_from_bytes`. The
[`typed_xml` integration tests](tests/typed_xml.rs) execute the grouped and
ordered mappings against the same input.

## Dependency closure

The XML adapter is part of `purrdf-model`. It uses `purrdf-lex` for XML and
fallible storage and `thin-rust-error` for structured error inspection. Lex
uses `purrdf-hash` and `thin-rust-error`. The adapter adds no Cargo dependency edges or build
dependencies. The model crate's `purrdf-model-derive` dependency runs on the
compiler host and adds no runtime library. The one registry
package of the standalone closure is `thin-rust-error`, first-party code with no
dependency of its own. The closure has no third-party package, and does not depend on `purrdf-core`
or `purrdf-rdf`.
