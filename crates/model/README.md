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

## Stream independent documents

Use `stream::Reader` and `stream::Writer` with a byte ceiling per payload.
Choose `Framing::Lines` for compact JSON or `Framing::LengthPrefixed` for
binary and multiline formats. The latter puts the payload length in an
eight-byte little-endian unsigned integer before each document.

```rust
use purrdf_model::{InputLimits, json::Json, stream::{Framing, Reader, Writer}};

fn main() -> Result<(), purrdf_model::ModelError> {
    let mut source = &b"\"one\"\n\"two\"\n"[..];
    let mut reader = Reader::new(Framing::Lines, InputLimits { max_bytes: 64 });
    let mut writer = Writer::new(Framing::Lines, 64);
    let codec = Json::default();
    let mut output = Vec::new();
    while let Some(name) = reader.read::<&str>(&codec, &mut source)? {
        writer.stage(&codec, &name)?;
        writer.drain(&mut output)?;
    }
    assert_eq!(output, b"\"one\"\n\"two\"\n");
    Ok(())
}
```

The reader can read ahead. A borrowed value must be consumed before the next
read. A codec refusal consumes one frame. Discard the reader after a framing
refusal. Use `next_bytes` for a decoder that accepts a borrowed slice.
Staging holds one complete payload and framing bytes. For a single document
that can stream directly to its destination, use `encode` with a sink.

For asynchronous transport, pass an async closure to `read_async`,
`next_bytes_async` or `drain_async`. Each call supplies one buffer and expects
an `io::Result<usize>` with the completed byte count. A zero read signals
EOF. A pending operation must be safe to cancel without transferring bytes.
Resume with the same reader or drain the pending suffix of the writer.
The transport supplies its own executor and backpressure. `read_async`
borrows a `Sync` codec across the await. For a thread-local codec, await
`next_bytes_async` and pass the returned slice to `decode`.

## Strict JSON records

Use `purrdf_model::json_record!` to map a fixed object with the Lex
`FromJson` and `ToJson` traits. A constructor can validate the typed fields
and return its native failure. For conditional fields, `json::tagged`
reads the discriminator and returns the reader for the selected variant.
Use `json::write_record` for compact JSON under a byte ceiling. Borrowed
records and sequences share the default JSON reader depth limit of 128.
A depth refusal reports the attempted count and limit.

Inspect failures through `thin_rust_error::StructuredError`. The
visitor borrows the model path, typed operands and nested causes. Keep
the error until inspection ends. Use `Display` for human-readable output.

## Build and test

```bash
cargo test -p purrdf-model --lib --example independent_codec
cargo run -p purrdf-model --example independent_codec
cargo clippy -p purrdf-model --all-targets -- -D warnings
```

## Dependencies

The standalone runtime uses `thin-rust-error` for structured errors,
`purrdf-hash` for shared kernels,
`purrdf-lex` for fallible storage and lexical processing, and `purrdf-xsd`
for exact values. The host proc macro `purrdf-model-derive` depends on
`purrdf-hash`. Inspect the standalone consumer with
`cargo tree -e normal,build --target all`. Its runtime and derive require
no third-party Cargo package. RDF and document carriers have their own
dependency graphs.

Vectors map to sequences, including vectors of octets. Use a borrowed slice
or `Cow<[u8]>` for a binary scalar, or `Bytes` for an owned one. For text, use a borrowed string slice
when the codec can borrow, `Cow<str>` when it may transform the input, or
`String` when the model owns the text.

Fixed arrays `[T; N]` map to sequences and refuse input of another length.
Tuples of one to twelve members map to tuples and refuse another arity.
`Box<T>` is transparent. `usize` and `isize` use the 64-bit model width on
every target, and decoding refuses a value outside the platform's range with
a typed error. The map type is `OrderedMap<K, V>`, which maps to maps with
typed keys, so each adapter decides which key types it can carry. It keeps its
entries in key order in resident storage admitted through the workspace
allocation interfaces, so an insertion that the allocator refuses is a typed
storage error that leaves the map unchanged. A map is written in key order.
The standard `BTreeMap` has no fallible insertion and has no mapping. Hash maps
have no mapping: a hasher with a known seed lets input choose colliding keys,
and a randomly seeded hasher breaks byte determinism. A key that occurs twice
in the input is refused at its entry.

## Enum representations

An enum without a tag setting uses the external representation in every
self-describing model codec. A unit variant is its name as text. Any other
variant is a map with one text key, the variant name, whose value is the
payload: the value of a newtype variant, a tuple for a tuple variant and a
record for a record variant. Readers accept a read alias in place of the
variant name. Because a unit variant is text, it can also key a map in every
format that has text keys.

The table shows a field `mode` holding each variant shape. YAML output uses
flow layout with explicit keys, and TOML output uses dotted keys.

| Variant | JSON | YAML | TOML |
| --- | --- | --- | --- |
| `Stop` | `"mode":"Stop"` | `? "mode" : "Stop"` | `"mode" = "Stop"` |
| `Wait(5)` | `"mode":{"Wait":5}` | `? "mode" : {? "Wait" : 5}` | `"mode"."Wait" = 5` |
| `Move(-1, 2)` | `"mode":{"Move":[-1,2]}` | `? "mode" : {? "Move" : [-1, 2]}` | `"mode"."Move" = [-1, 2]` |
| `Say { text }` | `"mode":{"Say":{"text":"hi"}}` | `? "mode" : {? "Say" : {? "text" : "hi"}}` | `"mode"."Say"."text" = "hi"` |

CBOR uses the same structure: a text string for a unit variant and a
one-entry map from the variant name to the payload otherwise.

`ExternalEnumWriter` and `ExternalEnumReader` implement this representation
over any adapter that carries text, text-keyed maps, tuples and records, so an
independent codec can reuse it. The reader refuses an unknown variant name, a
unit variant written as a map, a payload variant written as text and a variant
map with more than one member, each at the model path of the variant. The
writer refuses a value whose variant has begun but not ended, and after any
refused event, its own or the inner writer's, it refuses further events and
cannot finish. The wrapped reader or writer implements `DocumentStorage`,
which lends the adapter its document allocation account: the adapter's frame
stack counts against the same ceiling, is refused with a storage error when
the two do not fit together, and is released when the root value completes.
The internal, adjacent and untagged representations need input buffering that
these streaming codecs do not provide, so they are refused with a typed error
when written. The XML codec keeps its own element-based variant mapping
described in [the XML mapping guide](XML.md).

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

## Fixed state layouts

`purrdf_model::layout` compiles a logical schema and its physical placement
into one field-access table over a byte image. A `LayoutSpec` declares
fields, records, enum dictionaries, tables of immutable values and the bit
offset and stride of every field. `Layout::compile` validates the whole
declaration before any span exists: unique identifiers and names, resolved
dictionaries, tables and presence targets, widths of 1 to 64 bits, strides
that cover their elements, alignment of byte strings and big-endian fields,
spans inside the image without integer overflow, and no shared bit between
fields or reserved regions.

Shared bits are decided on the element arithmetic of each pair of runs, not by
visiting elements: two elements meet exactly when the difference of their
starts lies in a window of at most `width_a + width_b - 1` values and is a
multiple of the gcd of the two strides, and each such candidate difference is
solved as a linear congruence over the element indices. The refusal reports
the first shared bit and the occupant that starts earlier. The check compares
every pair of runs whose bounding intervals meet, so its cost is quadratic in
the number of runs and independent of the number of elements a run declares.
It does depend on element width: a pair of interleaved arrays may need at most
2^22 candidate differences, about `(width_a + width_b) / gcd(stride_a, stride_b)`.
A pair above that is decided element by element when its shorter array has at
most 2^22 elements. Only a pair that exceeds the limit on both counts is refused
with `LayoutError::OverlapCheckTooCostly`, naming the pair, the cheaper count and
the limit.
Strides that share a large factor, as aligned power-of-two strides do, stay far
below it whatever the element width.

A required enum field admits code zero and a required reference field has at
least one table entry, because a new image is all zero and each such field
must read back under its own layout. A presence map governs its field's
absence, so a governed field is exempt.

A field handle resolves an identifier once; with an element index it
addresses an exact bit span. `StateImage` reads and writes typed values
through those handles. Writes are masked: a two-bit code changes two bits of
one byte, and padding, reserved bits and neighbouring elements keep their
values. Every value is checked before the first byte changes, so a refused
scalar, bulk, record or patch write leaves the image unchanged.

Image bit `b` is bit `b % 8` of byte `b / 8`, from the least significant bit.
Integers are little-endian unless a byte-aligned field is declared big-endian.
Signed values are two's complement. Padding is zero in a canonical image and
an absent element stores zero; `StateImage::open` refuses bytes that are not
canonical. The domain has no floating-point kind: a measured quantity is a
scaled integer with a decimal exponent and a caller-supplied unit.

The schema pin and layout pin are BLAKE3 digests of the declaration, so a
release can pin them and `Layout::compile_pinned` refuses a changed
declaration. Handles and patches are bound to the layout pin, and patches to
the image epoch. Moving an image to another layout with `relayout` carries
compatible fields and advances the epoch. A scaled field is compatible only
when its unit identifier is unchanged, since the same count under another unit
has another meaning.

`StateImage::apply` refuses a patch staged against another instance or epoch,
and the refusal carries both complete epochs. `StateImage::as_bytes` borrows
the image and `StateImage::into_bytes` moves it out, so neither copies it.

The fixtures in `tests/layout.rs` publish the 132-byte pair image, the
256-byte two-bit status image and an image of every kind as hex goldens under
`tests/golden/`. `cargo bench -p purrdf-model --bench layout` compares
checked writes with the hand-written byte operations they replace.

## Binding a model to a resource

On a named record, use `#[model(crate = ::purrdf::model, resource = ::purrdf::resource)]`
with the umbrella derive. The SHACL generator uses the same attribute.
Supply the class, predicates and cardinalities in a separate `Mapping`.
Field names follow the canonical document rename. A scalar is required,
`Option` is optional and a vector follows the mapping's set or list semantics.
A flattened record shares the reader and writer. Skipped fields use their defaults.
Document aliases do not introduce alternative RDF predicates.

A `ResourceRef` carries its subject, exact graph and optional target class.
A document represents each native term as a preorder sequence of IRI,
scoped blank, literal and triple parts. A triple consumes three child terms.
Writing a document never follows references or includes a resource's
separate statement layer. Use a resource edit to preserve that layer.

## Editing a source document

Call the JSON, TOML or YAML carrier's `Document::edit::<T>` with the
original profile and a slice of `edit::Edit`. An empty slice returns the
borrowed source. Use `Set` with decoded field names and array indices to
replace a scalar, including an array member. Use `Insert` with the path of an
existing mapping, empty for the root, to add one absent scalar field. JSON adds
the field after the last member of an object. TOML extends inline tables and
dotted assignments using the original key path and placement. It adds a root
field before the first line and a declared table field after its header. A
table implied by a descendant header receives its own header if the source
has no dotted assignment through it. YAML adds a field before the first entry
of a block or flow mapping, including a mapping that is a sequence item.
Text, Boolean and finite numeric changes use a common token spelling subject
to the native grammar.
The carrier checks the revised source and returns its decoded value with
the bytes. Analyze those bytes to obtain the revised cover identity.

Paths name source keys, including any alias actually used in the document.
Edits require unique occurrences and disjoint spans. YAML editing accepts
one document and explicit, untagged, non-block scalar targets outside
shared anchors and aliases. A conflict retains byte positions.
Fresh encoding is independent of source preservation.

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
| `json::Json` | Records and text-keyed maps, sequences, finite numbers, exact integer lexemes and borrowed unescaped text. `null` represents unit or absence in the selected model. | Binary scalars, temporal values, non-text map keys, a present option whose value encodes as `null`, and non-finite floats. |
| `cbor::Cbor` | Typed keys, distinct text and byte strings, wide integers, floats and explicit option arrays. Definite text and byte strings can borrow the input. | Temporal values and tags with no native typed representation. |
| `yaml::Yaml` | Single documents and streams, Core scalar map keys, records, sequences, finite numbers, null and bounded alias expansion. | Binary scalars, temporal values, collection keys, non-Core tags and a present option whose value encodes as null. |
| `purrdf_toml::typed::Toml` | Tables and text-keyed maps, arrays, exact integers, finite floats and the four TOML date and time kinds with their validated spelling. Absent keys are absent options. | A null, a present option that encodes as null and a map or array element with no TOML spelling. |
| `xml::Xml` | Elements and attributes under an explicit layout, with namespace-aware names and repeated children as sequences. | Any field the layout does not place. See [the XML mapping guide](XML.md). |
| `purrdf::resource` | Caller-mapped named or default graph resources, canonical XSD values, RDF lists and references. Native fields retain original RDF term identity and statement metadata stays in a separate layer. | Mapping a directional, language-tagged or noncanonical literal to a plain Rust string or number. Select a `NativeTerm` field to retain the original RDF term. |

A TOML local date-time decoded into the typed `LocalDateTime` is refused by
the JSON and CBOR writers at its field path. Encode its validated spelling as
text to carry the value. The `purrdf-toml` typed test
`json_and_cbor_require_an_explicit_temporal_representation` asserts the
refusal with `check_encoding`, the text representation, and the parse back to
the original kind.

See the umbrella
[literal fidelity example](https://github.com/Blackcat-Informatics/purrdf/blob/main/crates/purrdf/examples/model_fidelity.rs)
for a located refusal and an explicitly selected native round trip. The
[isolated comparison](https://github.com/Blackcat-Informatics/purrdf/blob/main/docs/examples/model-comparison/README.md)
measures latency and allocation for borrowed JSON records from a source checkout.

## License

Code: MIT OR Apache-2.0 OR MulanPSL-2.0. Documentation: CC-BY-4.0.
The crate offers (MIT OR Apache-2.0 OR MulanPSL-2.0) AND CC-BY-4.0.
