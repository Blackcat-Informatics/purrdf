<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-regex

PurRDF's regular expression engine searches UTF-8 strings using Rust-style
regular expressions. It reports leftmost-first matches. Earlier alternatives win
at the same start, subject to the greedy or reluctant order of each repetition.

```rust
use purrdf_regex::Regex;

let pattern = Regex::new(r"(?<item>[a-z]+)-(?<id>\d+)")?;
let captures = pattern.captures("item-42").unwrap();
assert_eq!(captures.name("id").unwrap().as_str(), "42");
assert_eq!(pattern.replace_all("item-42", "$id/$item"), "42/item");
assert_eq!(pattern.replace_literal("item-42", "$1"), "$1");
# Ok::<(), purrdf_regex::Error>(())
```

The parser supports literals, groups, alternation, greedy and reluctant
quantifiers, the `imsRUux` flags, anchors, word boundaries, POSIX classes
and nested class union, intersection, subtraction and symmetric difference.
Unicode categories, scripts, script extensions, binary properties, age,
break properties and simple folding use Unicode 16.0. For example,
`\p{Age:6.0}` includes characters introduced in 6.0 and earlier releases.
Expressions must preserve UTF-8 boundaries.
Lookaround and backreferences require a dialect that defines them.
`Parser::parse` returns a resolved syntax tree for translators and generators.

Use `RegexBuilder` to select initial modes and a program size limit.
Use `find_at` or `captures_at` to start later in the input and preserve
the context of assertions. For repeated searches, `captures_read` writes
offsets into reusable `CaptureLocations`. A group under a zero repetition
keeps its name and number and never participates. Use `split` to borrow fields
between matches and `replace_with` to write directly into the result.

`try_is_match` consumes a shared `MatchLimits` budget. An early literal
match leaves the steps for the remaining input available to other searches.
The XSD and XPath grammar, including the dated laws for backreferences,
lives in `purrdf_core::xsd_regex`. JSON Schema's Unicode ECMA grammar and
its assertion and backreference machine live in `purrdf_jsonschema::ecma`.

Run `cargo test -p purrdf-regex` for the ordered search and syntax tests. See the
[optimization guide](OPTIMIZATIONS.md) and [sources](PROVENANCE.md).

## License

Choose the [MIT license](licenses/LICENSE-MIT),
[Apache License, Version 2.0](licenses/LICENSE-APACHE) or
[Mulan Permissive Software License, Version 2 (MulanPSL-2.0)](licenses/LICENSE-MULAN)
for the code. The [Unicode License v3](licenses/third-party/unicode-16/0-Unicode-3.0.txt)
also applies to the generated Unicode tables.
