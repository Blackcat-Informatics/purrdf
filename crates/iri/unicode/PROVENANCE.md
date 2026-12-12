<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
-->

# Provenance of the vendored Unicode Character Database

This directory contains the two Unicode Character Database versions used by
`crates/lex/examples/gen_unicode_tables.rs`. Most tables use the Unicode 17
release named by `purrdf_lex::unicode::UNICODE_VERSION`.
`purrdf-core` keeps its own `Blocks.txt` at Unicode 16.0.0
(`crates/rdf-core/vendor/unicode/`), pinned to the same release as
the categories and simple folds in `purrdf-regex`.

Every file is vendored verbatim, carries the Unicode-3.0 licence declared in
`REUSE.toml` (text in `LICENSES/Unicode-3.0.txt`), and is held byte-frozen by
`scripts/check-corpus-frozen.py` against
`scripts/conformance-frozen/iri-unicode.sha256`.

## `17.0.0/` — Unicode 17.0.0

From `https://www.unicode.org/Public/17.0.0/ucd/`:

- `CaseFolding.txt`, `UnicodeData.txt`, `CompositionExclusions.txt`,
  `DerivedCoreProperties.txt`, `DerivedNormalizationProps.txt`,
  `NormalizationTest.txt`, `Scripts.txt`
- `auxiliary/WordBreakProperty.txt`, `auxiliary/WordBreakTest.txt`
- `emoji/emoji-data.txt`
- `extracted/DerivedJoiningType.txt`, `extracted/DerivedBidiClass.txt`

Added 2026-09-27, from the same directory, for the RFC 5892 derived property
(Join_Control, Noncharacter_Code_Point, White_Space; Hangul_Syllable_Type; the
three IgnorableBlocks):

- `PropList.txt` — `https://www.unicode.org/Public/17.0.0/ucd/PropList.txt`,
  header `PropList-17.0.0.txt`, dated 2025-06-30, SHA-256
  `130dcddcaadaf071008bdfce1e7743e04fdfbc910886f017d9f9ac931d8c64dd`
- `HangulSyllableType.txt` —
  `https://www.unicode.org/Public/17.0.0/ucd/HangulSyllableType.txt`, header
  `HangulSyllableType-17.0.0.txt`, dated 2025-01-27, SHA-256
  `5a57450afde0d082bc5026f7458649eac3b615490cc7e3d916b0367f1593c0e3`
- `Blocks.txt` — `https://www.unicode.org/Public/17.0.0/ucd/Blocks.txt`, header
  `Blocks-17.0.0.txt`, dated 2025-08-01, SHA-256
  `c0edefaf1a19771e830a82735472716af6bf3c3975f6c2a23ffbe2580fbbcb15`

Added 2026-09-27, from the same directory, for the property names and values
an ECMA-262 `\p{…}` escape accepts (`purrdf-jsonschema`'s generated
`crates/jsonschema/src/ecma/property_tables.rs`):

- `PropertyValueAliases.txt` —
  `https://www.unicode.org/Public/17.0.0/ucd/PropertyValueAliases.txt`, header
  `PropertyValueAliases-17.0.0.txt`, dated 2025-06-30, SHA-256
  `64e9a5f76f7a1e8b5a47d6a1f9a26522a251208f5276bdfa1559dac7cf2e827a`
- `PropertyAliases.txt` —
  `https://www.unicode.org/Public/17.0.0/ucd/PropertyAliases.txt`, header
  `PropertyAliases-17.0.0.txt`, dated 2025-04-25, SHA-256
  `4441f573caf952ffece1d7c892e7715bd7136dfc26f96eb6f268bf1e474715fb`

From `https://www.unicode.org/Public/17.0.0/idna/`:

- `IdnaTestV2.txt`

Added 2026-10-04, verbatim Unicode 17 data for extended grapheme boundaries
and finite emoji recognition:

- `auxiliary/GraphemeBreakProperty.txt` — SHA-256
  `d6b51d1d2ae5c33b451b7ed994b48f1f4dc62b2272a5831e7fd418514a6bae89`
- `auxiliary/GraphemeBreakTest.txt` — SHA-256
  `e2d134d2c52919bace503ebb6a551c1855fe1a1faec18478c78fff254a1793ec`
- `emoji/emoji-variation-sequences.txt` — SHA-256
  `bb3d09ef03f206012c7532dd52dc0a21c9efddba0135ea4cf0d9201b8b9bba7e`
- `https://www.unicode.org/Public/17.0.0/emoji/emoji-test.txt` — SHA-256
  `1d8a944f88d7952f7ef7c5167fef3c67995bcae24543949710231b03a201acda`

Added 2026-10-05 for XPath's full lower/upper case-variant relation:

- `https://www.unicode.org/Public/17.0.0/ucd/SpecialCasing.txt`, verbatim
  Unicode 17.0.0 supplement to `UnicodeData.txt`, header
  `SpecialCasing-17.0.0.txt`, dated 2025-07-31, SHA-256
  `efc25faf19de21b92c1194c111c932e03d2a5eaf18194e33f1156e96de4c9588`.

Added 2026-10-09, verbatim Unicode 17 data for default sentence boundaries
under UAX 29 revision 47:

- `auxiliary/SentenceBreakProperty.txt` —
  `https://www.unicode.org/Public/17.0.0/ucd/auxiliary/SentenceBreakProperty.txt`,
  header `SentenceBreakProperty-17.0.0.txt`, SHA-256
  `871c0c985ad95125e25b302414065a10839d068970bceb383ecec138f22a0a18`
- `auxiliary/SentenceBreakTest.txt` —
  `https://www.unicode.org/Public/17.0.0/ucd/auxiliary/SentenceBreakTest.txt`,
  header `SentenceBreakTest-17.0.0.txt`, all 512 declared cases, SHA-256
  `12cb47d028ded0c1cb8a28558f95479cbcd24559c46977015c82f3b50a1cc6e4`.

## `16.0.0/` — Unicode 16.0.0

From `https://www.unicode.org/Public/16.0.0/ucd/`:

- `UnicodeData.txt` and `CaseFolding.txt` supply general categories and simple folds.
- `Scripts.txt` and `ScriptExtensions.txt` supply script properties.
- `DerivedAge.txt` gives the first Unicode version for each assigned code point.
- `auxiliary/GraphemeBreakProperty.txt`, `auxiliary/SentenceBreakProperty.txt`
  and `auxiliary/WordBreakProperty.txt` supply the three break properties.
  These files use their original names in the local version directory.
- `PropertyAliases.txt` and `PropertyValueAliases.txt` supply aliases.
- `PropList.txt`, `DerivedCoreProperties.txt` and `emoji/emoji-data.txt`
  supply binary properties. The local copy of the last file is `emoji-data.txt`.

The generator's `xpath-compatibility` mode checks each input's BLAKE3
identity before deriving the Unicode 16 data for `purrdf-regex` and the
unselected evaluator. Explicitly selected dated XPath laws use their
Unicode 17 full-case relation.
