<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-sparql-results`

This crate writes a `SparqlResult` as SPARQL Results JSON, XML, CSV or TSV and reads JSON and
XML back. See the [README](README.md) for the format matrix.

## Automatic

- **JSON cleanup.** A cleanup refusal keeps the original charged rows,
  lexical fields and unfinished frames until release. Inspection borrows
  these containers, including any earlier cause whose disposal stopped.
  Retry release with the same memory account to refund the storage.

- **Borrowed term writing.** A CONSTRUCT graph is written through the kernel's
  `write_dataset_nquad`, `write_dataset_annotation_nquad` and `write_dataset_reifier_nquad`
  writers from borrowed term references, into a pre-sized `String` for `serialize` and into
  the staging sink for `serialize_into`; no owned term is built per statement
  (`benches/graph_serialize.rs`, which targets allocation and profile collection rather than
  asserting timings).
- **Byte determinism.** The same result always yields the same bytes; there is no
  iteration-order dependence to pay for or to configure.
- **Early refusal.** The support matrix (XML rejects graphs; CSV and TSV reject ASK and
  graphs) and format-level errors are decided before the first byte of a streamed document.

## Opt-in

- `serialize_into(result, format, &provenance, namespace, &mut writer)` streams the same bytes
  as `serialize` into any `std::io::Write` and returns a `StreamOutcome` (`bytes_written`,
  `provenance_dropped`). Residency on the output side is the sink's fixed staging window, not
  the document.
- `SolutionsWriter` writes a SELECT document one row at a time into any `TextOut`: `begin`
  writes the head, `write_row` one solution, `finish` the tail. The resident writers call the
  same head, row and tail functions, so the bytes are equal by construction. A driver that
  holds an open cursor, such as `PreparedSelectCursor::write_results` in `purrdf-sparql-eval`,
  never holds more than one row.
- There are no tuning options: the per-format writers `to_json`, `to_xml`, `to_csv`, `to_tsv`
  are plain functions.

```rust,ignore
use purrdf_sparql_results::{ResultProvenance, SparqlResultsFormat, serialize_into};

let mut file = std::fs::File::create("out.srj")?;
let outcome = serialize_into(
    &result,
    SparqlResultsFormat::Json,
    &ResultProvenance::default(),
    None,
    &mut file,
)?;
assert!(!outcome.provenance_dropped);
```

## Maximum throughput

- Pick TSV or CSV for flat SELECT output when the consumer allows it: they carry no
  provenance extension, and the writers skip it (a non-empty provenance only sets the
  `provenance_dropped` flag). This is an inference from the writers' contract, not a
  measurement.
- Pass an empty `ResultProvenance::default()` unless you need the extension; with
  `namespace: None`, JSON and XML emit no provenance member either.
- Wrap a file or socket in a `BufWriter` only if its own writes are expensive; the streaming
  sink already stages bytes.
- Use `serialize` when you need the bytes in memory anyway; it avoids the writer indirection.

## Minimum memory

- Use `serialize_into` so the output is never accumulated. Peak output residency is the
  staging window.
- The result itself is not shrunk: a `SparqlResult::Solutions` holds all its rows, and the
  writer only drains them. For a large answer, read it from `purrdf-sparql-eval`'s select
  cursor (see its [optimization notes](../sparql-eval/OPTIMIZATIONS.md)) rather than
  materializing a `SparqlResult` first, and write it with `SolutionsWriter` (or
  `PreparedSelectCursor::write_results`): the serialization overhead is one row plus the
  writer's fixed state and the sink's staging window, independent of the row count. It does
  not bound the cursor's evaluation: an `ORDER BY` retains its rows and sort keys, and
  aggregates and paths retain their working sets, before the first row is written. On the
  single-pattern `SELECT ?subject ?object` over the 13-source corpus of
  `select_cursor_memory`, the peak working bytes of the whole SRJ answer were 65.2 MB resident
  against 78 KB streamed at 212,992 rows, and 16.2 MB against 78 KB at 53,248 rows, with
  equal document checksums; other queries are not measured.
- The readers (`from_json`, `from_xml`) build the full result.

## Trade-offs

- On a mid-document failure (a per-term error or a failing writer) `serialize_into` may have
  already written a prefix; the caller must discard the target. `serialize` leaves no partial
  output.
- Streaming trades the in-memory `Vec<u8>` for that partial-output hazard and an `io::Error`
  path (`Error::Write`).
- Row-at-a-time output buys the bounded memory above with more allocation calls and requested
  bytes (each row is converted to owned terms and dropped; 2.3x the allocation calls and 1.5x
  the requested bytes of the resident path at 212,992 rows), so it is not a throughput
  optimization. Take the resident writers when the result is already in memory.
- The XML root always declares the ITS namespace, the specification's default form, so the
  declaration is known before the first row and the row writer and the resident writer agree
  for every result. A document with no directional literal carries one unused namespace
  declaration.
- A streamed document has its JSON or XML tail written only by `finish`; CSV and TSV have no
  tail. After any error, including a cursor that did not complete, the caller discards the
  target: a failed JSON or XML document is cut short, but a failed CSV or TSV one is a
  well-formed prefix of rows, and only the returned error marks it incomplete.
