<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-capnp

Move RDF 1.2 terms and datasets through Cap’n Proto without adding
Cap’n Proto to the RDF kernel. Import [the envelope](schema/rdf.capnp)
with its sibling [term schema](schema/terms.capnp). The release crate
contains the schemas and the generated Rust bindings. Its normal build
does not run a schema compiler or require another checkout.

| Operation | What stays live |
| --- | --- |
| `Unpacked::open` or `Document::from_reader`, then `Flat::term` | A borrowed frame or the caller’s reader. Text is borrowed and triple children are wire references. |
| `import_term` or `import_datasets` | An owned native term or dataset. It survives the end of the message lifetime. |
| `write_term` or `write_dataset` | The source view during the operation and the caller’s builder after it. Text is copied into the target without an owned term tree per root. |
| `TermSource`, `TermTarget` and the nested adapter | The caller’s independently generated schema. Its child handles never become dataset IDs. |
| `Unpacked::snapshot` or `Packed::snapshot` | The frame or unpacking workspace, plus a decoded dictionary and side graph index. The pack view borrows statement columns. |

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

`Unpacked::open` borrows exactly one standard unpacked frame from an
eight-byte-aligned input slice. For packed framing, give `Packed::open` the
wire limit and a mutable slice of `capnp::Word`. The reader expands into
that slice up to `Limits::bytes`. Both readers reject trailing data. Set
`Limits::reader_options` before opening a caller-owned reader. A generated
reader cannot retroactively change its transport traversal or nesting policy.
Retain the message and its backing storage until all borrowed reads finish.
Import typed values before an asynchronous handoff that releases the message.

The adapter bounds RDF term depth, wire records, lexical bytes, expansion
work and native live staging. Shared rows reduce wire size but do not remove
the work charge for repeated references. Nested target writes also charge
the path coordinates handed to the target. Native RDF failures preserve
their diagnostics. Pointer errors, unknown arms, invalid UTF-8, invalid term
positions and storage refusals remain distinguishable.

Match `Error::Overflow { resource, used, limit }` to inspect the demand
before narrowing, or `Error::Overflow { .. }` to handle every overflow.
The structured code is `rdf-capnp-overflow`. The `used` and `limit`
fields are unsigned 128-bit integers in the units named by `resource`.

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

## Query a snapshot

Use a snapshot when the consumer needs to run its own queries on a complete
dataset and the producer can reuse a pack. Choose typed pages for individual
answers, incremental reads or applications that need schema-level access to
each term. A single complete primary graph page at ordinal zero also supports
`Page::import_graph` for queries on an owned dataset. See the
[workload measurements](OPTIMIZATIONS.md#queryable-snapshots).

The [snapshot schema](schema/snapshot.capnp) has file ID
`0x9397bc8f4bdd7ea0`. Its envelope version is one and its Data field contains
one complete PurRDF pack. Pack versions one and two are independent of the
envelope version. Keep the original ordinals and defaults when adding fields.
The [application schema](schema/fixtures/transfer.capnp) uses its own root and
surrounds the Data field with a request number and source text.

The [standalone example](examples/snapshot.rs) sends a fixture with nested
triples, scoped blanks, a directional literal, one empty graph and two
graphs that occur only in the reifier and annotation tables. Run these
commands from the repository root with a writable output directory.

```sh
cargo run --locked -p purrdf-capnp --example snapshot -- produce schema standard > snapshot.bin
capnp decode crates/capnp/schema/snapshot.capnp Snapshot < snapshot.bin > snapshot.txt
capnp encode crates/capnp/schema/snapshot.capnp Snapshot < snapshot.txt > reference.bin
cargo run --locked -p purrdf-capnp --example snapshot -- consume schema standard < reference.bin
cargo run --locked -p purrdf-capnp --example snapshot -- produce caller packed > transfer.bin
capnp decode --packed crates/capnp/schema/fixtures/transfer.capnp Transfer < transfer.bin > transfer.txt
capnp encode --packed crates/capnp/schema/fixtures/transfer.capnp Transfer < transfer.txt > packed.bin
cargo run --locked -p purrdf-capnp --example snapshot -- consume caller packed < packed.bin
```

Append a pack path after `standard` or `packed` when producing to send cached
bytes. The example admits at most one MiB each for the pack, the wire frame
and the unpacked frame. Use `PreparedSnapshot::build` to finish all source
reads and canonicalization before writing to a builder. Use
`PreparedSnapshot::cached` to check a cache entry once. Both paths write via
`write` for this crate’s schema or a Data setter with `bytes()` for an
application schema. Each setter copies the payload into the builder once.
Serializing into a contiguous buffer adds a frame copy.

Use the [framing limits](#framing-and-admission) before obtaining the root. Call
`snapshot` on the reader or get the application `root` and pass its Data
field to `Snapshot::from_data`. Set `PackLimits` independently for total
payload size, dictionary entries, decoded text, rows, graphs, triple depth
and expanded occurrences. These logical limits do not measure heap capacity.

Structural opening admits exactly one pack, checks the section layout,
dictionary references, RDF term positions and postings, and rejects trailing bytes.
Query `view()`
directly while the reader and backing storage remain live. Use
`exact_digest()` for SHA-256 of the Data bytes alone. Call `view().verify`
under a canonicalization control to reconstruct RDF and compare its digest
with the claim in the pack header. A changed claim can pass structural
opening and changes the byte digest. Independent verification rejects it.

A graph can contain only reifier or annotation rows. The borrowed reader
in `purrdf-core` 5.1.2 lists such a graph but misses it in membership checks.
A fixed `GRAPH` query then returns no solution even when the restored dataset
has a matching row. Use `restore_pack` for these queries on that version.
The current reader checks both the triple partitions and the side tables.

Use `forward()` to reuse the admitted bytes without encoding or verifying
again. For a handoff beyond the message lifetime, reserve space with
`try_reserve_exact`, copy `forward().bytes()` into an owned vector and reopen
the slice with `Snapshot::from_data` at the destination.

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
