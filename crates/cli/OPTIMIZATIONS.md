<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing the `purrdf` command

`purrdf-cli` builds the `purrdf` binary, a thin command over the one engine. See the
[README](./README.md) for every subcommand. The command is native only.

## Automatic

- `serve` verifies the archive at activation and retains one body per
  distinct site pin. A request holds a reference to the selected release
  through its response. Each public or private listener uses four workers.
  Each worker accepts one connection at a time and can retain one previous
  table while a reload activates a new one. Further connections wait in
  the operating system's listen queue. Each socket read and write sets
  its timeout to the remaining connection budget. The host allocates the
  new shared table before taking the write lock and retires the previous
  table after unlocking. Header parsing borrows the request bytes.
  The writer stages response headers in a 1 KiB stack buffer. If they
  exceed that space, it writes them directly to the connection. The
  body always comes from the selected table.
  A public shard export reads one approved source file at a time
  and retains the projected partitions until it checks the set.
  All source reads share a byte limit and a labelling budget.
  Bounded file reads keep the stream on the stack. The host reserves
  the path for diagnostics before reading the contents.
- **Pack inputs are zero-copy.** A pack file on disk is opened read-only and
  memory-mapped, verified end to end (`verify_pack`, fail-closed) and handed to the
  engine without materializing a dataset, for `convert` passthroughs, `query` and
  serialization.
- **`pack` to `pack` is a verified byte passthrough** with no decode and re-encode.
- A pack on stdin is read into a buffer and verified the same way, so it costs one
  owned buffer.
- `yaml-source` export uses the existing streamed serializer, with a separate 64 KiB
  staging window.
- Output is byte-deterministic, and the same engine hashing and interning apply as in
  the library.

- **The command line is read by one table-driven parser** (`thin-rust-args`) with no procedural macro and one
  dependency, the dependency-free `thin-rust-error`. Reading the largest accepted invocation (a
  `query` naming about forty options) costs microseconds, and a clean build of the command
  compiles no macro crate for argument parsing.

## Opt-in

- The Linux Files adapter holds a descriptor for each directory and
  regular file during construction. Verification streams file bytes and
  keeps inode identities and sorted names for the active directories.
  Account for the descriptor limit before choosing a tree size.

- **Shape figures without canonical labelling.** `shape --no-labelling`
  keeps the structural counts, histograms and written language-tag census
  without building canonical report lines. Pack certification still uses a
  temporary dataset. Shape measurement admits its indexes before growth, and
  the bounded privacy check works on the fixed report schema rather than the
  source rows. See the [shape contract](README.md#shape) for source and scratch
  memory.

- **Use the pack container for repeated reads.** Convert once, then query the pack:

  ```sh
  purrdf --canonical-search unlimited --canonicalization-receipts canon.json \
    convert people.ttl people.purrpck
  purrdf --canonical-search unlimited --canonicalization-receipts canon.json \
    query --data people.purrpck --results-format tsv 'SELECT * WHERE { ?s ?p ?o } LIMIT 10'
  ```

  Canonicalizing paths (pack input verification, pack output, `convert --canonical`,
  `consistency`, SHACL product creation) require `--canonical-search POLICY`
  (`unlimited` or a decimal `u64`) and `--canonicalization-receipts DEST`. Ordinary
  native conversions need neither flag. The example is unrun.
- **Prepared SHACL products.** `purrdf shacl pack` writes a prepared product and
  `purrdf validate --shapes-product` restores it, so shapes are not re-prepared per run.
- **Query governors** bound what a query may cost: `--fuel`, `--deadline`,
  `--max-answers`, `--max-intermediate-cells`, `--max-scratch-bytes`,
  `--max-remote-requests`. A trip exits 3 with the certified answers on stdout and a
  report on stderr. `--no-ceiling` removes both ceilings and metering, and is
  refused beside a numeric ceiling or `--explain`.
- **Entailment limits** `--max-stored-facts` and `--max-join-steps` bound `reason` and
  `convert --entailment`; `rules` also takes `--max-term-generating-rounds` and
  `--max-generated-terms`.
- `--explain` prints the plan and charge ledger a governor is sized from.

## Maximum throughput

- Prefer a pack for data that is queried more than once; it avoids reparsing text.
- Query a pack without `--entailment`. With `--entailment` the closure is built in
  memory and a pack is rebuilt for it, so the zero-copy path is not used.
- Pass files, not stdin, for packs, so the mapping path is taken.
- Use `--results-format tsv` or another compact format when the consumer allows it;
  the README lists the accepted formats.
- Run independent invocations as separate processes for parallelism; the command
  itself documents no multi-process option.

## Minimum memory

- Query a pack from disk: the mapped pages count toward resident size but not toward
  allocator bytes, and no `RdfDataset` is rebuilt.
- Set `--max-answers`, `--max-intermediate-cells` and `--max-scratch-bytes` on queries
  over large data.
- Avoid `--entailment` on large inputs: the closure is materialized in memory.
- There is no promise of a total output-byte or combined process-memory ceiling for
  `yaml-source`; its profile `bounds` select phase ceilings.

## Trade-offs

A pack costs a conversion and, when canonicalizing, a canonical search with receipts,
and pays back on repeated reads. Governors add metering to evaluation and a trip returns
a partial answer; `--no-ceiling` trades that protection for speed. A mapped pack keeps
its pages resident rather than allocated.

`benches/command_line.rs` times the parser alone over the largest invocation, the smallest
and a refusal, on `purrdf_testkit::bench`. Measured on an AMD Ryzen AI Max+ 395 (32 threads), Linux x86_64, nightly rustc 1.102
(2026-11-16), the `bench` profile: the largest invocation parses in about 10.5 µs, the smallest in
about 5.0 µs and a refused value in about 5.3 µs (medians of one run on a shared host). For comparison, `clap` 4.6.7 with its
`derive` feature reads the same three invocations in about 442 µs, 271 µs and 288 µs on the
same harness, host and profile, because it rebuilds its command tree on every call. Compiling
the `purrdf-cli` unit takes 2 min 2 s with the `clap` derive macros and 1 min 11 s without
them, with dependency caches seeded in both cases.

The benches `benches/pack_input.rs` (timed phases: acquisition, verification,
reasoning over the mapped view versus an owned rebuild) and
`benches/pack_input_alloc.rs` (peak allocated bytes and resident-set delta) are
report-only, and they are not production paths.

## SHACL input

Validation retains the parsed dataset for shared indexed probes, including
runs with query governors or XPath patterns. Reuse a shapes product across
invocations to avoid repeated shape preparation.

## SHACL product errors

Product validation forwards request refusals through the native error
chain. Command output formats the refusal at the presentation boundary.
