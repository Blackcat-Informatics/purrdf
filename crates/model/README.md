<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-model

A standalone typed model and codec contract for PurRDF.

An application implements `Encode`, `Decode` and `Describe` for its own types
without importing the umbrella crate or the query engine. Those mappings
exchange typed events with a format adapter and do not need an intermediate
document or dataset. The adapter decides how to represent typed map keys,
compound shapes and values it cannot carry.

A `Codec` reads from a borrowed slice and writes into a caller-owned `Sink`
or standard writer. The public decode function checks its input byte ceiling
before opening the reader. Format adapters define separate work, storage and
nesting limits as needed. Errors retain the model path and any native cause.
Output is not transactional. A failed write or finalization can leave a
prefix, including bytes accepted from the value that failed.

## Read and write a configuration

Add `purrdf-model` as a direct dependency when the application does not need
the RDF engine. The [wire configuration example](examples/wire_config.rs)
reads a borrowed server name from JSON, supplies a default for an absent
port, and writes the same value as JSON and CBOR. The example runs with
`cargo run -p purrdf-model --example wire_config` in a source checkout.

An application already depending on the umbrella crate can import the same
types and functions from [`purrdf::model`](https://docs.rs/purrdf/latest/purrdf/model/).
In that case set `#[model(crate = ::purrdf::model)]` on derived application
types so generated code names the re-exported runtime.

Use [the XML mapping guide](XML.md) for namespace-aware application documents.

## Build and test

```bash
cargo test -p purrdf-model --lib --example independent_codec
cargo run -p purrdf-model --example independent_codec
cargo clippy -p purrdf-model --all-targets -- -D warnings
```

## Dependencies

The normal dependency closure contains `purrdf-hash` for structured error
inspection and `purrdf-lex` for fallible storage. `purrdf-model-derive` runs on
the compiler host and adds no runtime library. The closure contains no external
Cargo packages or build scripts.

Vectors map to sequences, including vectors of octets. Use a borrowed slice
or `Cow<[u8]>` for a binary scalar. For text, use a borrowed string slice
when the codec can borrow, `Cow<str>` when it may transform the input, or
`String` when the model owns the text.

The [independent codec example](examples/independent_codec.rs) implements a
borrowing application model and a separate binary codec using only the
public interfaces. It checks the input byte ceiling, retained output prefixes,
short writes and an incomplete record. A second model using `#[derive(Model)]`
round-trips through both the independent codec and the built-in JSON codec.
See [the optimization guide](OPTIMIZATIONS.md) for the performance contract.

## Derive a model

`#[derive(Model)]` implements `Encode`, `Decode` and `Describe` for unit,
named-field and positional structs, newtypes, and enums. Model generics and
where clauses remain in force. Borrowing model fields may use lifetimes shorter
than the original input.

For example, a mapping previously declared for a format-specific serialization
library can move to model events without changing the application's field type.

```rust,ignore
#[derive(serde::Serialize, serde::Deserialize)]
struct Server<'a> {
    #[serde(rename = "host", alias = "server")]
    address: &'a str,
}
```

```rust
use purrdf_model::Model;

#[derive(Model)]
struct Server<'a> {
    #[model(rename = "host", alias = "server")]
    address: &'a str,
}
```

When the dependency is renamed, point the generated code at its actual crate
path, for example `#[model(crate = ::my_model_runtime)]`. A Rust path or an
equivalent string is accepted. The derive itself is imported normally from
that crate.

| Setting | Meaning |
| --- | --- |
| `rename = "name"` | Change the model name for a declaration, named field or variant. |
| `alias = "name"` | Accept an additional input spelling for a field or variant. Repeat for multiple aliases. |
| `default`, `default = path` | Use `Default::default` or call the given zero-argument function only when a field is absent. On positional fields this applies to the omitted tail. |
| `skip` | Do not read or write the field. Supply a default when constructing the Rust value. |
| `flatten` | Splice a named child record's fields into the parent at this position. The child must implement the record traits. A name claimed by two fields is an error, including aliases. |
| `with = path` | Delegate the field mapping to a module exposing `describe()`, `encode(&field, path, writer)`, and `decode(path, reader)` with the corresponding public trait signatures. |
| `tag = "kind"` | Carry the selected variant's tag in the same record as the payload. Accepts unit and named-field alternatives. The tag cannot also identify a payload field. |
| `tag = "kind", content = "payload"` | Carry the tag and payload in separate fields. Accepts every variant payload shape. |
| `untagged` | Carry only the payload. The adapter must select an unambiguous alternative or report a typed refusal. |

An enum with no tag setting uses the adapter's external variant form and
exchanges `Compound::Variant` events, including when its description carries
aliases. Ordinals follow declaration order, independently of Rust
discriminants. The adapter must support the chosen representation or return
an error. Mapped descriptions expose read aliases, required members, defaulted
positions, and flattened child descriptions so an untagged adapter can
distinguish alternatives without changing the model's field rules.
Unknown record fields are refused. An alias and its canonical spelling fill the
same slot and cannot both occur.

For a generic recursive field, write the model type as `Self`, its bare
name, or its `self::` path. Other qualified paths are treated as distinct
types because the derive cannot resolve their targets.

When a hand-written decoder requires the input lifetime to match the field's
lifetime exactly, use `with` to select a conversion. A forwarding reader can
shorten the borrow on each returned event before calling the field's decoder.

The [derived configuration example](examples/derived_config.rs) combines
renaming, borrowing, flattening, a generic field, a tagged enum, and custom
conversion. Its adapter exchanges typed events directly. A document codec can
instead supply and consume those events using a wire format.

## Format capabilities

The model description names the application value, not a guarantee that all
of its instances fit a format. For example, a floating-point field containing
a finite value can fit JSON even though a non-finite instance cannot.
Use `check_encoding` on the original typed value to run a `Codec` writer
without retaining its output. A refusal keeps the field or element path.
This check does not recover information discarded before encoding. Select
an explicit representation and decode its result when checking a round trip.

| Adapter | Native representation | Requires another application representation |
| --- | --- | --- |
| `json::Json` | Records and text-keyed maps, sequences, finite numbers, exact integer lexemes and borrowed unescaped text. `null` represents unit or absence in the selected model. | Binary scalars, non-text map keys, a present option whose value encodes as `null`, non-finite floats and enum compounds. |
| `cbor::Cbor` | Typed keys, distinct text and byte strings, wide integers, floats and explicit option arrays. Definite text and byte strings can borrow the input. | Enum compounds and tags with no native typed representation. |
| `yaml::Yaml` | Single documents and streams, Core scalar map keys, records, sequences, finite numbers, null and bounded alias expansion. | Binary scalars, collection keys, enum compounds, non-Core tags and a present option whose value encodes as null. |
| `purrdf::resource` | Caller-mapped named or default graph resources, canonical XSD values, RDF lists and references. Native fields retain original RDF term identity and statement metadata stays in a separate layer. | Mapping a directional, language-tagged or noncanonical literal to a plain Rust string or number. Select a native `TermValue` field to retain the original RDF term. |

See the umbrella
[literal fidelity example](https://github.com/Blackcat-Informatics/purrdf/blob/main/crates/purrdf/examples/model_fidelity.rs)
for a located refusal and an explicitly selected native round trip. The
[isolated comparison](https://github.com/Blackcat-Informatics/purrdf/blob/main/docs/examples/model-comparison/README.md)
measures latency and allocation for borrowed JSON records from a source checkout.

## License

Code: MIT OR Apache-2.0 OR MulanPSL-2.0. Documentation: CC-BY-4.0.
The crate offers (MIT OR Apache-2.0 OR MulanPSL-2.0) AND CC-BY-4.0.
