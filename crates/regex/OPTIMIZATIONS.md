<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-regex`

## Automatic

- The parser resolves groups and nested classes with explicit stacks.
  Alternatives of single literal scalars form one character class, which
  also lets the XSD byte filter search for either of two ASCII literals.
  Unicode properties and word boundaries borrow generated intervals.
  The generator accumulates each Unicode age from the preceding releases
  and fills the unlisted ranges of each break property with `Other`. Case
  folding visits the mappings inside each interval. It skips uncased gaps.
  Letter, decimal digit and word tests each use an 8 KiB bitmap for the
  basic multilingual plane. Higher scalars use the same intervals as the
  parser. A set operation that changes the class discards the bitmap.
- Clones share an immutable program. The compiler visits the parsed expression
  on an explicit stack. A split records priority, and a loop returns to one
  split. Full-input runs store counts directly. Other finite counts expand within
  the instruction and class byte limit.
- Literal tests, anchored class runs with a unique split and small regular
  programs need no heap scratch. ASCII run membership selects one of two
  64-bit masks. An unbounded single class can check mixed text directly.
  A short program represents active instructions in one word. Each ASCII
  byte selects a mask of transitions. Unicode scalars test the candidate
  classes that extend beyond ASCII. The compiler closes each successor over
  branches and capture markers once.
- On inputs of at least 128 bytes, an unmetered search for a concatenation
  can locate a mandatory literal's first scalar before starting the machine.
  The maximum byte width of the preceding terms bounds how far back the
  earliest start can be. An unbounded prefix still permits rejecting a miss.
- A Boolean search for a leading repeated literal and a literal suffix
  needs only the minimum repetitions immediately before the suffix. The
  ordered search keeps the original bounds to recover the earliest start.
- Short sequences of scalar predicates, captures and greedy loops with
  disjoint exits write group offsets in one pass. The leading loop consumes
  consecutive ASCII matches without returning to instruction dispatch.
  All starts inside that greedy run have the same continuation. On failure
  with overlapping candidates the ordered machine resumes at the earliest
  possible start.
- The ordered machine visits each instruction at most once per input
  boundary per pass. The highest priority thread owns its captures. Very
  wide capture matrices use multiple passes over the same immutable input
  to limit simultaneous register storage. Only these programs allocate a
  replay plan with a block width and one byte per block through the last
  saved offset. Only blocks with a save need a pass. If every block is
  empty, one search returns the whole span without copying registers.
  A program beginning with an absolute start assertion launches threads
  only at byte zero and stops when the last path ends. Line anchors can
  still start new paths at later boundaries. A Boolean request can finish
  on the first acceptance. A span request must finish higher priority paths.

## Opt-in

- Use `is_match` for a Boolean and `find` for the whole span. Only request
  `captures` when group boundaries matter. Iterators reuse their work buffers.
  Pass `capture_locations()` to `captures_read` to reuse both scratch and
  offsets across inputs. Replacements reuse the same offset buffer across
  matches.
- Use `replace_literal` for verbatim replacement and `replace_with` to append
  directly to one output string. A miss borrows the original input.
- Use `RegexBuilder::build_with` to derive dialect metadata from the same
  syntax tree. `RegexBuilder::size_limit` bounds the compiled instructions
  and class data. The parser, source, search plan and execution scratch
  have separate storage costs. Parsing charges a separate 32 MiB budget
  for source bytes, nodes and interval lists before program expansion.
- Use `try_is_match` for shared execution budgets. A compact plan charges
  one state and an entry step, then the literal search extent, class
  predicates or candidate bitset transitions. A literal or a minimum witness
  searches only the admitted prefix and charges through the first match.
  An incomplete miss charges the searched prefix through its last complete
  scalar and reports exhaustion. Anchored literals only charge
  the relevant affix. The ordered machine charges entry, visited table
  initialization and each visited instruction. It admits each new path
  before pushing it.

## Maximum throughput

Compile once and share the program across workers. Use `is_match` when the
caller needs only a verdict. For repeated group extraction, give each worker
its own `CaptureLocations` and use `captures_read`. Read the offsets before the
next call overwrites them. Use `find_iter` to scan successive spans without
collecting groups.

## Minimum memory

Use `find` for a single span. Use noncapturing groups for parentheses that
only set precedence. For occasional group extraction, drop the result of
`captures` after use. Release reusable locations after an unusually large
search if the next batch needs little scratch space.

## Trade-offs

Reusing locations saves allocation work across searches and retains the
capacity of the offset and search buffers between calls. Each concurrent
worker pays that storage cost. For wide ordered captures, the engine
automatically replays the input for each block with saved offsets. Replay
limits the registers held by active paths at the cost of additional passes.
The final result still needs space for all group offsets.

## Measurement

Run `cargo bench -p purrdf-core --bench regex_counts -- --counts` on Linux with
user instruction counters available. The Core bench compares the shared
engine and its XSD and XPath callers. Each pair uses the same input and
pattern. Compilation, compilation with a first search, warmed Boolean
search, captures and replacement have separate windows. The
`erased_reuse_native` row measures reused offsets with 20,000 groups under
zero repetitions. The `anchored_metered` row pairs a complete match with a
first-scalar mismatch on a long input.
