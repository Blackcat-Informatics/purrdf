# Provenance

The [spatial probes](crates/geo/examples/geo_digest/fixtures.rs) implement
selected tests from [GeoSPARQL 1.1, OGC 22-047r1, Annex A](https://docs.ogc.org/is/22-047r1/22-047r1.html#_abstract_test_suite).
The document has SHA-256
`3824c298f53c0b294fdfb117c8db750308a34449aeecef3aa3aa4684712e8eb6`.
The [applicability table and reference commands](docs/GEOSPARQL-CONFORMANCE.md)
separate these local cases from independent data and results.

* [JTS 1.20.0, point pairs](https://github.com/locationtech/jts/blob/6e95fe82feb986a7aa657f4ffa406d8c290af509/modules/tests/src/test/resources/testxml/general/TestRelatePP.xml)
  has SHA-256 `03677484dd132efa810917f29b2ee8e186b9a0db50de24acedb682f98891ed84`.
  Cases 1 and 2 give the point coordinates and intersection matrices.
* [JTS 1.20.0, point and area](https://github.com/locationtech/jts/blob/6e95fe82feb986a7aa657f4ffa406d8c290af509/modules/tests/src/test/resources/testxml/general/TestRelatePA.xml)
  has SHA-256 `888d2813a55eb0401aaa44c276321e7acd46a8b718e28c1cb10b21abdb1dc1f2`.
  Cases 2 and 3 give the interior and boundary examples. The probes
  use the coordinates and expected mathematical results. No XML harness
  or implementation code is included.
* [Natural Earth 5.1.2, populated places at 1:110 million](https://github.com/nvkelso/natural-earth-vector/blob/f1890d9f152c896d250a77557a5751a93d494776/geojson/ne_110m_populated_places.geojson)
  has SHA-256 `a86028b083182b68c7620fc6e1a8a47ee547cb9cd2fb62ccbb78bea786440899`.
  The public domain points for London and Paris have `NE_ID` values
  `1159151577` and `1159151613`.
* [GEOS](https://libgeos.org/) 3.15.1 supplies independent planar
  intersection matrices. [PROJ](https://proj.org/) 9.9.0 supplies
  the coordinate and distance references.

The RDFC-1.0 harness uses the 65 N-Quads inputs and 64 expected
outputs in the [W3C canonicalization suite](https://github.com/w3c/rdf-canon/tree/5ffaaa13c0e19a2a2f9e60d0ecd9efaf3edab633/tests/rdfc10).
The [manifest](https://github.com/w3c/rdf-canon/blob/5ffaaa13c0e19a2a2f9e60d0ecd9efaf3edab633/tests/manifest.ttl)
has SHA-256 `ea1047080fbb02bb65505bbe908b4e7e19dedcf6ac2382d1dd5c067b6fda0c87`.
It identifies the negative input and the SHA-384 case. The case report
covers canonical N-Quads and excludes identifier map tests.

The independent RDFC-1.0 comparison uses the public JavaScript API of
[rdf-canonize 5.0.0](https://www.npmjs.com/package/rdf-canonize/v/5.0.0).
The [npm lock](corpora/community/engines/rdfc-adapter/package-lock.json)
pins the release tarballs by SHA-512. The peer reads N-Quads directly.
No JavaScript implementation enters the PurRDF engine.

The [RDF interchange captures](crates/sparql-conformance/interchange/README.md)
identify the dated RDF and SPARQL grammars, peer release archives, adapters,
fixture inputs and observed outputs. Strict canonical N-Quads follows the
[RDFC-1.0 Recommendation](https://www.w3.org/TR/2024/REC-rdf-canon-20240521/#canonical-quads).

The [Org syntax reference](https://orgmode.org/worg/org-syntax.html)
defines the heading and planning forms used by the
[Org carrier](crates/org/SPEC.md). The drawer-name character set, the tag
class and the heading, planning, list and directive classification table of
that carrier were read from GNU Emacs 32.0.50 with Org 9.8.13: the drawer
set from the word syntax of `org-drawer-regexp`, the tag class from
`org-tag-re`, and the table from Org's element parser.

The Cargo advisory workflow uses the
[cargo-deny advisory check](https://embarkstudios.github.io/cargo-deny/checks/advisories/index.html)
with the [RustSec advisory database](https://github.com/RustSec/advisory-db).

Three foundation crates come from the
[thin-rust](https://github.com/blackcat-informatics/thin-rust) project as
crates.io releases, and the workspace holds no copy of any of them.
[`thin-rust-error` 0.1.0](https://crates.io/crates/thin-rust-error/0.1.0)
holds the structured error inspection and has the registry checksum
`7799c10efcbe003c7270d5bafcec00140090c136519ce1c25c8d79551200ff11`.
[`thin-rust-alloc-probe` 0.1.0](https://crates.io/crates/thin-rust-alloc-probe/0.1.0)
holds the counting allocator of the tests and benches and has the registry
checksum `86d2d6a707e02169284e4df712ce6057b0084454613b61f8707dd89af2954dfe`.
[`thin-rust-args` 0.1.0](https://crates.io/crates/thin-rust-args/0.1.0)
holds the argument parser of the `purrdf` command and has the registry
checksum `00390f02c2876253581d2320646bc397f1315f441194ed2385131c80b905dcc1`.

This repository is a copy-and-rename extraction assembled on the
`purrdf-extraction` branch.

Source snapshots:

- `../gmeow-ontology` at `2e613ac36c1ba896d7593585424e62d64d2a560a`
- `../gmeow-gts` at `a7949a474a5670a25fdde8f0b76146b1fa0f458c`

Copied from `gmeow-ontology`:

- RDF kernel crates: `rdf`, `rdf-core`, `rdf-events`, `rdf-capi`, `rdf-wasm`
- IRI and XSD support crates: `iri`, `xsd`
- SPARQL crates: `sparql-algebra`, `sparql-eval`, `sparql-results`,
  `sparql-conformance`
- SHACL/shape validation: `shacl` copied as `shapes`
- Carrier IR and dataset/slice wrappers: `slice`
- Python package sources under `python/src/purrdf`
- The normalized five-table Parquet projection in
  `crates/pipeline/src/stages/parquet.rs` was used as the migration reference for
  `purrdf-columnar`; PurRDF replaces its Arrow/Snappy writer-only path with the
  first-party bidirectional RDF 1.2-complete codec documented in
  `docs/COLUMNAR.md`.
- The deterministic `$defs` transliteration in
  `crates/pipeline/src/stages/pydantic.rs` at
  `6cfd86d0ac9450e8cfdc1ae0c54acfea326b186e` was used as the migration reference
  for `purrdf-shapes::pydantic`. PurRDF removes its repository, ontology,
  namespace, slice-routing, and fixed-package coupling; the carrier API consumes
  `CompiledSchema` in memory, takes package prose from the caller, and records
  runtime projection gaps on the shared closed loss ledger. The verified
  `import_pydantic_package` reverse path retains the exact source schema and
  rejects artifact/model-map drift. The legacy implementation was disposable
  migration material; gmeow has since integrated this replacement (its stage
  renders through `purrdf::shapes::pydantic::emit_pydantic`, keeping only
  caller-owned identity and prose), and no downstream type contract was
  preserved.
- The legacy LinkML YAML model in
  `crates/pipeline/src/stages/schemas.rs` at
  `c91195e0c300cad9c9a32c8580c2910a6fd48fc1` was used solely as migration
  evidence for behavior that PurRDF must subsume and replace. Its private
  OWL/FoldView structures, fixed identity, shallow range mapping, and coupled
  TypeScript/GraphQL model are not reused architecture. The replacement
  `purrdf-shapes::linkml` API consumes `CompiledSchema`, requires all identity
  and vocabulary from the caller, preserves a canonical LinkML 1.11 document,
  reads native LinkML back into SHACL, verifies emitted packages, and records
  projection/import gaps through direction-specific closed loss ledgers. gmeow
  has since integrated this replacement; the legacy model is a deletion
  candidate on the gmeow side, not a downstream contract.
- The legacy `render_typescript` path in
  `crates/pipeline/src/stages/schemas.rs` at
  `c91195e0c300cad9c9a32c8580c2910a6fd48fc1` was used only as evidence of the
  consumer artifact to replace. Its LinkML-coupled private model, normalized
  property identifiers, all-optional fields, local-name runtime enums, scalar
  fallbacks, and fixed downstream identity are deliberately discarded. The
  replacement `purrdf-shapes::typescript` projection consumes
  `CompiledSchema`, preserves exact JSON property names and requiredness,
  requires caller-owned package identity and prose, exposes a reversible type
  map, verifies intact packages before reverse SHACL import, and locates every
  non-projectable assertion on a closed loss ledger. gmeow has since integrated this
  replacement; the old renderer and its shared private schema model are
  deletion candidates on the gmeow side, and no downstream type contract was
  preserved.
- The legacy `render_graphql` path in
  `crates/pipeline/src/stages/schemas.rs` at
  `c91195e0c300cad9c9a32c8580c2910a6fd48fc1` was likewise used only as
  migration evidence for a consumer artifact that PurRDF must subsume and
  replace. Its output-only, LinkML-coupled private model, fabricated `id`/`iri`
  fields, normalized names without a reverse map, all-nullable fields, broad
  scalar collapse, and fixed GMEOW identity are deliberately discarded. The
  replacement `purrdf-shapes::graphql` projection consumes `CompiledSchema`,
  requires caller-owned identity, prose, and fallback-scalar name, emits paired
  output/input GraphQL September 2025 SDL, retains a canonical reversible name
  map and value codec, verifies intact packages before reverse SHACL import, and
  locates every coercion difference on a closed loss ledger verified against
  GraphQL.js. gmeow has since integrated this replacement (one
  `CompiledSchema`-driven schemas stage; the hand-rolled OWL-reading emitters
  are deleted), and no downstream type contract was preserved.

The five schema-language reverse paths are therefore PurRDF replacements, not
compatibility layers around gmeow's private models. They share one deterministic
schema-to-SHACL engine and caller-owned vocabulary boundary.

- The legacy graph/tabular writers in `crates/pipeline/src/stages/lpg.rs` and
  `crates/pipeline/src/stages/export.rs` at
  `d7745068f59b6dee187ab6b806bd2c04c9a1280a` were used solely as migration
  evidence for outputs that PurRDF must subsume and replace. Their private
  carrier structs, hardcoded GMEOW graph/vocabulary identity, local-name and
  prefix shortening, fixed filenames, coupled pipeline context, writer-only
  behavior, and ad hoc layouts are deliberately discarded rather than retained
  as reusable models. The replacement `purrdf-rdf::projections` surface uses one
  caller-configured canonical LPG model with four strict adapters, a standards
  CSVW engine plus exact RDF 1.2 profile, and typed OBO Graphs 0.3.2 and SKOS
  views. It requires caller-owned identity, vocabulary, limits, and policy;
  produces deterministic bounded archives; and computes closed located loss
  ledgers on every path. gmeow has since integrated these replacements
  (its lpg and export stages call the four LPG adapters, `project_csvw_exact`,
  `project_skos` and `project_obo_graphs`, keeping caller-owned configuration
  only), and no downstream type or byte-layout contract was preserved.
- The legacy research-object stage in
  `crates/pipeline/src/stages/research_objects.rs` at
  `154921ddce1797b220877598f75d838e2075dc42` was used solely as migration
  evidence for value correspondences that PurRDF must subsume and replace. Its
  worked-example store/model, fixed GMEOW vocabulary and identities,
  placeholder DOI generation, filesystem-bound graph loading, declared-loss
  strings, Python/rdflib/ElementTree byte-parity targets, and writer-only
  Croissant/RO-Crate/DataCite/DCAT/Frictionless outputs are deliberately
  discarded. The replacement `purrdf-rdf::projections::research_object` surface
  uses one typed caller-vocabulary semantic pivot, five strict bidirectional
  versioned codecs, offline JSON-LD interpretation, deterministic bounded USTAR
  carriers, and closed located runtime loss ledgers. The legacy types and stage
  are intended for deletion when gmeow integrates the replacement; that
  consumer cutover is not yet complete — the gmeow stage's contract is
  byte-parity with rdflib/`json.dumps`/`ElementTree` output, which these codecs
  deliberately discard, so integrating them re-blesses gmeow's committed
  research-object goldens — and no legacy type or byte-layout contract is
  preserved.

Copied from `gmeow-gts`:

- Rust GTS transport engine copied as `crates/gts`
- GTS conformance vectors under `vectors`
- GTS specification and implementer docs under `docs`
- SVG brand assets under `docs`

GTS version 1 anonymous blank-node identity follows
[section 7.1](https://github.com/Blackcat-Informatics/gmeow-gts/blob/a7949a474a5670a25fdde8f0b76146b1fa0f458c/docs/GTS-SPEC.md#71-terms-terms-frame).
An absent or empty blank label identifies a fresh node per term entry, not
per label or reference.

The first-generation COSE protected-header grammar follows
[S1 section 9.2](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/archive/v1/docs/GTS-SPEC.md#92-signatures-optional-algorithm-agile).
[P9 section 5.9](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P9.md#59-signatures)
assigns verification to the first-generation reader. The supplier's
[registered-parameter vectors](https://github.com/Blackcat-Informatics/gmeow-gts/tree/4358f86ef368d446a6c5ac221276bf7d903f3e75/vectors/signed)
provide additional header cases.

Working state uses the [P12 definition, protection, recovery and publication rules](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P12.md).
The [state examples](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P12/INDEX.md)
provide the page geometry, synthetic private inputs, validation scope
and logical write counts. The [executable examples](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P12/executables.json)
provide the independent release and operation inputs for inspection and
the two programs for the [P12 invocation ABI](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P12.md#6-invocation-abi).
Generation 2 exercises use registry 3 throughout the release and working segment.
The [private host sample](crates/gts/tests/golden/working-private.bin) SHA-256 `2d4074204a2c6ca81cbb6acdaac17612fc56785c21b0281ad9334fd2c47e6bab`
and its [trusted pins](crates/gts/tests/golden/working-private.json) SHA-256 `f44313a369b2b8f210010a7705ee8479c8d49b553fb5a99c5e3fad2225e7b604`
use a synthetic two-page shipment after one edit. The first 1562 bytes
are the immutable release. The PurRDF writer and the supplier slot codec
agree on the complete file. The public test inputs have no production use.

The GTS generation 2 wire grammar, segment openers, resync candidate tests, frame links and payload checks follow [P1](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P1.md)
and the [P2 registry](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P2.md).
New openers and the restriction on segment continuation follow P2-15.
The authenticated host tests share a local registry 3 golden in
`crates/gts/tests/golden`. The deterministic writer signs a segment
containing the two bytes `F1` with the P6 example key. The host pins
bind the resulting commit head and public key.
The canonical writer uses the header constants in [P7 section 4.2](https://github.com/Blackcat-Informatics/gmeow-gts/blob/50650d6500d082a62bc0f50ab1e020e29c47c0e8/docs/v2/P7.md).
Historical canonical comparisons and hostile mark limits follow
[P7 sections 4.3 and 2.1](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P7.md).
The storage check follows [P7 sections 4.3 and 4.4](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P7.md#44-the-reference-encoder-and-the-bytes-claim).
The x86-64 qualification host runs the supplier's
[reference filter](https://github.com/Blackcat-Informatics/gmeow-gts/blob/9f03004569002d8b9bf3669e0110e56f4e77c254/ts/reference/zstd_reference.c).
Its [build script](https://github.com/Blackcat-Informatics/gmeow-gts/blob/9f03004569002d8b9bf3669e0110e56f4e77c254/scripts/zstd-reference.sh)
checks the libzstd 1.5.7 source archive digest.
The recovery scanner charges a correctly placed candidate before delimiting
its tail, as specified in [P1 section 6.7](https://github.com/Blackcat-Informatics/gmeow-gts/blob/b73717edf9d2f1307419a6a592c9b285f53a20b7/docs/v2/P1.md#67-finding-a-resync-item-where-framing-is-lost).
When an unfinished witness exceeds the retained prefix, forward recovery uses the last established
boundary for an open stream and the received offset when the input ends or fails. [P7 stream points](https://github.com/Blackcat-Informatics/gmeow-gts/blob/7065c3e3ae5eaa0adaaccd0275f9bafeb0d777ae/docs/v2/P7.md#38-reading-as-a-stream) · [Kept-prefix cases](https://github.com/Blackcat-Informatics/gmeow-gts/blob/7065c3e3ae5eaa0adaaccd0275f9bafeb0d777ae/vectors/v2/P7/resync-stream-prefix-bound.json)
Signature order and the `P6/sig-order-prefix` fixtures follow
[P6 section 1](https://github.com/Blackcat-Informatics/gmeow-gts/blob/019984b82a3580db3e2586f4b7c98c2014c98e96/docs/v2/P6.md#1-the-signature-record).
P8 sealing and recipient wraps follow [GTS P8](https://github.com/Blackcat-Informatics/gmeow-gts/blob/202fefdbddfb5ebb4f7ed51e5f3f6ad54a3ad1cd/docs/v2/P8.md),
[RFC 8452](https://www.rfc-editor.org/rfc/rfc8452), [RFC 9180](https://www.rfc-editor.org/rfc/rfc9180),
[RFC 7748](https://www.rfc-editor.org/rfc/rfc7748), FIPS 203 and [X-Wing draft 11](https://www.ietf.org/archive/id/draft-connolly-cfrg-xwing-kem-11.txt).
The files in `crates/gts/tests/fixtures/v2/P8/` come from the [P8 vector corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/202fefdbddfb5ebb4f7ed51e5f3f6ad54a3ad1cd/vectors/v2/P8).

Native public snapshot derivation and checkpoint verification use the
[authority proposal and signed range fixtures](https://github.com/Blackcat-Informatics/gmeow-gts/tree/0ad152fde583e3086c24c5a68fb50b53440f4994/vectors/v2/proposals/snapshot-authority).
Forward parity and its packed late-transparency cases follow
[P7 section 3.8](https://github.com/Blackcat-Informatics/gmeow-gts/blob/c3f53de2e708c4e179e6469bf19a35994b46d6ba/docs/v2/P7.md#38-reading-as-a-stream).
Whole-file content order and its `read__content-order` fixtures follow the
[P7 specification](https://github.com/Blackcat-Informatics/gmeow-gts/blob/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/docs/v2/P7.md)
and the [frozen P7 vectors](https://github.com/Blackcat-Informatics/gmeow-gts/tree/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/vectors/v2/P7).
The `read__frame-type-ill-typed` fixture is from those frozen P7 vectors.
Its link findings follow [P1 section 5.2](https://github.com/Blackcat-Informatics/gmeow-gts/blob/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/docs/v2/P1.md#52-healing).
The orphan-closure pair comes byte for byte from the
[P1 frozen corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/03fcf1b9b7fdeb8169173f761f48c6f32be45795/vectors/v2/P1)
and exercises refusal of an earlier opener under [P1-86a](https://github.com/Blackcat-Informatics/gmeow-gts/blob/50650d6500d082a62bc0f50ab1e020e29c47c0e8/docs/v2/P1.md#21a-growing-a-file).
The `resync-stream-end-declared` fixture is from the same P7 vectors.
Its live point projects the recovered prefix without settling arrivals.
The `read__capacity__total-sealed` fixture is from the same P7 vectors.
Its pair uses the same input bytes on both sides of the decoded limit.
The packed `read__three-accesses-after-region` fixture is from the same
P7 vectors. Its whole-read index findings follow [P5 section 4.3](https://github.com/Blackcat-Informatics/gmeow-gts/blob/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/docs/v2/P5.md#43-checking-an-index).
The `fold-delivery-order` fixture comes from the
[frozen P3 vectors](https://github.com/Blackcat-Informatics/gmeow-gts/tree/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/vectors/v2/P3).
Exact-object secure acceptance follows
[P7 section 8](https://github.com/Blackcat-Informatics/gmeow-gts/blob/ad94bd5a80a550a7a54e92bc8129e0727ef35bbc/docs/v2/P7.md#8-secure-acceptance-of-an-authenticated-checkpoint).
The acceptance manifest and its binary inputs come from the
[conformance vectors at the same revision](https://github.com/Blackcat-Informatics/gmeow-gts/tree/ad94bd5a80a550a7a54e92bc8129e0727ef35bbc/vectors/v2).
The whole-blob writer,
range commitments and signature verification follow [P4](https://github.com/Blackcat-Informatics/gmeow-gts/blob/c646f9d98be7ff31ceb0cb96695ee5ccc75db04a/docs/v2/P4.md),
[P5](https://github.com/Blackcat-Informatics/gmeow-gts/blob/c646f9d98be7ff31ceb0cb96695ee5ccc75db04a/docs/v2/P5.md)
and [P6](https://github.com/Blackcat-Informatics/gmeow-gts/blob/c646f9d98be7ff31ceb0cb96695ee5ccc75db04a/docs/v2/P6.md)
at `c646f9d98be7ff31ceb0cb96695ee5ccc75db04a`.
Detached inclusion, consistency and range proofs and whole-file extension proofs follow
[P5 section 3](https://github.com/Blackcat-Informatics/gmeow-gts/blob/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/docs/v2/P5.md#3-proofs)
and write the proof findings of the [P2 registry](https://github.com/Blackcat-Informatics/gmeow-gts/blob/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/docs/v2/P2.md).
Their test descriptors and binary records come from the immutable
[P5 vectors](https://github.com/Blackcat-Informatics/gmeow-gts/tree/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/vectors/v2/P5).
Composite signature verification and commit signing
use the P6 key identifier, signed subject, failure order, coverage and caller
trust rules. Term
reservations, dictionary payloads, row
columns and RDF resolution follow [P3](https://github.com/Blackcat-Informatics/gmeow-gts/blob/c646f9d98be7ff31ceb0cb96695ee5ccc75db04a/docs/v2/P3.md).
The independent certification reader verifies ML-DSA-87 and SLH-DSA-SHA2-256s
using the public verification algorithms in [FIPS 204](https://doi.org/10.6028/NIST.FIPS.204)
and [FIPS 205](https://doi.org/10.6028/NIST.FIPS.205). Detached signed attribute
processing follows [RFC 9882](https://www.rfc-editor.org/rfc/rfc9882) and
[RFC 9814](https://www.rfc-editor.org/rfc/rfc9814). The offline host adapter checks
[RFC 3161](https://www.rfc-editor.org/rfc/rfc3161) timestamps and historical
revocation evidence. The four archives and forty shared P11 cases use the pinned [P11 corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/d198a6aa5f70aa05956a5452a144da6d8a911bd2/vectors/v2/P11).
The archives contain an earlier source opener. Their signatures and digests
serve as independent evidence for the carrier checks. They cannot establish
a valid registry 3 archive or a prefix for new certification.

The local registry 3 certification test in `crates/gts/tests` uses the
public certificates, revocation list and detached signature in `golden/`.
OpenSSL signs the aligned statement for a committed blob with an
ephemeral ML-DSA-87 key. The test verifies the real signature and the
direct issuer at a fixed instant covered by the revocation list.
The test grants have no authority outside this example.

GTS file-fold labelling uses the P3 record bodies and source identifiers,
then runs the shared canonical labeller with the
[L1 context](https://github.com/Blackcat-Informatics/gmeow-gts/blob/c646f9d98be7ff31ceb0cb96695ee5ccc75db04a/docs/v2/L1.md).
The frozen P3 digest cases cover raw language spelling, suppression, ground
slots, blob records, typed values, and shared nested terms.
Container archive checks follow
[PF-container](https://github.com/Blackcat-Informatics/gmeow-gts/blob/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/docs/v2/PF-container.md).
The container test inputs come unchanged from the
[container profile corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/vectors/v2/PF-container).
Whole-file checks, ordered listings, safe extraction and tree publication follow
[PF-files](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/PF-files.md)
and the unchanged [file-tree profile corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/PF-files).
The symbolic preflight inputs use the
[fixture definitions](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/python/scripts/gen_safe_extraction_vectors.py)
where a description omits members of a tree.
Catalogue authoring, whole-file checks and holder reconciliation follow
[PF-rollset](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/PF-rollset.md).
The reader test inputs come unchanged from the
[rollset profile corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/PF-rollset).
Nested read ordering and shared allowances follow
[PF-bundle](https://github.com/Blackcat-Informatics/gmeow-gts/blob/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/docs/v2/PF-bundle.md).
The Bundle test inputs come unchanged from the
[Bundle profile corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/vectors/v2/PF-bundle).
The work budget shared across a Bundle traversal, the credits each nested
result states and the eleven-field `capacity` record follow
[PF-bundle section 4](https://github.com/Blackcat-Informatics/gmeow-gts/blob/d2f278cc3df3d40a0b0d78a4b3a802fe1c3e6b08/docs/v2/PF-bundle.md)
and [P7 section 2.2](https://github.com/Blackcat-Informatics/gmeow-gts/blob/d2f278cc3df3d40a0b0d78a4b3a802fe1c3e6b08/docs/v2/P7.md).
The eleven work cases and the seven bundle cases derived from the text come
unchanged from the [corrected Bundle corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/d2f278cc3df3d40a0b0d78a4b3a802fe1c3e6b08/vectors/v2/PF-bundle).
Named-state snapshots project the selected run under P3 section 10a. The
dataset digest labels the resulting import. The ten projection cases use the
digests, loss counts and capacity limits from the
[snapshot fidelity corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/be9b027603f28a2a07c934d566ec6eb0514fbb77/vectors/v2/proposals/snapshot-projection-fidelity).
The [symmetric blank-node cases](https://github.com/Blackcat-Informatics/gmeow-gts/blob/5dcaf8c940211bf83cba15530a82a622f417a73f/vectors/v2/proposals/snapshot-projection-fidelity/twins.json)
use the projected source identifiers when L1 assigns positions within an orbit.
The registry 3 inputs under `crates/gts/tests/golden/snapshot/fidelity`
encode the case rows, blobs and reference records with the segment writer.
The two symmetric cases keep their original blank labels and dictionary order.
The appended case concatenates the directed and empty-graph segments and
selects the first commit. Each selector names a local commit.
Chunked writing uses the fixed gear table and cut rule of P4, and recipe
and value reconstruction use its unit scope.
The graph reader takes the file capacity limits from [P7](https://github.com/Blackcat-Informatics/gmeow-gts/blob/c646f9d98be7ff31ceb0cb96695ee5ccc75db04a/docs/v2/P7.md)
and delegates generation 1 inputs as specified in [P9](https://github.com/Blackcat-Informatics/gmeow-gts/blob/c646f9d98be7ff31ceb0cb96695ee5ccc75db04a/docs/v2/P9.md).
File-result accounting follows [P7 section 1.2](https://github.com/Blackcat-Informatics/gmeow-gts/blob/b73717edf9d2f1307419a6a592c9b285f53a20b7/docs/v2/P7.md#12-what-fills-each-field),
[P7 section 1.3](https://github.com/Blackcat-Informatics/gmeow-gts/blob/b73717edf9d2f1307419a6a592c9b285f53a20b7/docs/v2/P7.md#13-how-each-state-value-is-decided),
and [P1 section 6.7](https://github.com/Blackcat-Informatics/gmeow-gts/blob/b73717edf9d2f1307419a6a592c9b285f53a20b7/docs/v2/P1.md#67-finding-a-resync-item-where-framing-is-lost).
Only retained damaged regions count toward omitted content. Under
[P7 section 3.6](https://github.com/Blackcat-Informatics/gmeow-gts/blob/b73717edf9d2f1307419a6a592c9b285f53a20b7/docs/v2/P7.md#36-a-reader-of-an-older-registry-version),
a registry 1 reader treats a sealed frame as an unknown critical frame
without counting it as an unopened sealed frame.
Compaction follows P7 sections 4.2 through 4.5 for the canonical item
sequence and refusal order, using P3 section 11 for terms and rows and P4
section 7 for value and blob packs. Stored payloads use the native zstd
encoder with the level, window and size rule of P7 section 4.2.
Indexed range reads follow [P7 section 3.9](https://github.com/Blackcat-Informatics/gmeow-gts/blob/06b9c13e20b914166846d2893460b467e45dbc90/docs/v2/P7.md#39-reading-by-range).
The range fixtures come from that revision's `vectors/v2/P7` directory.
Index statistics follow
[P5 section 4.1](https://github.com/Blackcat-Informatics/gmeow-gts/blob/b73717edf9d2f1307419a6a592c9b285f53a20b7/docs/v2/P5.md#41-the-index-frame):
the predicate tally counts accepted quad rows, while the graph directory
uses written row coordinates.
Forward arrivals use the value and fold rules of
[P7 section 3.8](https://github.com/Blackcat-Informatics/gmeow-gts/blob/b73717edf9d2f1307419a6a592c9b285f53a20b7/docs/v2/P7.md#38-reading-as-a-stream).
The `P7/stream-row-values.bin`, `P7/stream-frame-items.bin`,
`P1/resync-order-decision-point.forward.bin` and
`P1/resync-heal-no-witness-past-region.forward.bin` fixtures come from the
same revision as the range fixtures.
The binary fixtures in `crates/gts/tests/fixtures/v2`
preserve their upstream paths and bytes from `vectors/v2`. Their SHA-256
values match the upstream manifests. The `P1/frame-test-array-long-form.bin`
fixture comes from the revision cited for P1. The header identity expectation
follows P1 section 10.2.
The `P1/append-check-filler.bin` fixture preserves the checked append and
post-filler lineage bytes from the [pinned P1 corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/38cef58973c5190ccdc5b0a38973b79e1dc64ae3/vectors/v2/P1).
The same corpus supplies `P1/resync-filler-capacity-spent.ample.bin` for
the shared decoded-capacity and recovery admission boundary.
The earlier-damage and resumed-recovery controls use the same corpus
through `P1/append-check-filler-after-damage.bin` and
`P1/append-check-recovery-resumed.bin`.
The checked append filler limit uses `P1/resync-filler-cap.4094.bin`
from the same corpus. Its untouched torn prefix also supplies the
one-byte-shorter comparison.
The length-only resync writer uses the pinned `P1/append-resync-length-only.bin`
fixture to verify an opener emitted without read evidence.
The same writer uses `P1/append-resync-fresh-after-pad.framing.bin` to verify
both writes when the file grows before its first append lands.
Append outcome and lineage controls use the pinned P1 files
`append-read-failed.fail-after-header.bin`, `append-torn-first-header.ten.bin`,
`append-segment-unreadable-head.file.bin` and
`append-generation.header-generation-3.bin` without changing their bytes.
The unreadable-segment filler control takes its original prefix and exact
filler span from the unchanged `P1/resync-filler-unreadable-segment.whole.bin`.
The passive observed-defect controls use the unchanged
`P1/marks-observed-judged-by-nothing.count-1.bin`,
`P1/marks-observed-judged-by-nothing.count-7.bin` and
`P1/marks-observed-on-scope.bin` cases from the same pin.
The native whole, forward and sparse observations use the
[comparison protocol](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/GTS-CONFORMANCE.md)
and [fixture input definitions](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/README.md).
Site admission and route selection follow
[the application guide, sections 5.11 and 7.5](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/GUIDE-applications.md).
The native host example reads the
[site releases and trust inputs](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/examples/INDEX.md#site-release)
from a separate checkout.
Host isolation follows the AT Protocol
[domain guidance for production](https://atproto.com/guides/going-to-production#domain-names).
The recovery scanner follows
[P1 section 6.7](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P1.md).
The structural closing index fixtures `P7/idx-structural-index.index.bin`,
`P7/idx-structural-index.structural.bin` and `P7/idx-structural-index.v1-header.bin`
are byte copies from the [revision d2f278cc](https://github.com/Blackcat-Informatics/gmeow-gts/tree/d2f278cc3df3d40a0b0d78a4b3a802fe1c3e6b08/vectors/v2/P7),
and are identical at [revision 49b83964](https://github.com/Blackcat-Informatics/gmeow-gts/tree/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P7).
The JSON fixtures `P7/idx-structural-index.json` and `P7/admission.json` are byte
copies from the [revision 49b83964](https://github.com/Blackcat-Informatics/gmeow-gts/tree/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P7);
revision d2f278cc holds different bytes for both. The whole-read admission rows read
`P8/snapshot-recipient/publication.bin` and `P8/snapshot-recipient/materials.json`, byte
copies from the [revision 49b83964](https://github.com/Blackcat-Informatics/gmeow-gts/tree/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P8/snapshot-recipient),
checked against its `SHA256SUMS`. The frame follows
[P5 section 4.1a](https://github.com/Blackcat-Informatics/gmeow-gts/blob/d2f278cc3df3d40a0b0d78a4b3a802fe1c3e6b08/docs/v2/P5.md#41a-the-structural_index-frame).
Private inline reads and the recipient observations use
[P8 sections 6.9, 6.10 and 10](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P8.md)
and the source, publication, materials and cases from that revision of
[the recipient suite](https://github.com/Blackcat-Informatics/gmeow-gts/tree/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P8/snapshot-recipient).
Key validation and cancellation follow
[P7 section 2.2](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P7.md).
Direct blob authoring derives the substring filter and declaration posting
from the written occurrence under
[P4 section 1.1](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P4.md#11-unit-occurrences-for-substring-search)
and [P5 sections 4.6](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P5.md#46-unit-substring-indexes)
and [4.7](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P5.md#47-source-indexes).
Whole-read unit selection applies the occurrence, probe and signature
requirements of [P7 section 3.9b](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P7.md#39b-unit-substring-selection).
Completed forward binding selection applies the same framing and signature
requirements through [P7 section 3.9c](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P7.md#39c-source-occurrence-selection).
Ordered probe decisions use the output grant in
[P7 section 3.9d](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P7.md#39d-collection-and-boundary-selection).
Logical unit joins follow [P4 section 1.1](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P4.md#11-unit-occurrences-for-substring-search).
The probe and exact-match controls use the
[FX-114 examples](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/FIXTURES.md#fx-114-verified-negatives-and-necessary-scans).
The `P5/string-index.*` fixtures are byte copies from the
[same corpus revision](https://github.com/Blackcat-Informatics/gmeow-gts/tree/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P5),
checked against its `vectors/v2/SHA256SUMS`.
The [collection search fixture](crates/gts/tests/fixtures/v2/P5/collection-search.json)
`e051d151d3617908bf9444db113d9d888f096969bd7b93fcdf441ee517c72666`
is a byte copy from the same revision.
The certification admission cases `P11/admission.json` and the matching
`P11/INDEX.md` are byte copies from the same revision, checked against the same
digest list. The generic carrier checks follow
[P11 section 1.1](https://github.com/Blackcat-Informatics/gmeow-gts/blob/d2f278cc3df3d40a0b0d78a4b3a802fe1c3e6b08/docs/v2/P11.md#11-generic-reader-checks),
and dedicated appends follow
[P1 section 2.1a](https://github.com/Blackcat-Informatics/gmeow-gts/blob/d2f278cc3df3d40a0b0d78a4b3a802fe1c3e6b08/docs/v2/P1.md#21a-growing-a-file).
The payload reference fixtures `P1/payload-reference.*` are byte copies from the [revision 785dbb14](https://github.com/Blackcat-Informatics/gmeow-gts/tree/785dbb14/vectors/v2/P1), checked against its `vectors/v2/SHA256SUMS`. The grammar and resolution follow P1 section 3.1a, the direct payload store and reference lookup follow P7 sections 3.8 and 3.9, and repair follows P5 section 7.2 at the same revision.
The nesting fixtures `P1/nesting-wire.*` and `P1/nesting-payload.*` are byte copies
from the [revision 5bcd04b0](https://github.com/Blackcat-Informatics/gmeow-gts/tree/5bcd04b02d8692021cf5b858d3981a6543700723/vectors/v2/P1).
The depth bound and its refusal follow
[P1 section 6.3a](https://github.com/Blackcat-Informatics/gmeow-gts/blob/5bcd04b02d8692021cf5b858d3981a6543700723/docs/v2/P1.md#63a-nesting-depth)
at the same revision.
The native publication fixtures in `crates/gts/tests/fixtures/v2/proposals/snapshot-publication`
come verbatim from the [publication corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/837b112b33694dae8951dab5ef367c5ae27a321e/vectors/v2/proposals/snapshot-publication).
The HTTP replay uses the public registry 3 source and publication from
`crates/gts/tests/golden/snapshot/publication.bin`. The dictionary, quad
pages and manifest match the standalone layout in the
[publication vectors](https://github.com/Blackcat-Informatics/gmeow-gts/tree/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P10/snapshot-publication).
The source state, catalog and publication use the local registry 3 pins.
The detached derivation uses the registry 3 fixture and a public test key.
Publication, catalog selection, P4 ranges and signed assertion segments follow
[P10 sections 5 and 10](https://github.com/Blackcat-Informatics/gmeow-gts/blob/e26896aa92a2af7aa695caacd9260687e9bc2b5b/docs/v2/P10.md).
The full-span parity writer uses the field, matrix and shard geometry of P5
sections 6.1 through 6.5. Its byte identity expectation is the BLAKE3 digest
of the decoded `P5/parity-placement.crossing.bin.zst` fixture at that
revision, checked against the upstream SHA-256 manifest.

Native snapshot dictionary, graph and permutation fixtures are byte copies of the upstream
[P10 revision-one layout corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/9c28b9fdabe78db9ba66b167358917deebaa0b0b/vectors/v2/P10/snapshot-native-layout).
The independent member publications and their global blank mappings come from the
[P10 revision-two shard corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/9c28b9fdabe78db9ba66b167358917deebaa0b0b/vectors/v2/P10/snapshot-shards).

HTTP snapshot discovery follows
[P10 QD-5 and QD-6](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P10.md#bounded-discovery)
and [P1 section 7](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P1.md).
The fixed-length transport uses the entity tag, conditional request
and single byte range rules in
[RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html).

The composition rules follow
[P10 section 7](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P10.md#7-compound-query-evidence)
and the repeated binding law in
[P10 section 8.7, QS-17](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P10.md#87-paged-query-descriptors).
The native observer uses the
[primitive scan inputs](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P10/snapshot-query-evidence/cases.json)
and [lexical witnesses](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P10/snapshot-descriptors/witnesses.json)
from the same suite.

The paged descriptor reader and writer follow
[P10 sections 8.7 and 9](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/v2/P10.md#87-paged-query-descriptors).
The complete [descriptor segment](crates/gts/tests/fixtures/v2/P10/paged-descriptors.bin)
has SHA-256 `909f22e8db2a58b8c4b6ce8b2551475077f6170c1f1f1008c78f12df224ee8f2`.
It is a byte copy of the registry 3 segment for the
[seven-quad projection](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/v2/P10/paged-descriptors.json).
The standalone segment commits after its descriptor catalog. The local
publication shares every byte through that catalog and adds the native
layout before committing.

The local registry 3 files under `crates/gts/tests/golden/snapshot`
use the RDF rows from the publication, native layout, descriptor counts
and shard corpora. The segment writer encodes each source and names its
commit. The snapshot writer binds the unchanged layout blocks to the new
source identifiers. The shard set binds both new member publications.
The invalid set exchanges the two global blank positions of its second
member and recomputes the dependent block digests and commit. This
isolates the mapping error from a stale member or a damaged frame.

The four local `object-*.bin` files wrap the same publication in an
inline object, pack, recipe or external reference. Each uses a registry 3
opener and a new chain of frame identifiers over the supplied bodies.
The competing offer test relocates only the two complete registry 3
publication segments from the publication corpus.

Extraction policy:

- Source repositories are read-only during this phase.
- `purrdf-core` is the transport-independent primitive layer.
- `purrdf-slice` carries the ontology-structure layer: slice catalogs,
  dataset-level wrappers, ownership/dependency analysis, and generated
  projection inputs.
- `purrdf-gts` is the GTS container engine: CBOR sequence, transforms, fold,
  verification, signing, encryption, files, and transport policy.
- RDF text/native-store/profile codecs formerly exposed by `gmeow-gts` are not
  exported by `purrdf-gts`; purrdf owns those adapters on top of purrdf
  primitives.
- SHACL and ShEx are part of purrdf's shape scope. SHACL is present in
  `crates/shapes`; current source checkouts expose ShEx as projection/export
  logic and dependency metadata rather than a standalone crate, so a purrdf ShEx
  API still needs to be defined.

Cutover staging:

- The carrier-layer cutover is COMPLETE on the gmeow side except the
  research-object stage: gmeow deleted its thirteen RDF-kernel crates and
  consumes the `purrdf` facade; the schema, LPG/tabular and SHACL surfaces run
  on their PurRDF replacements, and the parquet consumer was retired outright.
- The reasoning-substrate cutover has not begun: gmeow's `crates/logic` remains
  fully native, by its own single-authority policy.
- See [`docs/CUTOVER.md`](docs/CUTOVER.md) for the full dated record, the
  prerequisites (including the `purrdf-datalog` crates.io bootstrap), and the
  per-layer port order with its seams.

## SPARQL Rules

The [SPARQL 1.2 Rules Working Draft](https://www.w3.org/TR/2026/WD-sparql12-rl-20261222/)
defines the default grammar, scope, dependency and evaluation laws in
sections 4, 6 and 7. The [W3C Rules suite](https://github.com/w3c/data-shapes/tree/0c628d7b11793cf6faa4193b5f6263a0550bdd38/shacl12-test-suite/tests/sparql-rl)
supplies external comparison cases for that draft.

## SPARQL order windows

The [SPARQL solution sequence rules](https://www.w3.org/TR/sparql12-query/#solutionModifiers)
define the sequence observed by ordering and slicing.
[Introspective Sorting and Selection Algorithms](https://www.cs.rpi.edu/~musser/gp/introsort.ps)
describes limiting quickselect partition depth. The evaluator uses a depth bound
when selecting the page boundaries and sorts the full sequence when either
partition reaches that bound.

[Materialization Strategies in a Column-Oriented DBMS](https://doi.org/10.1109/ICDE.2007.367892)
compares intermediate representations that retain positions or copy values.
The resident finite-order path keeps computed term identifiers and borrows the
corresponding arena values during key projection.
Sparse heaps project candidate keys in comparison order and defer later
keys until a candidate can reach the retained boundary.

[Implementing Sorting in Database Systems](https://doi.org/10.1145/1132960.1132964)
discusses normalized sort keys. The evaluator checks that each integer or IRI
fits an exact encoding before relying on unsigned word order.
[Time Bounds for Selection](https://doi.org/10.1016/S0022-0000%2873%2980033-9)
establishes linear selection. Rust's
[`select_nth_unstable_by`](https://doc.rust-lang.org/std/primitive.slice.html#method.select_nth_unstable_by)
partitions the encoded ranks, with the input ordinal breaking ties. The
general RDF comparator can return a typed refusal and uses fallible partitioning.

The [buffered selector](https://github.com/google/guava/blob/master/guava/src/com/google/common/collect/TopKSelector.java)
illustrates filtering against a retained boundary between partitions. The
[TopN operator](https://github.com/duckdb/duckdb/blob/main/src/execution/operator/order/physical_top_n.cpp)
illustrates sharing a boundary with upstream filters.
[Optimal Aggregation Algorithms for Middleware](https://doi.org/10.1016/S0022-0000%2803%2900026-6)
derives a stopping threshold from sorted score access and monotone aggregation.
[RDF-3X](https://www.vldb.org/pvldb/vol1/1453927.pdf) uses multiple physical
index orders. PurRDF subject scans certify dataset identity order. An arbitrary
sort expression requires evaluation to establish its value order.

[Efficient Execution of Top-K SPARQL Queries](https://doi.org/10.1007/978-3-642-35176-1_22)
and [Optimal Algorithms for Ranked Enumeration of Answers to Full Conjunctive Queries](https://www.vldb.org/pvldb/vol13/p1582-tziavelis.pdf)
motivate checking whether a join can emit a ranked prefix. PurRDF's cardinality
estimates bound neither the score of an unseen witness nor its position among
ties. The evaluator preserves child order among candidates. A forward
selection can skip a join branch only when its fixed leading sort keys
already rank strictly behind the retained boundary. Every extension keeps
those bindings, and the boundary can only improve.
The [vectorized execution study](https://www.cidrdb.org/cidr2005/papers/P19.pdf)
motivates testing compact batches separately from row construction.

## RIF rules and groups

[RIF Core 1.0 rule syntax](https://www.w3.org/TR/2013/REC-rif-core-20130205/#part-rule-language)
allows ground implications outside `Forall`. [RIF Core semantics](https://www.w3.org/TR/2013/REC-rif-core-20130205/#sec-core-semantics)
uses [RIF BLD formula interpretation](https://www.w3.org/TR/2013/REC-rif-bld-20130205/#sec-interpretation-of-formulas),
where an empty conjunction is true and nested groups contribute a conjunction
of their sentences.
The [RIF Core XML schema](https://www.w3.org/TR/2013/REC-rif-core-20130205/#sec-xml-core)
sets the multiplicity of document, rule, frame and import fields.
Its constant representation carries the lexical text, including the whitespace
of an [XSD string](https://www.w3.org/TR/2012/REC-xmlschema11-2-20120405/#string).
An `xsd:` constant applies its datatype's `whiteSpace` facet (`preserve` for `xsd:string`,
`replace` for `xsd:normalizedString`, `collapse` for every datatype modeled by `purrdf-xsd`
and for `xsd:language`, `xsd:Name`, `xsd:NCName` and `xsd:NMTOKEN`) and then requires the
lexical form of those datatypes to belong to the datatype. An `xsd:` IRI outside that list keeps
its text unchanged. A `declare` element holds only variables.
Every variable of a rule is declared by its `Forall`. A rule with an empty premise
asserts its head, whether it is quantified, unquantified or built directly.

RIF represents RDF strings and language-tagged literals as `rdf:PlainLiteral`
constants. The lexical form contains text followed by an `@` and a language
suffix that can be empty. A nonempty suffix follows the RFC 5646 `langtag`
production.
[RIF and RDF symbol correspondence](https://www.w3.org/TR/2013/REC-rif-rdf-owl-20130205/#tab-rif-rdf-symbol-correspondence)
[Plain literal lexical mapping](https://www.w3.org/TR/2012/REC-rdf-plain-literal-20121211/#Definition_of_the_rdf:PlainLiteral_Datatype)

## SHACL Recommendation

The [2017 SHACL Recommendation](https://www.w3.org/TR/2017/REC-shacl-20170720/)
defines the contextual forms of Core parameters and conformance for the dated
Recommendation profile. The [Advanced Features Note](https://www.w3.org/TR/2017/NOTE-shacl-af-20170608/)
defines its positional node-expression calls and shape-attached triple rules.

## SHACL Node Expressions

The November 26 profile follows the [SHACL 1.2 Node Expressions editor's draft](https://github.com/w3c/data-shapes/blob/b59a977a336fd7e99a1312318923fc2ceaca7ba8/shacl12-node-expr/index.html)
and its [SPARQL function vocabulary](https://github.com/w3c/data-shapes/blob/b59a977a336fd7e99a1312318923fc2ceaca7ba8/shacl12-vocabularies/shnex-sparql.ttl).
Shape conditions follow the [SHACL 1.2 Core editor's draft](https://github.com/w3c/data-shapes/blob/b59a977a336fd7e99a1312318923fc2ceaca7ba8/shacl12-core/index.html)
at the same revision.

The [November 26 SHACL SPARQL function evaluation](https://github.com/w3c/data-shapes/blob/b59a977a336fd7e99a1312318923fc2ceaca7ba8/shacl12-node-expr/index.html#sparql-function-evaluation)
uses the [SPARQL 1.2 Working Draft's `sameValue`](https://www.w3.org/TR/2026/WD-sparql12-query-20261119/#func-sameValue).
RDF term identity is checked before ill-typed-literal rejection, so identical
ill-typed terms compare equal. SPARQL explicitly equates float and double NaN and
identifies positive, negative and unsigned zero as equal.
[RDF 1.2 literal values](https://www.w3.org/TR/2026/CRD-rdf12-concepts-20261116/#literal-value)
make base direction part of a directional language string, and
[literal term equality](https://www.w3.org/TR/2026/CRD-rdf12-concepts-20261116/#dfn-literal-term-equality)
compares language tags case-insensitively.

Where SPARQL delegates knowledge of equal and unequal values to the processor,
PurRDF compares the exact represented numeric values, avoiding the lossy
promotion of [SPARQL operator equality](https://www.w3.org/TR/2026/WD-sparql12-query-20261119/#OperatorMapping).
[XSD integer](https://www.w3.org/TR/2012/REC-xmlschema11-2-20120405/#integer)
derives from decimal, so integer `7` equals decimal `7.0`. Double `1.0E0` differs from decimal
`1.000000000000000001`. The value-space definitions for
[XSD float](https://www.w3.org/TR/2012/REC-xmlschema11-2-20120405/#sec-vs-float)
and [XSD double](https://www.w3.org/TR/2012/REC-xmlschema11-2-20120405/#sec-vs-double)
distinguish signed infinities. PurRDF treats infinities of the same sign as equal
across the two widths. Recognized disjoint primitive values, such as a boolean
and a string, compare unequal, consistent with
[XSD equality](https://www.w3.org/TR/2012/REC-xmlschema11-2-20120405/#equality).
The [approved SHACL case](https://github.com/w3c/data-shapes/blob/b59a977a336fd7e99a1312318923fc2ceaca7ba8/shacl12-test-suite/tests/node-expr/shnex-sparql/sameValue.ttl)
compares identical integer terms. The cross-type cases are checked separately.

The [W3C SPARQL function vocabulary for SHACL Node Expressions](https://github.com/w3c/data-shapes/blob/0ed3f9b4273c2debba0125a7ed5c9dc3cd4b741c/shacl12-vocabularies/shnex-sparql.ttl)
defines `sparql:encode-for-uri`. PurRDF accepts it alongside `sparql:encode`
and `sparql:encodeForUri`. All three use SPARQL `ENCODE_FOR_URI`.

## SHACL Inference Rules

[SHACL 2017 §1.5](https://www.w3.org/TR/2017/REC-shacl-20170720/#shacl-rdfs)
requires a failure for an unsupported `sh:entailment` value.
[SHACL Advanced Features §8.3](https://www.w3.org/TR/2017/NOTE-shacl-af-20170608/#h-rules-1)
names the all-rules regime `sh:Rules`.
[SHACL 1.2 Inference Rules](https://github.com/w3c/data-shapes/blob/b59a977a336fd7e99a1312318923fc2ceaca7ba8/shacl12-inference-rules/index.html#L1094-L1113)
names it `sh:RulesEntailment`. Both supported spellings run the rules before
validation.

The [November 23 editor's draft](https://github.com/w3c/data-shapes/blob/eacdef4528d66ee116f0ac9118d968c5717c7233/shacl12-inference-rules/index.html)
defines `urn:graph:base` as the original data graph without inferred triples.
The selected rule dataset law exposes it to SPARQL queries without changing
the default evaluation graph. Dataset inputs contribute only their original
default graph to the named base, while the growing default graph still reads
the flattened SHACL projection. A caller that has already selected a SHACL
data graph supplies that graph as the named base.

## Rust CI cache

The native test, Python test, and conformance jobs share a cache using
rust-cache v2.9.3. Its cleanup recognizes Cargo's current package
directories, including names that contain hyphens.
[Pinned cleanup source](https://github.com/Swatinem/rust-cache/blob/d1527c8f67ef9af357290475d4af4b0fab8f12e0/src/cleanup.ts) · [Upstream release](https://github.com/Swatinem/rust-cache/releases/tag/v2.9.3)

The cache policy uses the pinned action's
[key selection](https://github.com/Swatinem/rust-cache/blob/d1527c8f67ef9af357290475d4af4b0fab8f12e0/src/config.ts)
and [save conditions](https://github.com/Swatinem/rust-cache/blob/d1527c8f67ef9af357290475d4af4b0fab8f12e0/src/save.ts).
Native shard diagnostics use Cargo's
[build analysis](https://doc.rust-lang.org/cargo/reference/unstable.html#build-analysis)
and [timings](https://doc.rust-lang.org/cargo/reference/timings.html).

## Datalog physical primitives

A later snapshot than the original extraction above: `../gmeow-ontology` at
`8906e41b15d5adaeccede35dab7e36c7eab86147`.

Every module of `purrdf-datalog` is accounted for below, ported or authored.
An earlier revision of this section named only the first four and was corrected:
the relicensing basis has to cover what was actually taken, and an incomplete
record is the one kind of provenance error that cannot be caught by a gate —
`scripts/check-licenses.py` verifies that a file *declares* an identifier, never
that the declaration is warranted.

Ported from that snapshot's `crates/logic/src/physical/`, module for module:

| module | upstream |
| --- | --- |
| `id` | `physical/id.rs`, with the branded-id type from `crates/term-arena/src/id.rs` |
| `arena` | `physical/arena.rs` |
| `bitset` | `physical/bitset.rs` |
| `binding_pattern` | `physical/binding_pattern.rs` |
| `store` | `physical/store.rs` |
| `cursor` | `physical/cursor.rs` |
| `plan` | `physical/plan.rs` |
| `seminaive` | `physical/seminaive.rs` |
| `chase` | `physical/chase.rs` |
| `proof` | `physical/proof.rs` |
| `synth_corpus` | `crates/logic/src/synth_corpus.rs` |

`cache` is a split: its plan identity, cache and canonical rule hash come from
the tail of `physical/plan.rs`; its contract hash is authored here, modelled on
the upstream contract-hash idea but computed over data rather than source text,
because this workspace's wasm artifact is size-budgeted and embedding source to
checksum it would spend the budget on a checksum.

`clause` and `lib` are authored here. The DL-clause IR has no upstream
counterpart: the disjunctive-TGD shape carrying atomic, conjunctive, disjunctive
and empty heads in one type was designed for this crate.

The source is licensed `AGPL-3.0-only`; the port is relicensed
`MIT OR Apache-2.0 OR MulanPSL-2.0` under common ownership by the copyright holder. Every ported
file carries a fresh SPDX header and no upstream licence text survives.

The port is not a transcription. Three couplings were removed rather than
vendored: the sister project's error and arbitrary-precision crates (unused by
these modules), its shared term arena (the branded `Id<C>` is now defined here),
and `smallvec` (replaced by a fixed-capacity inline tuple, so the port added no
dependency of its own and the handles become `Copy`; the crate's runtime
dependency set is deliberately small and is checked from its manifest, not from
this sentence). Ordering was tightened
beyond the source — `BindingPattern` and `TermRef` gained a total order so index
selection can key an ordered map rather than a hash map, because in this crate no
map iteration order may reach an output path. Nightly `portable_simd` and
`unsafe` are absent from the ported subset, so the crate holds
`#![forbid(unsafe_code)]` on stable without rewriting.

### Joint acyclicity and chase scheduling

The [upstream Horn null-flow implementation](https://github.com/Blackcat-Informatics/gmeow-ontology/commit/895166f8b588b285a4ff50c325c3989aa90a6b3c)
establishes the watcher formulation of joint acyclicity. The native
implementation uses factored constant-mask routes over every RDF slot, packed
adjacency, reusable origin marks and the shared Tarjan kernel.
The [upstream Datalog-first schedule](https://github.com/Blackcat-Informatics/gmeow-ontology/commit/0e9a889a4ee167f56cac1c2f46e5fd7a45f96c35)
and [producer-class partition](https://github.com/Blackcat-Informatics/gmeow-ontology/commit/12e5c4f8a395971c49126dbcdb6d822eb04f635f)
specify which passes accumulate deltas. The native chase uses store row
positions and the existing semi-naive planner to realize those passes.
The [corrected restricted chase report](https://iccl.inf.tu-dresden.de/w/images/4/4f/Technical_report_RJA_correction.pdf)
gives the restricted dependency criterion and its reliance on a closed
Datalog premise.

Source specialization proves reachable-writer absence before reading immutable
selectors. The independent-pivot case evaluates the remaining selector join
once for the exact exchangeable class, then emits every original term identity.
Correlated projections compare full tuples and share duplicate support by
content. See [reachable writers](https://github.com/Blackcat-Informatics/gmeow-ontology/commit/51b7abd40cbdccf79c525086a853a2ec132ffc1d),
[exchangeable value classes](https://github.com/Blackcat-Informatics/gmeow-ontology/commit/40588d5d89b68b2c1f8f9bd74c1f2c92e27a20ff)
and [content-shared support](https://github.com/Blackcat-Informatics/gmeow-ontology/commit/fee7e66b5663a0fc1a522397ff3f6e0828300a1f).

## Goal-directed backward resolution (SLG/WFS)

The same later snapshot as above — `../gmeow-ontology` at
`8906e41b15d5adaeccede35dab7e36c7eab86147` — for a second port, into the same
`purrdf-datalog` crate:

| module | upstream |
| --- | --- |
| `unify` | `crates/logic/src/physical/unify.rs` |
| `resolve_fol` | `crates/logic/src/physical/resolve_fol.rs` (+ `resolve_fol/tests.rs`) |

`term` is authored here: upstream's `unify.rs`/`resolve_fol.rs` operate over
`gmeow-term-arena`'s hash-consed `TermDag`/`NodeData` (compound applications and
simple binders over locally-nameless de Bruijn variables, plus first-class
unification metavariables), a dependency this crate does not have and does not
want (it is a whole sister crate, not a module). `term` is a from-scratch,
self-contained arena holding exactly the same shape, keyed by this crate's own
branded `Id<C>` (three new brands: `Node`, `Meta`, `Sym`), hash-consed with the
same fixed-key-`purrdf_hash::fixed::FixedHasher` + `hashbrown::HashTable` pattern `crate::proof::ProofArena`
already established in this crate — so the port introduces no new dependency and
no new interning idiom.

The relicensing statement is the same as above: the source is licensed
`AGPL-3.0-only`; the port is relicensed `MIT OR Apache-2.0 OR MulanPSL-2.0` under common
ownership by the copyright holder, with a fresh SPDX header on every file and no
upstream licence text retained.

Couplings removed, beyond the term arena already named: `gmeow_errors` (unify.rs
has none; resolve_fol.rs's one error site — an internal-invariant panic path —
is not reachable from a normal call and is not carried as a typed error here);
`gmeow_math::Rational` (neither file uses it at all — checked by grep, not
assumed); `smallvec` (not used directly by either file upstream either — it is
`gmeow-term-arena`'s internal `MetaSet` representation, which does not exist
here because `free_meta` is a plain sorted-deduplicated `Vec<MetaId>` per node);
`blake3` content-addressed rule-firing IRIs (upstream's `resolve_fol.rs` names a
ground rule application by a BLAKE3 digest over the rule IRI's lexical text,
because its proofs are read back into RDF by `goal_directed.rs`'s projection —
this port's proofs are a plain Rust tree, never serialized to RDF, so a rule is
named by its authored `usize` index instead, exactly as this crate's own
`crate::proof::ProofArena` already names a rule by index rather than by a minted
identity). `HashMap`/`HashSet` become `BTreeMap`/`BTreeSet` throughout both
files — a deliberate strengthening, not an oversight: this crate's determinism
doctrine forbids a map whose iteration order could reach an output path, and
upstream's unsorted hash containers would have been exactly that path for the
tabling engine's demand/answer sets.

`goal_directed.rs` was read in full and NOT ported. Its own module doc states
its entire reason for existing: it is "the single thin, honest `pub` façade"
that lowers gmeow's RDF-AUTHORED `logic:ReasoningProgram` corpus (parsed by the
sister crate `gmeow-logic-compile`'s Turtle frontend) into `resolve_fol`'s
input, proof-checks every answer, and projects checked answers into RDF for a
downstream pipeline stage. Every one of those three responsibilities is coupled
to authoring machinery this repository does not have and is not building —
purrdf mints no vocabulary, so it has no `logic:ReasoningProgram` authoring
vocabulary to parse in the first place, and building one would be a separate,
unrequested capability. What `goal_directed.rs` does NOT provide is any
resolution logic of its own: by its own doc, "it is NOT a fork of the engine…
never re-implementing resolution," and a sibling module's doc (`runtime.rs`)
independently classifies it as "a downstream consumer of the decision path… not
part of what dispatch_query decides." The goal-directed BACKWARD-RESOLUTION
capability the task asks for is therefore delivered in full by the `resolve_fol`
port alone; what `goal_directed.rs` would have added on top — a program
lowering, proof-checking, and a projection — is instead provided by
`resolve_fol::solve_datalog_goal`, a lowering FROM this crate's own `DlClause`/
`ClauseAtom` Datalog IR (not from an RDF-authored program the way upstream's
lowering was), exactly as `goal_directed.rs` was for gmeow's data.

`purrdf-entail`'s chase explanation calls it: every `explain_conclusion` re-derives
its conclusion BACKWARD over the same clause program, so a proof is reached by two
engines sharing only that program and a disagreement fails the call.

Whether the search can REFUTE depends on reaching a fixpoint, which a confirmation
does not need. `Simple`, `Rdf` and `D` reach one in microseconds. `Rdfs` and `OwlRl`
are skipped on COST rather than inability: measured in release, RDFS reaches
`Complete` in ~4.8s — its refutation branch is live — and OWL 2 RL is budget-cut to
`Partial` at ~31s, with both reporting a confirmation. Neither is affordable per
explanation, so the certificate reports `backward skipped` for them. The port is kept
faithful because it is also the receiving surface for the sister project's
goal-directed layer.

## The combined approach (`purrdf-entail::combined`)

`crates/entail/src/combined.rs` is ORIGINAL work, not a port: `gmeow-ontology`
at the snapshot above has no combined-approach, rolling-up, or filtration
implementation anywhere in `crates/logic` or `crates/conformance` — grepped and
confirmed absent before writing it. It implements the Lutz/Toman/Wolter and
Stefanoni/Motik/Horrocks combined approach for the Horn fragment
`purrdf-datalog`'s existing restricted chase (`crate::chase`) already
certifies: a TBox's `A ⊑ B` / `A ⊑ ∃r.B` axioms over named vocabulary lower into
`DlClause`s, the chase materializes the existential witnesses those axioms
license, and a caller filters out any answer that would bind a distinguished
query variable to one — see that module's own doc for the full account of the
gap it closes in `owl_dl::query::materialize_dl_reported`'s query-independent
augmentation.

## Locality-based module extraction

`crates/entail/src/reasoner/module.rs` (syntactic locality module extraction —
`BOT`, `TOP`, `STAR`) is ported from the same later snapshot as the datalog
physical primitives: `../gmeow-ontology` at
`8906e41b15d5adaeccede35dab7e36c7eab86147`, upstream module
`crates/logic/src/slme/mod.rs` (+ `slme/tests.rs`). The same relicensing basis
applies: the source is `AGPL-3.0-only`, the port is relicensed
`MIT OR Apache-2.0 OR MulanPSL-2.0` under common ownership by the copyright holder, every ported
file carries a fresh SPDX header, and no upstream licence text survives. An
earlier revision of this file omitted this row; the omission is exactly the
provenance error the datalog section's own correction note warns about, and the
record now covers it.

## Source-revision reachability

The five per-surface source revisions cited in the extraction section above
(`2e613ac3…`, `6cfd86d0…`, `c91195e0…`, `d7745068…`, `154921dd…`) were branch
commits in the sister repository, whose history squash-merges; they are no
longer reachable there. The migration evidence they anchored is preserved on
THIS repository's side: the extraction branch's own import commits carry the
copied file contents byte-for-byte, so content identity is attested by this
history even where the upstream commit ids no longer resolve. The later
snapshot used for the datalog, module-extraction and unify/SLG ports —
`8906e41b15d5adaeccede35dab7e36c7eab86147` — is reachable: it is a mainline
commit in the sister repository.

## Tagged source archive

Git writes the archive from the commit object using its timestamp and tar
commit record. The release script fixes the tar permission mask and refuses
export attributes that would remove or substitute paths. GNU gzip omits its
filename and timestamp fields. [Git archive documentation](https://git-scm.com/docs/git-archive) · [GNU gzip options](https://www.gnu.org/software/gzip/manual/gzip.html#Invoking-gzip)

## Published Rust quickstart

The postpublication check uses the caller's workflow revision for the verifier
and reads only the two README blobs from the release tag's verified commit.
It checks their Git object hashes before extracting the programs. The
published crate's attestation binds the release workflow, tag and commit.
The standalone Cargo lockfile binds the same registry crate checksum.
[Reusable workflow context](https://docs.github.com/en/actions/reference/workflows-and-actions/reusing-workflow-configurations#github-context) ·
[GitHub Git database API](https://docs.github.com/en/rest/git) ·
[GitHub attestation verification](https://cli.github.com/manual/gh_attestation_verify) ·
[Cargo lockfile guide](https://doc.rust-lang.org/cargo/guide/cargo-toml-vs-cargo-lock.html)

## Release runtime artifacts

Release workflows select Rust components from the signed-version release
manifest and record each component digest in the download inventory. Native
Python qualification uses the exact archives published by
`actions/python-versions`; uv and Syft use their exact upstream release
archives. The workflows verify repository-recorded SHA-256 values before
extracting or executing any archive.
[Rust 1.100.1 release manifest](https://static.rust-lang.org/dist/2026-11-27/channel-rust-1.100.1.toml) ·
[Python versions manifest](https://github.com/actions/python-versions/blob/main/versions-manifest.json) ·
[uv 0.13.10 release](https://github.com/astral-sh/uv/releases/tag/0.13.10) ·
[Syft 1.42.3 release](https://github.com/anchore/syft/releases/tag/v1.42.3)

## Workflow proof grammar

The workflow security gate derives effective shell and environment state from
GitHub Actions scope precedence. Its shell expansion model follows Bash prompt
transformation semantics, and its interpreter environment classification
follows the documented Node.js, npm, Python and Cargo startup controls.
[GitHub Actions workflow syntax](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax) ·
[Bash parameter expansion](https://www.gnu.org/software/bash/manual/bash.html#Shell-Parameter-Expansion) ·
[Node.js command-line environment](https://nodejs.org/api/cli.html#environment-variables) ·
[Node.js module search paths](https://nodejs.org/api/modules.html#loading-from-the-global-folders) ·
[npm configuration environment](https://docs.npmjs.com/using-npm/config/#environment-variables) ·
[Python command-line environment](https://docs.python.org/3/using/cmdline.html#environment-variables) ·
[Cargo environment variables](https://doc.rust-lang.org/cargo/reference/environment-variables.html)

## C ABI verification tool

The C ABI header is the committed `crates/rdf-capi/include/purrdf.h`. The bundle
binary generates the header from `crates/rdf-capi/src` and the workspace version
with its own reader of the Rust sources and compares the result byte for byte with
the committed file, using only the standard library.

## Vendored generated projections (`generated/queries/`)

Fifty-three `.rq` projections carry the banner `GENERATED by ⟨tool⟩ regenerate
(mappings) from mapping-dsl/ — DO NOT EDIT`. They are not all the same kind of
file, and the difference matters to anyone editing one:

* **Eight are emitted HERE.** The seven `standpoint-*.rq` come from
  `purrdf-slice`'s `standpoint_emit`, and `observation-claim-view.rq` from
  `claim_view`. Their banner names the sister project only because the brand
  token is a function of the namespace the emitter is given. Change these at the
  emitter and regenerate; `every_standpoint_file_matches_committed` fails
  otherwise.
* **The other forty-five are vendored.** Their generator (`mapping-dsl/`) is not
  in this repository, so there is nothing here to regenerate them from. A change
  to one is a change to a copy.

`web-annotation.rq` is a vendored file whose committed copy has been edited
here: its loss-note prose carried an issue-tracker token, which
`scripts/check-issue-refs.py` refuses in published text. The edit is deliberate
— shipping the token is the thing the gate exists to prevent — but it is a local
divergence from the generator, and the next upstream regeneration will restore
the token and fail the gate unless the upstream generator is corrected.

## Flat GTS vectors (`vectors/*.gts`)

The top level of `vectors/` holds 39 GTS conformance vectors, each a `.gts`
file with its `.expected.json`. Thirty-four of them (68 files) are byte-identical
to the files of the sister repository `gmeow-gts` at revision
`cd123c2dd357eca85fb4236a6067a7ad5b0a9a3b`. The flat root `vectors` in
`scripts/conformance-frozen/roots.toml` freezes exactly those 68 files, with its
receipt in `scripts/conformance-frozen/vectors-flat.sha256`; the guard refuses a
changed, missing or unregistered file among them. The upstream corpus at that
revision holds more vectors than are carried here.

Five carried vectors are generated by this project's maintainer binaries and
are not frozen, so regenerating one needs no re-vendor: `25b-streamable-compacted`
(the current writer compacts `25-streamable-source`, so the pack carries the
provenance the writer now records; the upstream file of that name predates it)
and `30-dict-rawcontent`, `31-dict-trained`, `32-dict-rsyncable` and
`33-multi-dict` (no upstream counterpart). The registry names them, and
tests check each against a fresh regeneration: `streamable_vectors.rs`
(`frozen_vector_is_byte_identical_to_a_fresh_regeneration`) for the `25b` pack,
and `dict_vectors.rs` for `30`
(`rawcontent_vector_is_byte_identical_to_a_fresh_regeneration`), `32`
(`rsyncable_vector_is_byte_identical_to_a_fresh_regeneration`) and `33`
(`multi_dict_vector_is_byte_identical_to_a_fresh_regeneration`). Vector `31`
trains a dictionary with floating-point arithmetic, so its bytes are not
platform-stable and `trained_vector_folds_identically_to_a_fresh_regeneration`
checks its fold instead. `every_dictionary_vector_expected_json_matches_its_frozen_fold`
checks the four dictionary expectations, and `gts_corpus_expected_fold.rs`
(`every_frozen_vector_matches_its_committed_expected_fold`) checks every
expectation of the 39 vectors, `25b` included.

The carried `12-conflicting-reifier.expected.json` is the upstream file: the
fold retains every `reifies` row bound to the reifier id and reports no
`ConflictingReifier`, as the specification requires. The four `manifest*.json`
files at the top of `vectors/` are not frozen, because the flat root registers
only `.gts` and `.expected.json` files. Three differ from the upstream files:

- `manifest.json` lists 73 vectors where the upstream file lists 158, and
  `manifest.core.json` lists 27 where the upstream file lists 44. Every carried
  entry equals its upstream entry except vector 12 and, in `manifest.json`,
  vector `25b`. The carried entry for vector 12 is `negative` with the
  diagnostic `ConflictingReifier` and lacks the `writer-determinism` subset and
  the `writer` tier; the upstream entry is not negative, has no diagnostic, and
  lists both. The carried entry for `25b` names the head of the pack this
  project regenerated.
- `manifest.profiles.json` lists the same 16 vectors as the upstream file and
  differs in one entry: the `expected_head` and `segment_heads` of `25b`.
- `manifest.transforms.json` is byte-identical to the upstream file. It is not
  registered because the flat root's suffixes name the vector files only, and a
  receipt over one of the four manifests would suggest the other three are held
  to upstream bytes.

A later resync is a re-vendor at a named upstream revision followed by
`--update`.

## Signed-frame vectors (`vectors/signed/`)

`vectors/signed/` holds the signed-frame corpus of the sister repository
`gmeow-gts`, vendored at revision `cd123c2dd357eca85fb4236a6067a7ad5b0a9a3b`
(`vectors/signed/`). It has 69 vectors, each byte-identical to the file at
that revision. The root is byte-frozen by `scripts/check-corpus-frozen.py`
with its receipt in `scripts/conformance-frozen/vectors-signed.sha256`; a later
resync is a re-vendor at a named upstream revision followed by `--update`.

Each vector gives the GTS bytes, the signing key and `kid`, and the status the
format owner expects with and without that key. The corpus is evidence of the
format owner's expectations, not an endorsement of each one: the engine follows
RFC 9052 where a vector departs from it, and `crates/gts/tests/signed_corpus.rs`
lists each such difference with its reason and fails when a listed vector starts
to agree or an unlisted one disagrees. The 68 `sigalg-*` vectors state a
protected-header grammar that version 1 of the GTS specification does not
contain; they are outside the conformance statement. `basic.json` agrees.

The three files in `crates/gts/tests/fixtures/v2/roll-set/` are sealed units written by
the Sparrow consumer's segment writer, supplied as byte copies that are never regenerated.
Each unit carries one page per flush, stated as RDF lines under the consumer's own vocabulary
for receipt bounds, optional event bounds and record count. The catalogue tests
use the page data from the two writer samples to construct new registry 3
members. The original files do not qualify as current sealed units.

| File | SHA-256 | Content |
|---|---|---|
| `segment-event-writer.gts` | `50d81d93a56b2ad220729e9ad39a2fb1c0dddee8187e8f0a6b3b0a44ca851ce2` | 1,842 bytes: two pages, four records, receipt bounds 7 to 9 ms, event bounds 5 to 9 ms |
| `segment-writer.gts` | `2ca480ab3ab23143223c373463a9234008fc27b6f634179e7f466625cad77696` | The same writer without source times: five records, receipt bounds only |
| `segment-canonical.gts` | `e279fbfc573237a39338c1f875f2de833498040b62e0f8422f892d88e006b69f` | The live-segment records compacted to canonical form with a closing index |

## External embedding corpus (`glove-25-angular`)

Vector-retrieval measurement on independent data uses the ANN-Benchmarks
dataset `glove-25-angular`. It is fetched on demand to a path outside the
repository and is never committed; only its pins are recorded here.

| Field | Value |
|---|---|
| Source | `http://ann-benchmarks.com/glove-25-angular.hdf5`, 127,359,688 bytes |
| Producer | ANN-Benchmarks, revision `2e081ad32c1eccab72dcb739ad886c310b90f715` (`ann_benchmarks/datasets.py`, function `glove`); the host object has ETag `"01faaa6b417718d616658a8c867c54ae-16"` and Last-Modified 2024-12-09 01:22:30 GMT |
| Embeddings | GloVe Twitter 27B, 25 dimensions (`glove.twitter.27B.zip`, member `glove.twitter.27B.25d.txt`), Stanford NLP |
| Licence | Embeddings: Public Domain Dedication and License v1.0 (`http://www.opendatacommons.org/licenses/pddl/1.0/`), as stated for the pre-trained word vectors on the GloVe project page. Producer code: MIT |
| Metric | angular (cosine distance); the stored vectors are the raw GloVe values, not unit-normalized |
| Precision | `float32` rows, 25 columns |
| Split | `train` 1,183,514 rows; `test` 10,000 held-out queries, disjoint from `train` and in the same embedding space |
| Ground truth | `neighbors` (10,000 x 100, `int32` row indexes into `train`) and `distances` (10,000 x 100, `float32`) computed by the producer by exhaustive search, independently of this repository |
| Row identifiers | the zero-based row index into `train`; the dataset carries no tokens |
| Fetched | 2026-12-17T19:06:02Z |

Digests (SHA-256):

| Object | Digest |
|---|---|
| whole HDF5 file | `51004cb0ae962159f0db507a51fec2b395de14b166f55976c89f16bd2f8b6391` |
| `train` (little-endian raw) | `5879d463108e602b81f2fb431db209d4f6500d55103d8aac063a20978d2ab634` |
| `test` (little-endian raw) | `35099372ca1f558233bda0f455996b0d8e7988215068fc5f4584ffd49082a08d` |
| `neighbors` (little-endian raw) | `bf8f64eaa52fd9510d24fe760c0f9b45e0d6ebea742df956f2b9884600815ba2` |
| `distances` (little-endian raw) | `2b4a1e04c1e99ab73d5695acbc5a0f3965a1fd018025951a99d334a57281039f` |

The raw digests are of the bytes `h5dump -b LE -d /<name> -o <file>` writes.
The same digests are committed as `crates/bench/pins/glove-25-angular.json`, the
file the `vector-lane` command reads and enforces; a fetched file or extracted
array that differs from it is refused.
The licence statement was read from an archived copy of the GloVe project page
and the producer repository's licence; only the technical question was sent to
those hosts.

## Rete interchange

The rete export and its qualification (`crates/rdf/src/rete_export.rs`,
`crates/rdf/tests/rete_qualification.rs`, `docs/RETE_INTERCHANGE.md`) follow
the public specification and command documentation of `caviri/rete` at tag
`v0.8.1` (`docs/SPEC.md`, `docs/cli.md`, `docs/hosting.md`) and the behaviour
of the `rete` command built unmodified from that commit. No upstream source
was copied. The export writes the RDF 1.2 N-Triples and N-Quads term syntax
through `purrdf_lex::term_syntax`.

## Independent engines for the community corpus

The community corpus is run through Apache Jena and pySHACL as separate
processes, fetched by digest into an ignored arena and never vendored. The
acquisition refuses an artifact whose SHA-256 differs from the one recorded in
`corpora/community/engines/pins.json` and verifies the Jena archive signature
against the pinned signer.

| Artifact | Licence | SHA-256 |
|---|---|---|
| Apache Jena 6.2.0 binary archive | Apache-2.0 | `14c12ef4aa2f0078a473be4b10b015e0e0b85e767d6867e8581679de8fec3f6e` |
| Eclipse Temurin JDK 21.0.12+8, linux x64 | GPL-2.0-only with Classpath-exception-2.0 | `e4446ff06a276155697597cc0f1b15da004ff083f4964a35271ecee567177370` |
| pySHACL 0.40.1, RDFLib 7.6.0 and OWL-RL 7.6.2 hash lock | Apache-2.0, BSD-3-Clause, W3C Software Notice and License | `640d0f88d19e46c6c272af87ce22904bdc0105913b71c7ec119e8d950c6446c9` |

The pin file records the Jena signature, the Apache release keys and the digest of
the hash lock. The lock file records the SHA-256 of each of its wheels. The
specification clauses behind each triage entry are the SHACL Recommendation and the
SPARQL 1.1 Query Language Recommendation.
[Apache Jena 6.2.0 distribution](https://archive.apache.org/dist/jena/binaries/apache-jena-6.2.0.tar.gz) ·
[Apache Jena release keys](https://downloads.apache.org/jena/KEYS) ·
[Temurin 21.0.12+8 release](https://github.com/adoptium/temurin21-binaries/releases/tag/jdk-21.0.12%2B8) ·
[pySHACL](https://pypi.org/project/pyshacl/0.40.1/) ·
[RDFLib](https://pypi.org/project/rdflib/7.6.0/) ·
[OWL-RL](https://pypi.org/project/owlrl/7.6.2/)
