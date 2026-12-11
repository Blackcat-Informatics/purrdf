<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-capnp

Move RDF 1.2 terms and datasets through Cap’n Proto without adding
Cap’n Proto to the RDF kernel. Import [the envelope](schema/rdf.capnp)
with its sibling [term schema](schema/terms.capnp). The release crate
contains both schemas and the generated Rust bindings. Its normal build
does not run a schema compiler or require another checkout.

| Operation | What stays live |
| --- | --- |
| `Unpacked::open` or `Document::from_reader`, then `Flat::term` | A borrowed frame or the caller’s reader. Text is borrowed and triple children are wire references. |
| `import_term` or `import_datasets` | An owned native term or dataset. It survives the end of the message lifetime. |
| `write_term` or `write_dataset` | The source view during the operation and the caller’s builder after it. Text is copied into the target without an owned term tree per root. |
| `TermSource`, `TermTarget` and the nested adapter | The caller’s independently generated schema. Its child handles never become dataset IDs. |

The [reference example](examples/reference.rs) reads a fixture produced by
the Cap’n Proto CLI, validates its RDF values and graph layers, and writes a
message for an independent reader. The [nested example](examples/nested.rs)
uses an unrelated [application schema](schema/nested.capnp) to read a
quotation and write the same term into an application builder.

```sh
cargo test --locked -p purrdf-capnp --test roundtrip
cargo test --locked -p purrdf-capnp --example nested
cargo run --locked -p purrdf-capnp --example nested
cargo build --locked -p purrdf-capnp --target wasm32-unknown-unknown --lib
```

## Wire contract

The public schema IDs are `0xfc500ebda5b329b9` for the envelope and graph
layers and `0xe5284bd3ec70e2b0` for terms. Keep these IDs, type names that
determine implicit IDs, all field ordinals and all defaults unchanged.
Reserve zero for the unset arm. Set the envelope version to one. A missing
arm, an unsupported version and an unknown union discriminant have distinct
outcomes. Add fields at higher ordinals. Older readers ignore additive fields
but do not interpret a newly selected arm. The shipped fixtures test both.

Term rows are numbered from one and precede any term that refers to them.
Literal datatypes are IRI rows, not numeric type codes. Triple-term edges
are references, not assertions. Zero is invalid in a term position. Only
graph slots interpret zero as the default graph. Asserted statements,
reifiers, annotations and named-graph declarations are separate lists.
A standalone term references its root independently of statement lists.
The typed wire form does not carry source locations, loss records, host
capabilities, RPC methods or a queryable snapshot.

A blank belongs to a message-local scope and label. Combining inputs remaps
each source scope independently, even when their numbers and labels agree.
Bound blank tokens in composite literals use the same scopes. Rebinding
preserves the surrounding lexical form. Ordinary literal forms, including
distinct numeric spellings, stay unchanged. A language-tagged literal's
datatype row must agree with its language and direction.

For a given view order, the writer visits asserted rows, reifiers,
annotations and graph declarations in that order. It emits terms on first
encounter after their children. RDF-equivalent views with different
enumeration orders need not produce identical bytes. For byte reproducibility
also use the same Cap’n Proto runtime, segment policy and framing. Adapter
bytes are not Cap’n Proto canonicalization or an RDF canonical digest.

## Framing and admission

`Unpacked::open` borrows exactly one standard unpacked frame from an aligned
input slice and rejects trailing data. For packed framing, choose the Cap’n
Proto runtime’s packed reader and bound the input before decoding. Set
`Limits::reader_options` before opening a caller-owned reader. A generated
reader cannot retroactively change its transport traversal or nesting policy.
Retain the message until its borrowed fields have been consumed. Import
before a handoff that cannot keep the message alive.

The adapter bounds RDF term depth, wire records, lexical bytes, expansion
work and native live staging. Shared rows reduce wire size but do not remove
the work charge for repeated references. Nested target writes also charge
the path coordinates handed to the target. Native RDF failures preserve
their diagnostics. Pointer errors, unknown arms, invalid UTF-8, invalid term
positions and storage refusals remain distinguishable.

Term import uses the native event interner. This boundary resolves message
references and binds blank scopes before passing borrowed data to it. The
child-before-parent table does not require the general event sink's
out-of-order buffering. An unsuccessful import never returns a partial
term or dataset. A failed
write preflight leaves an existing target unchanged. The portable writer sets
the version to zero while emitting and to one on completion. If a late
backing read or a nested target callback fails, discard the changed target.
There is no success receipt or rollback promise for caller-owned callbacks.

## SPARQL result pages

The [result schema](schema/results.capnp) has file ID `0xcb3386e2f15874a9`
and version one. It imports the same term table as the RDF envelope. Each
page owns its reference namespace and carries its projected SELECT columns,
ASK presence or graph records. A zero SELECT cell is unbound. Named-graph
declarations, asserted statements, reifiers and annotations retain separate
record kinds. The primary or auxiliary membership tag is independent of both
record kind and the RDF graph coordinate.

`write_graph_page` takes an ordered window of records from one owning
`DatasetView`. `graph_items` exposes all four native record streams with a
caller-selected membership tag. The writer resolves source-local IDs and
shares native terms without making an owned tree for each occurrence.
`write_retained_select_page` borrows the evaluator's solution rows and accepts
an explicit auxiliary window from the same result. Both windows keep their
source order. A repeated solution is not a repeated term-table row and is
never removed.

The prepared and fallible SELECT cursor entry points advance at most the
requested number of solution rows. A full page reports continuation without
settling the source. Only a terminal read settles the cursor, so a complete
final page can have no rows. The page ordinal does not assert completeness.
Incomplete pages carry the native stop category and its lower, upper or
withheld certificate. Rows in a continued page do not have a final
certificate. A failed read preserves its typed cause locally and returns
no completed page. Discard the cursor and scratch builder after an error.

`Unpacked::page` borrows the page with the message still live.
`Page::materialize` detaches an owned term store and row coordinates. Their
term IDs belong to that store alone. Expanded work is charged for every
reference, including duplicates, before a native result can be returned.
The [separate-lifetime example](examples/result_page.rs) releases the
evaluator's result before reading the new message. Pass an output path to
save the frame for an independent reader.

```sh
cargo run --locked -p purrdf-capnp --example result_page -- result.bin
capnp decode crates/capnp/schema/results.capnp Page < result.bin
```

## Reference interchange and regeneration

The commands use Cap’n Proto 1.5.0. The binary fixtures are the standard
unpacked encodings of their sibling text files. Run from the repository root
with a caller-owned scratch directory available for the output files.

```sh
capnp encode crates/capnp/schema/rdf.capnp Message < crates/capnp/schema/fixtures/reference.txt > reference.bin
cargo run --locked -p purrdf-capnp --example reference -- reference.bin > rust.bin
capnp decode crates/capnp/schema/rdf.capnp Message < rust.bin > rust.txt
capnp encode crates/capnp/schema/rdf.capnp Message < rust.txt > reconstructed.bin
cargo run --locked -p purrdf-capnp --example reference -- reconstructed.bin > checked.bin
cmp rust.bin checked.bin
```

Use `schema/fixtures/evolved.capnp` instead of `schema/rdf.capnp` to read
the same Rust bytes with the additive-schema reader. That schema has an
additional scalar field and union arm. The old reader test imports a known
arm with the extra field and refuses the new arm.

Regenerate Rust bindings when a schema changes. From `crates/capnp`, run
`cargo run --locked --manifest-path codegen/Cargo.toml` with the Cap’n Proto
CLI and the workspace's Rust formatter installed. This isolated generator
is not a runtime build dependency.

The adapter adds `capnp` to the runtime and uses the native evaluator for
retained results and cursor completion. The evaluator adds native
`getrandom` for entropy-backed SPARQL functions. The wire encoding of a
given result does not read entropy. The adapter also inherits regex and stack
probes. The adapter has no build dependencies. An optional edge retains
`embedded-io` in the lockfile, but the released graph does not enable or build
it. See the
[optimization guide](OPTIMIZATIONS.md) and [sources](PROVENANCE.md).

## License

The code is available under `MIT OR Apache-2.0 OR MulanPSL-2.0`.
The documentation is available under `CC-BY-4.0`.
See [distribution grants](licenses/).
