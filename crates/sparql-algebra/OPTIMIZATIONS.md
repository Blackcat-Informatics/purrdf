<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-sparql-algebra`

This crate parses SPARQL 1.1/1.2 text into the query algebra and walks, validates and
serializes that algebra. It does not evaluate. See the [README](README.md) for scope.

## Automatic

- **Byte-level scanning.** The tokenizer finds the end of an `IRIREF`, a string body or a
  comment tail with the shared byte scans `purrdf_lex::scan::{find_byte, find_byte2}`
  instead of stepping character by character. The benchmark `benches/tokenize.rs` measures
  this on long IRI bodies, escaped strings and comment tails.
- **Zero-copy tokens.** A token that needs no unescaping borrows a slice of the query text
  (`Cow::Borrowed`); only text that contains escapes allocates. `benches/tokenize_values.rs`
  measures the saving on variable, prefixed-name, integer and short-string tokens.
- **Bounded reparse.** A `DELETE WHERE { ... }` or short-form `CONSTRUCT WHERE { ... }`
  reparses only its own braced block, so a `;`-separated multi-operation update stays
  linear in its length (`benches/update_reparse.rs`).
- **No machine-stack recursion on trees.** The walks (`walk_pre_post`, `fold_post_order`),
  `Query::retained_size_bytes` and the scope validators run over work lists, so a very deep
  or very wide algebra costs heap, not stack.
- **Deterministic hashing.** The algebra's `Hash` is exercised with the fixed-key hasher in
  `benches/algebra_walks.rs`; results do not depend on a process-random seed.

## Opt-in

The crate has no features and no tuning options. The opt-ins are the storage-admitted
entry points, which trade a little bookkeeping for a hard ceiling and cancellation.

- `SparqlParser::parse_query_admitted(text, &ParserOptions, base, prebound_names, &mut Memory)`
  parses through a caller-supplied `ParserAdmission`, which admits each retained spelling
  and each container before it is allocated. Failure is a typed `ParseError::Storage`
  rather than an allocator abort.
- `lexer::tokenize_with_memory` and `lexer::tokenize_with_control` do the same for the
  token stream; the latter also calls a progress closure (zero units first, then bounded
  scan steps) that may return an error to cancel.
- Most walkers and validators have a `_with_memory` twin: `walk_pre_post_with_memory`,
  `fold_post_order_with_memory`, `scope::validate_query_with_memory`,
  `try_pattern_to_select_query_with_memory`, `Query::retained_size_bytes_with_memory`.

```rust,ignore
use purrdf_lex::allocation::{Admission, Memory, StorageError};
use purrdf_sparql_algebra::lexer::{LexerOptions, tokenize_with_memory};

struct Ceiling(usize);
impl Admission for Ceiling {
    fn resize(&mut self, live_bytes: usize) -> Result<(), StorageError> {
        if live_bytes > self.0 { Err(StorageError::AllocationFailed) } else { Ok(()) }
    }
}

let mut ceiling = Ceiling(1 << 20);
let mut memory = Memory::new(&mut ceiling);
let tokens = tokenize_with_memory(query_text, LexerOptions::default(), &mut memory)?;
```

## Maximum throughput

- Build one `SparqlParser` and reuse it; `SparqlParser::new()`, `with_base_iri` and
  `with_prebound_variables` are builder calls on a small configuration value.
- Parse once and keep the `Query`. Re-parsing the same text per request repeats all lexical
  work; clone or share the parsed algebra instead.
- Parse from a `&str` that outlives the call; the tokenizer borrows it. Queries without
  escape sequences take the allocation-free token path.
- Prefer `parse_query` over `parse_query_split` and the dataset-slot variants unless a
  wrapper needs the recorded clause positions.
- Use the plain (`Resident`) entry points when no ceiling is needed; the admitted twins add
  a checkpoint per bounded step.
- Use `Query::retained_size_bytes` for cache accounting; it does not serialize.

## Minimum memory

- Drop token vectors as soon as parsing ends; `tokenize*` returns the whole stream, so a
  very large query text holds its token buffer for the call.
- Use `parse_query_admitted` with a ceiling so an oversized query is refused before it is
  allocated. After a successful parse the admitted grant covers the retained AST; scratch is
  released.
- Use `Query::retained_size_bytes` to charge each cached algebra against a budget. It counts
  shared strings per occurrence, so it overstates memory that is actually shared, and it
  excludes allocator metadata and rounding.
- For very large `VALUES` blocks or wide `BGP`s, the algebra holds every row; the crate has
  no streaming parse of an in-memory query.

## Trade-offs

- Admitted entry points add checkpoints and an accounting pass over the result
  (`raw_owned_bytes_with_memory`); resident entry points are faster and unbounded.
- Reusing a parsed `Query` saves parse time but keeps its whole tree resident.
- `retained_size_bytes` is a conservative accounting unit, not a process-memory measurement.
