<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Regular expression sources

- [Rust regular expression syntax](https://docs.rs/regex/latest/regex/#syntax)
  supplies the notation for groups, flags, repetition, boundaries and sets.
- [Unicode regular expressions](https://www.unicode.org/reports/tr18/),
  [script extensions](https://www.unicode.org/reports/tr24/) and
  [property aliases](https://www.unicode.org/reports/tr44/) define the
  character properties. The [Unicode inputs](../iri/unicode/PROVENANCE.md)
  supply categories, scripts, binary properties and simple folds. XSD block
  names use the matching Unicode 16 block data in Core.
- [RE#](https://doi.org/10.1145/3704837) motivates using character equivalence
  classes for Boolean search. Two ASCII inputs with equal position masks
  enable the same transitions. Span selection preserves alternative priority.
- [Priority and PikeVM semantics](https://doi.org/10.1145/3776710) inform the
  ordered frontier and tests for nullable repetitions. The proof concerns a
  different dialect and implementation.
- [Linear regular expression matching](https://doi.org/10.1145/3656431) and
  [oracle NFAs](https://doi.org/10.1145/3632934) describe the distinction
  between regular transitions and context-dependent assertions. The ECMA
  parser retains responsibility for its assertion and capture laws.
