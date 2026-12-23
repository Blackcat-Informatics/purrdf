<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 -->

# `purrdf-rdfc12` — RDF 1.2 Canonicalization Profile

English | [简体中文](RDF12-CANON-PROFILE.zh-Hans.md)

**Profile identifier:** `purrdf-rdfc12` &nbsp;·&nbsp; **Profile version:** 3

**Standing in 5.0.** The default canonical output of PurRDF is no longer this
profile: it is the canonical line sequence of the nested-refinement labelling
(see the [5.0 migration guide](MIGRATION-5.0.md)). This profile stays callable,
under `purrdf_core::rdfc12`, as the read-side recompute of every digest recorded
before 5.0, with the identifier and version below, and every recorded digest
recomputes unchanged. The readers that recompute it are the PACK version 1
`rdfc_digest`, `rdfc10-sha256` compaction certificates, PURREMB version 1 source
digests and the embedded `stream:contentRefoldDigest`.

This profile writes U+FFFE and U+FFFF in a literal raw. The canonical form of RDF
1.2 N-Quads (section 3) writes them as `UCHAR`, since neither matches the XML 1.1
`Char` production, and the 5.0 canonical document follows it. This profile does
not, because the digests it recorded were taken over the raw bytes and
recomputing them is what it is kept for. It writes DEL and the C1 controls in an
IRI escaped as `\u007F` through `\u009F`, where the canonical form writes them
raw, for the same reason. The version stays 3: every dataset, including one a
caller's own `DatasetView` supplies with such an IRI, canonicalizes to the bytes
version 3 produced, so every recorded digest recomputes.

Both values are readable from the library rather than only from this document —
`purrdf_core::rdfc12::CANON_PROFILE_ID` and `purrdf_core::rdfc12::CANON_PROFILE_VERSION` — so a
consumer can assert that the build it linked is the profile it pinned.

## Canonical attestations

Use `canonical_rdfc10` for standard canonical N-Quads. Its RDF 1.1 domain
excludes directional literals, triple terms, reifiers, annotations and
explicit empty named graphs. It treats datatype lexical forms as opaque.
The canonical writer escapes U+FFFE and U+FFFF in literals for first-degree
hashes and for the final bytes. The [source profile](../crates/rdf/README.md#restricting-source-syntax-for-attestations)
is a separate admission decision.

Issue a `CanonicalAttestation` with the chosen `AttestationAlgorithm` and
caller-owned `CanonicalizationControl`. Persist the algorithm name, algorithm
version, presentation and version, blank-node hash, document digest algorithm
and exact digest. RDFC-1.0 uses version 1 and canonical N-Quads version 1.
The extended profile uses its own version and either the overlay or flat
assertion presentation. Both text algorithms take SHA-256 or SHA-384 for
labelling and SHA-256 or BLAKE3-256 for the final bytes. Nested refinement
uses its fixed BLAKE3-256 domain over the complete canonical line sequence.

`verify` recomputes the recorded algorithm and returns false for a different
digest. Unknown versions, domain errors, work limits, cancellation and
storage failures return typed errors without a comparison verdict.

## Abstract

This profile specifies the canonical byte form PurRDF produces for an RDF 1.2
dataset. It takes W3C RDF Dataset Canonicalization (RDFC-1.0) as its base and
extends it to cover the three RDF 1.2 constructs RDFC-1.0 does not address:
reifiers, annotations, and triple terms. It also specifies a **reserved
vocabulary** and the **refusal** of any input that carries it other than in the two
shapes the profile's own output is written in — which is what makes the canonical
bytes both safe to mint an identity from and re-derivable from that identity
(§3.1).

## 1. Status: this is NOT RDFC-1.0

A digest taken over this profile's output **must never be labelled "RDFC-1.0"**.

The profile differs from RDFC-1.0 in two directions, and both matter:

* **It accepts less.** RDFC-1.0 canonicalizes any well-formed dataset. This profile
  refuses datasets carrying the reserved vocabulary of §4 (§5).
* **It produces different bytes.** A dataset carrying reifiers or annotations
  canonicalizes here to bytes an RDFC-1.0 implementation would not produce, because
  RDFC-1.0 has no notion of those constructs to emit (§3).

The vendored W3C `rdf-canon` suite checks the retained profile against
the standard examples. The strict entry point has a separate pinned
W3C digest and first-degree ordering checks. Even on RDF 1.1 inputs,
version 3 retains its own escaping and composite literal conventions.
Reproduce the recorded profile when checking a digest.

## 2. Base algorithm

RDFC-1.0 in full, including *Hash First Degree Quads* (§4.6), initial canonical
assignment (§4.4), and *Hash N-Degree Quads* (§4.8) with *Hash Related Blank Node*
(§4.7) and permutation backtracking. Blank nodes receive canonical labels
`c14n0`, `c14n1`, … Output is the set of statement lines, each `\n`-terminated,
**sorted bytewise ascending and deduplicated**.

The hash is SHA-256 by default; SHA-384 is selectable
(`purrdf_core::CanonHash::Sha384`) and corresponds to RDFC-1.0 §3. **The hash
algorithm is part of the identity**: bytes produced under SHA-384 are not
comparable to bytes produced under SHA-256, and a consumer pinning this profile
must pin the algorithm alongside it.

RDFC-1.0 canonicalizes **blank node labels only**. Literal lexical forms,
datatype IRIs, language tags and base directions are emitted verbatim and are
never normalized: `"0.70"` ≠ `"0.7"`, `@en--ltr` ≠ `@en--rtl`, and no Unicode
normalization is applied to any lexical form. Two datasets differing only in a
lexical form are different datasets under this profile.

## 3. The RDF 1.2 overlay

Every statement is normalized into a quad shape before hashing and before
serialization. Genuine quads lower to themselves. The two overlays lower as
follows, where `⟨…⟩` denotes an IRI written in N-Triples form:

| Construct | Canonical row |
|---|---|
| Reifier `(r, t)` in the default graph | `r ⟨urn:purrdf:rdfc:reifies⟩ t .` |
| Reifier `(r, t)` in named graph `g` | `r ⟨urn:purrdf:rdfc:reifies⟩ t g .` |
| Annotation `(r, p, o)` in the default graph | `r p o ⟨urn:purrdf:rdfc:annotation⟩ .` |
| Annotation `(r, p, o)` in named graph `g` | `r p o ⟨urn:purrdf:rdfc:annotation⟩ g .` |

`t` is the triple term itself, written in RDF 1.2 form (`<<( s p o )>>`). Triple
terms nest, and a triple term in any position is written out in full rather than
being replaced by a stand-in.

Because the overlay rows are disjoint from genuine quads, **reifier count and
annotation presence stay observable in the canonical form**. Two datasets
differing only in the number of reifiers, or only in the presence of an
annotation, canonicalize to different bytes. That is the lossless-identity
property the overlay exists to deliver, and it is the property §5's refusal rule
protects.

### 3.1 Idempotence: canonicalizing the canonical document returns it unchanged

The canonical output is a document, and a document is an input like any other.
Parse this profile's output and canonicalize it again, and the result is
**byte-identical** to what was parsed:

```
canon(parse(canon(D))) == canon(D)
```

— for every `D` whose canonical form is re-parseable at all, which is every `D`
carrying no named-graph annotation (the one emission shape no quad can carry; see
below, and note that the graph-scoped entry point has no such shape and is
idempotent without qualification).

That holds because the statement layer survives the round trip. Re-parsing the
output brings the overlay rows of §3 back as plain quads bearing the sentinels —
which is precisely what the lowering wrote — and a quad **in exactly the shape the
lowering emits** is FOLDED back into the statement layer rather than refused:

| Re-parsed quad | Read back as |
|---|---|
| `r ⟨urn:purrdf:rdfc:reifies⟩ t .` / `… g .`, `r` an IRI or blank node, `t` a triple term | the reifier binding `(r, t)` (in `g`) |
| `r p o ⟨urn:purrdf:rdfc:annotation⟩ .`, `r` an IRI or blank node, `p` an IRI | the default-graph annotation `(r, p, o)` |

Nothing else moves. A sentinel predicate over a non-triple object, a sentinel in
subject, object or datatype position, the annotation sentinel anywhere but a lone
graph slot, and every other IRI in the reserved namespace are refused exactly as
§5 states.

**Why this is not a hole in §5.** The refusal rule exists because two datasets with
different content must never share canonical bytes. A quad in exactly the shape the
lowering emits does not merely *resemble* a reifier or annotation row — it **is**
that row, written down; the two carry identical content, so giving them one digest
is the lossless overlay working as specified rather than a collision. The fold is
shape-exact in both directions and therefore injective on content: each folded quad
denotes exactly one statement-layer row, each row is spelled by exactly one quad
shape, and a dataset carrying a row both ways carries it once. The slots the fold
does not consume are still swept, so no reserved IRI can be smuggled past the
admissibility check inside a triple term or an annotation predicate, and every
other use of the reserved namespace refuses exactly as before.

#### One shape is not re-parseable, and it is the emitter's doing

The **named-graph annotation** row emits **five** tokens before the terminating
`.` — subject, predicate, object, the annotation sentinel, and the graph term.
That is deliberately not valid N-Quads: a genuine quad never carries two graph
tokens, so the shape cannot collide with one, which is exactly what keeps a
named-graph annotation lossless. No quad can carry that line, so none is folded;
the identity above holds for every dataset whose canonical form contains no
named-graph annotation.

The **graph-scoped** entry point (`purrdf_core::try_canonicalize_graph_view`)
erases the graph slot, so its output is always quad-shaped and
**fully idempotent** — a consumer that needs the round trip unconditionally should
mint from a graph-scoped canonicalization.

A consumer that only compares or digests is unaffected either way: the output
remains **a canonical byte string**, and comparing or hashing it never requires
parsing it. Idempotence is a property such a consumer may now rely on — the bytes
an identity was minted from re-derive that identity — not an obligation it has to
discharge. The RDF 1.1 examples in the W3C suite have standard canonical
N-Quads output. Version 3 writes U+FFFE and U+FFFF raw in literals, so
those lexical forms require the strict entry point for standard escaping.

### 3.2 Blank nodes across the overlay

Blank nodes are labelled over the **whole dataset including the overlay rows**,
not over the genuine quads alone. A blank node appearing only as a reifier, only
inside a triple term, or only as an annotation's graph still participates in
canonical labelling and still contributes its incidence to the n-degree search.

This is what makes the overlay hold under isomorphism: two datasets that differ
only by a renaming of blank nodes canonicalize identically **even when the
renamed blank appears only inside a quoted triple term**, and two datasets whose
blank wiring genuinely differs canonicalize differently.

### 3.3 The flat assertion presentation

Every admitted RDF 1.2 statement layer has, in addition to the §3 rendering above, a
second SPELLING: the **flat assertion presentation**, exported as
`purrdf_core::rdfc12::CANON_PRESENTATION_FLAT_ASSERTION_ID` /
`purrdf_core::rdfc12::CANON_PRESENTATION_FLAT_ASSERTION_VERSION` and reached through
`purrdf_core::try_canonicalize_flat_view` and its `_flat_` siblings
(`try_canonicalize_flat_graph_view`, `check_admissible_flat_view`,
`try_flat_digest_view`, `try_flat_blake3_view`). The rendering of §3 is itself a named presentation too,
exported as `purrdf_core::rdfc12::CANON_PRESENTATION_OVERLAY_ID` /
`purrdf_core::rdfc12::CANON_PRESENTATION_OVERLAY_VERSION`, and every entry point named
WITHOUT a `flat` infix (`try_canonicalize`, `try_canonicalize_view`,
`try_canonicalize_graph_view`, …) pins it.

The two presentations answer the same question — "what canonical bytes does this
ADMITTED RDF 1.2 statement layer produce" — with two different spellings of the
SAME admitted content. Presentation is orthogonal to admissibility: §4's reserved
vocabulary and §5's refusal rule are unchanged by which presentation a caller
selects. Only what is EMITTED for an already-admitted reifier or annotation row
differs.

| Construct | Flat canonical row |
|---|---|
| Genuine quad | unchanged |
| Reifier `(r, t)` in the default graph | `r rdf:reifies t .` |
| Reifier `(r, t)` in named graph `g` | `r rdf:reifies t g .` |
| Annotation `(r, p, o)` in the default graph | `r p o .` |
| Annotation `(r, p, o)` in named graph `g` | `r p o g .` |
| Base quad spelling a reifier (§3.1's fold shape) `r ⟨urn:purrdf:rdfc:reifies⟩ t [g] .` | `r rdf:reifies t [g] .` — the SAME row a native reifier `(r, t)` [in `g`] lowers to |
| Base quad spelling an annotation (§3.1's fold shape, sentinel as the quad's own GRAPH) `r p o ⟨urn:purrdf:rdfc:annotation⟩ .` | `r p o .` — the SAME row a native annotation `(r, p, o)` lowers to |

`rdf:reifies` here is the RDF 1.2 vocabulary's OWN reification predicate
(`http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies`), not a PurRDF sentinel — the
flat presentation never emits a `urn:purrdf:rdfc:` IRI, and **no reserved
namespace IRI ever participates in a flat canonical document**. A reifier row is
written in the graph it was DECLARED in; an annotation row is written in its OWN
graph slot, independently of the reifier it annotates (§3.2). A row whose exact
`(s, p, o, g)` already exists as a genuine base quad is emitted **exactly once**:
the flat presentation deduplicates at the row level, so a dataset asserting a
reifier binding both as a declared reifier and as the literal `rdf:reifies` quad
it denotes canonicalizes identically to one asserting it only one of those two
ways — doubly-spelled rows are never counted twice.

**The last two table rows are the same §3.1 fold, applied under this
presentation.** The input class they cover is an overlay §3-presentation canonical
document — or any other input — carrying a base quad in exactly §3.1's fold shape,
most notably an **overlay canonical document re-ingested through a loader that does
not itself recognize the overlay's sentinel spelling at parse time** (a plain
N-Quads/Turtle parser, for instance, which has no reason to know about
`urn:purrdf:rdfc:`): such a loader hands the quad straight through as an ordinary
base quad bearing the sentinel, and it is THIS canonicalizer's own admission sweep —
not the loader — that recognizes and folds it, under either presentation. §3.1
already established that this quad denotes exactly the reifier or annotation row it
spells rather than a different structure that happens to resemble one; the flat
presentation lowers that same row exactly as it lowers a NATIVELY-held one, so the
two spellings of one row are never assigned two different flat identities, and the
row-level dedup above extends across all three ways a row can appear (a native
side-table entry, a sentinel-spelled base quad, and a real-predicate base quad, in
any combination): it is still emitted exactly once. This is what makes "no reserved
namespace IRI ever participates in a flat canonical document" (above) a true
statement about EVERY admitted input, including one that itself carries the
sentinel spelling, rather than only about inputs that never exercise the fold.

**The flat presentation is a second canonicalization-oracle spelling of the RDF 1.2
statement layer, never an RDF 1.1 fallback mode.** Choosing it does not drop to
plain-triples semantics: every statement-layer row §3 canonicalizes is present in
the flat document as the ordinary quad it asserts, and the same §4/§5
admissibility, the same §6 bound, and the same blank-labelling rule of §3.2 all
still apply. The two presentations do, however, make deliberately different
distinguishability promises. The flat presentation identifies the **assertion
projection**: its row-level dedup law (above) means a row asserted both as a
declared reifier/annotation and as its own base quad, or spelled through the fold
shape, produces the same bytes as the row asserted once — so a declared reifier
and a plain `rdf:reifies` base quad, which the overlay keeps distinct (sentinel
row vs. ordinary predicate), are indistinguishable in flat bytes. §3's
unconditional lossless-identity property is an **overlay** guarantee: a consumer
that must observe statement-layer structure unconditionally — reifier counts,
which spelling asserted a row — pins the overlay presentation; a consumer that
wants the RDF 1.2 assertion set an independent RDFC-1.0 implementation could
reproduce pins the flat presentation.

`Canonicalized::labels` carries the same caveat under either presentation: labels
are isomorphism-invariant only **up to automorphism**. Where a graph carries a
nontrivial automorphism, the n-degree search's tie-break among otherwise-equivalent
candidates is enumeration-order-dependent, so two isomorphic-but-not-identical
inputs may assign automorphic blanks different — but structurally equivalent —
labels. `Canonicalized::nquads` itself remains fully isomorphism-invariant under
either presentation: two isomorphic views produce byte-equal canonical documents.

## 4. Reserved vocabulary

The IRI namespace

```
urn:purrdf:rdfc:
```

is **reserved by this profile**, and is exported as
`purrdf_core::RESERVED_NAMESPACE`. This version lowers into exactly two names
within it — `urn:purrdf:rdfc:reifies` and `urn:purrdf:rdfc:annotation` — but the
reservation covers **the whole namespace**, not those two names.

The reservation governs every use of the namespace. It disposes of a use in one of
exactly two ways, and there is no third:

| Use of the reserved namespace | Disposition |
|---|---|
| `r ⟨urn:purrdf:rdfc:reifies⟩ t .` / `… g .`, `r` an IRI or blank node, `t` a triple term | **folded** — admitted as the reifier row it denotes (§3.1) |
| `r p o ⟨urn:purrdf:rdfc:annotation⟩ .`, `r` an IRI or blank node, `p` an IRI | **folded** — admitted as the annotation row it denotes (§3.1) |
| every other occurrence, in every position, at every depth | **refused** (§5) |

The two folded rows are the two shapes §3 lowers *into*, written out exactly. They
are not an exception to the reservation; they are the reservation read in the
direction that makes the profile's own output admissible (§3.1, §5.1).

The reservation is stated over the namespace on purpose. An enumeration would have
to be re-audited every time the overlay grows a row, and a rule whose soundness
depends on an audit nobody schedules is not a rule. A namespace reservation is a
single sentence that can be checked against the entire implementation, and it costs
nothing to hold: PurRDF publishes no vocabulary, mints no ontology terms, and
nothing legitimate lives under this prefix.

## 5. Refusal rule (normative)

> A dataset in which **any term, in any position, is an IRI beginning with
> `urn:purrdf:rdfc:`** is INADMISSIBLE and MUST be refused — **except** where that
> IRI occurs in one of the two quad shapes of §3.1, which are read back as the
> statement-layer rows they denote before the sweep runs. An inadmissible dataset
> MUST NOT be canonicalized, and no digest may be minted from it.

The exception is exact and it is exhaustive: it is the two shapes §3 lowers into,
listed in §3.1's table, and no other. A sentinel predicate over a non-triple
object, a sentinel in subject, object or datatype position, the annotation sentinel
anywhere but a lone graph slot, and every other name in the namespace are refused.
Folding is applied to the quad as a whole, never to a term in isolation, and the
slots the fold does not consume are swept like any others — a reserved IRI nested
inside a folded row's triple term, or standing as a folded annotation's predicate,
is still a refusal.

"Any position" means all of: subject, predicate, object and graph; **nested inside
a triple term** at any depth; and **a literal's datatype IRI**. The datatype slot
is swept even though the overlay never lowers a sentinel into one — a rule with a
carve-out for whichever position happens to be harmless today is a rule a consumer
cannot audit.

### 5.1 Why refusal, and why it is necessary

The overlay's losslessness rests on the sentinel rows being disjoint from genuine
quads. Nothing in IRI syntax delivers that disjointness: `urn:purrdf:rdfc:reifies`
is a perfectly legal IRI that a dataset may assert as an ordinary predicate.

The property being defended is exact: **two datasets with different content must
never share canonical bytes.** Identical canonical bytes ⇒ identical digest, and
for an append-only, content-addressed authority store a digest shared by two
different contents is an identity-forgery primitive — whoever controls input bytes
can mint a claim or view whose identity collides with a structurally different one.
A truth-tier substrate must make that impossible by construction, not by
convention.

That property decides both dispositions of §4's table, and it is why they are not
in tension:

* **Same content ⇒ one digest.** A quad in exactly the shape the lowering emits
  does not resemble a reifier or annotation row; it **is** that row, written down.
  A dataset carrying it and a dataset carrying the genuine structure differ in
  spelling, not in content, so canonicalizing them to one value is the lossless
  overlay working as specified. Because the fold is shape-exact in both directions
  it is injective on content — it can merge a row with its own spelling and with
  nothing else — and that is what §3.1's idempotence rests on.
* **Different content ⇒ refusal.** Every other occurrence of the namespace carries
  content the overlay has no row for. Admitting it would place uninterpreted
  reserved names into the canonical byte space, where a future overlay row could
  collide with data already admitted and digested under an earlier version —
  the collision arriving years after the bytes did. §4 therefore reserves the
  whole namespace and §5 refuses every unfolded use of it, so a name the profile
  has not minted can never be sitting in a consumer's store waiting for it.

Refusal is specified rather than injective escaping. Both close the hole, but they
differ in what a consumer has to audit: refusal makes the property a **total rule
over the input**, checkable by reading one predicate, whereas escaping makes it a
**proof about a function** — that the escape is injective, that it composes with
nesting, that it survives the next overlay row. The simpler obligation is the one
that stays true.

### 5.2 Typed outcome

Refusal surfaces as a typed value, never as a message to be parsed:

| Rust | Meaning |
|---|---|
| `CanonError::ReservedVocabulary(ReservedVocabulary)` | §5 violated; carries `iri` and `position` |
| `CanonError::BudgetExceeded(BudgetExceeded)` | §6 bound reached; carries `blank_count` |
| `CanonError::SourceInconsistent` | the source spelled a term with a different length when it was read again while the document was built |

The two are separate variants because they oblige a holder differently. A
budget-exceeded dataset is well-formed and merely uncanonicalizable within bounds;
a reserved-vocabulary dataset is one whose acceptance would have been an identity
collision. A consumer auditing a rejection must be able to tell them apart without
reading English.

A source view must spell a term identically every time a run reads it. The
document is built from each distinct term's text read more than once, and a
read that returns a different length is refused as `SourceInconsistent` instead
of producing bytes. A change that keeps the length cannot be detected without
holding every text, so stability of a source within a run remains an obligation
of the view's implementor; the bytes of such a source are undefined.

The lines of the document are never held as text while it is built. Each
distinct term's spelling is ranked once and a line is sorted as its sequence of
ranks; the argument that this is the bytewise order of the lines is stated in
the canonical order module (`crates/rdf-core/src/ir/canon/order.rs`). Ranking
first sorts by a head key, the first 32 bytes of a spelling padded with zero
bytes, and then orders each run of equal keys by the full spelling. This yields
the full order because the key is monotone: if spelling `a` is bytewise below
`b`, then `key(a) <= key(b)`. If `a` and `b` first differ within their first
32 bytes, both keys hold that byte and agree before it, so `key(a) < key(b)`;
otherwise they first differ after their first 32 bytes, or `a` is a proper
prefix of `b`, and the keys agree on the bytes of `a` while each zero of its
padding is at most the byte of `b` in the same place, so `key(a) <= key(b)`.

`purrdf_core::check_admissible` applies the §5 predicate alone, so a store may
screen at **admission** rather than only at the moment identity is minted.

### 5.3 The reported violation is deterministic

When a dataset violates §5 more than once, the violation NAMED is the least
`(position, iri)` pair under the ordering
`Subject < Predicate < Object < Graph`, ties broken by bytewise IRI comparison.

Refusal itself was always total. This makes the **diagnostic** total too: naming
the first violation encountered would mean statement order, statement order is
interning order, and two backends holding the same dataset need not agree on it.
Two conforming implementations must reject the same datasets *and* name the same
violation.

### 5.4 Precedence

The §3.1 fold runs **before** the §5 sweep, and the sweep runs **before** any
hashing. Folding first is what makes the two total rules compose: a folded quad is
gone from the quad layer by the time the sweep looks, and everything the fold did
not consume — including every remaining slot of a folded row — is swept. A dataset
that is both inadmissible and pathologically symmetric is refused under §5, not
§6 — refused for the reason that makes it dangerous, and without spending the §6
budget to discover it.

## 6. Search policy and execution evidence (normative)

Every search-performing entry point requires a caller-owned
`CanonicalizationControl`. Its `SearchPolicy` is either `Finite(u64)` or
`Unlimited`; there is no implicit finite ceiling or default policy. The historical
`RDFC_V2_CORPUS_POLICY` value is available only as an explicitly selected finite value,
including when checking the frozen corpus.

RDFC charging law version 1 charges one event on entering an n-degree frame and
one for every permutation attempt, including a subsequently pruned permutation.
The stop signal is checked before admitting an event. A finite limit admits at
most that many events; refusing the next event adds no charge. Unlimited search
removes the logical ceiling, while exact counter representability and the
caller's optional latching `StopSignal` still apply. Counter overflow refuses
rather than wrapping or saturating.

Each canonicalization run starts a fresh ceiling. Composite operations retain
constituent receipts in order and have no aggregate ceiling. Cache
hits perform no canonicalization and add no run. Structural comparison shortcuts
record a completed output with zero search work. The caller owns the control and
may choose to discard its evidence. A composite boundary snapshots only the
receipt range belonging to its own operation.

Canonicalization obtains storage for the receipt and its exact graph name, if
selected, before starting source work. Storage refusal at that boundary leaves
earlier receipts and observations unchanged. Complete-state identity obtains
receipt storage after releasing the scoped source workspace. Storage refusal
preserves any original operation error and publishes no successful identity.

A finalized `SearchReceipt` states the algorithm/profile version, label hash,
presentation, exact selection, output operation/digest algorithm, effective
policy, charging-law version, charged event counts, final phase, completion and
any observed control refusal. Charged events may be interrupted after admission;
they are not claimed completed. A bool stop signal does not reveal whether its
host observed cancellation or a deadline. A source checkpoint failure retains
precedence over an inner search or stop refusal without erasing observed work.

`CanonError::BudgetExceeded` carries the actual finite limit, charged work and
input blank count. Exhaustion says that this run reached its caller's chosen
ceiling; it does not classify the graph as adversarial or impossible to
canonicalize. A refused or stopped run publishes no partial identity.

Successful canonical bytes and their content digests do not incorporate policy
or observed work. Execution configuration is separate evidence. Unlimited search
bounds no search work; physical memory is bounded only by the admission
options described below.

An RDFC run always admits its component footprints, collected blank list,
first-degree line structures and digests, hash-group ordering, root-sort
records and memo storage on the search scratch account. A document run charges
its ordered line structures to scratch and the document, labels and result
header to the owned account. Four independent options extend admission to the
remaining search storage; each can refuse at a tighter workspace limit than the
default, which keeps the original limit and lifetimes.

- `CanonicalizationControl::with_rdfc_issuer_admission` admits canonical and
  temporary issuers, including memo replay, on search scratch. On that path,
  the owned account admits retained label text before scratch releases its
  charge. Providers that share a ceiling between these accounts need headroom
  for both charges during the handoff, even though the label text is not
  copied.
- `CanonicalizationControl::with_rdfc_position_path_admission` admits position
  path text and deferred nested-term traversal entries. This scratch is
  released when each frame's related blanks have been collected.
- `CanonicalizationControl::with_rdfc_related_inventory_admission` admits
  related-hash keys and their occurrence lists. A list remains charged through
  its permutation group's last use, including while a child frame runs.
- `CanonicalizationControl::with_rdfc_search_state_admission` admits each
  frame's digest input, each permutation group's position vector, candidate and
  winning paths, recursion lists and winning suffix, the stack of suspended
  frames, and, for an RDFC run through a view (including preparing a state
  and reusing one), the receipt slot and exact graph name. A run is charged one
  receipt slot when the receipt list has spare capacity, and the list's growth
  when it is full, never the receipts it already holds. The receipt storage is
  reserved on the view's workspace before the run starts and returned before
  the receipt is final; a refusal of the reservation starts no run and records
  no receipt. Receipts the caller keeps afterwards are not charged. A group keeps one
  path and one recursion buffer for its permutations, so an attempt
  allocates nothing once the longest has been seen.
- `CanonicalizationControl::with_rdfc_search_admission` selects all four.
  A run under a bounded search account then either succeeds with all of its
  search storage charged or returns a typed storage refusal, and the account is
  back at its starting level after either outcome. The one search allocation
  outside the account is the boxed budget-refusal evidence, a fixed-size value
  that leaves with the error after the account is released.

Hashing a related blank, a predicate or a position path of any length builds no
joined text: the digest input is fed to the hash as it is spelled.

A failure the view latches is returned as the run's read error. A view whose
term resolution fails without latching anything breaks the `DatasetView`
contract, and the trait's `resolve_if_ready` panics on it; a view that reports
a latched failure once and then forgets it is refused as
`CanonError::SourceInconsistent`. The engine also refuses with that error a
datatype that is not an IRI, a predicate that is not an IRI when a related
blank's predicate is hashed, a blank it did not present during collection and a
composite literal that names a blank the search never issued, the last during
output. A predicate outside related-blank hashing is not checked, so that the
per-line path carries no extra test.

When the provider refuses the return of the receipt charge, a run that
otherwise succeeded fails with the provider's own refusal, and a run that had
already failed keeps its own error, for example `CanonError::Stopped`; either
way the receipt is recorded as not completed.
Receipt storage of composite operations and of the nested-refinement and
complete-state runs is fallible but not charged to the search account, and a
non-RDFC run charges no receipt.
A digest-only run (the SHA-256 and
BLAKE3 digest entries) hashes each line in final order and builds no document: it
charges the same scratch account and charges the owned account nothing beyond its
creation. A provider limit chosen from a document run therefore remains an upper
bound for the digest run over the same input.

### 6.1 Typed refusal through every entry point

| Entry point | On refusal |
|---|---|
| `try_canonicalize` / `try_canonicalize_with` | returns `Err(CanonError)` |
| `try_canonicalize_view` / `try_canonicalize_graph_view` | returns the original `Err(CanonError)`, including source-read failures |
| `try_graph_digest_view` | returns the original `Err(CanonError)` |

Every consumer minting identity from canonical bytes propagates these typed
refusals. A refused input publishes no identity. The former trusted/panicking
entry points are removed; callers use the fallible family directly.

## 7. Versioning

Reserved-vocabulary refusals retain their original source admission with their
immutable IRI and position. Borrow them through `iri()` and `position()`; cloning
shares the same payload and grant. If the source cannot provide owned admission,
refusal construction returns `CanonError::OwnedWorkspaceUnavailable`. Admission
and physical publication failures are typed errors. This lifetime guarantee does
not assert that canonicalization scratch or successful results are contained by
the refusal's grant. Canonical bytes, vocabulary selection and search charges
are unchanged.

`CANON_PROFILE_VERSION` is incremented by any change that could move a consumer's
minted identity:

* a change to the canonical bytes a given dataset produces,
* a change to the reserved vocabulary of §4,
* a change to the refusal rule of §5,
* a change to the admission or charging law of §6.

A change that **cannot** move output — a refactor, a faster search, a clearer
diagnostic message — does not increment it. That restraint is what makes the
number worth pinning: a version that changed on every release would tell a
consumer nothing.

## 8. Normative vector corpus

The corpus lives at `vectors/rdf12-canon/` and is **frozen**: every payload byte is
covered by a SHA-256 manifest checked on every build
(`scripts/check-corpus-frozen.py`), so a silently edited expectation fails rather
than passes.

Under explicitly selected `RDFC_V2_CORPUS_POLICY`, it carries both halves of this profile's contract — goldens that must canonicalize to exact
bytes, and poison cases that must be refused with an exact error discriminant,
including §5.3's named position. Two of its cases sit on the §3.1 boundary from the
admitted side: each writes out one of the two folded shapes as an ordinary quad and
pins the statement-layer row it canonicalizes to, so the fold is measured rather
than asserted, and it cannot silently widen or close. See
`vectors/rdf12-canon/README.md` for the case inventory and the file format.

The corpus has its own content-addressed identity, exported as
`purrdf_core::rdfc12::CANON_CORPUS_DIGEST` and asserted by the harness, so a consumer can
pin **(profile id, profile version, corpus digest)** and verify all three against
the artifact it actually linked.

## 9. What a consumer pins

A complete pin is the four coordinates `(profile, version, presentation, hash)`
plus the corpus digest and release that let a consumer verify all four against the
artifact it actually linked:

| Field | Source |
|---|---|
| profile id | `purrdf_core::rdfc12::CANON_PROFILE_ID` → `purrdf-rdfc12` |
| profile version | `purrdf_core::rdfc12::CANON_PROFILE_VERSION` → `3` |
| presentation | `purrdf_core::rdfc12::CANON_PRESENTATION_OVERLAY_ID` (→ `overlay`, version `purrdf_core::rdfc12::CANON_PRESENTATION_OVERLAY_VERSION` → `1`) or `purrdf_core::rdfc12::CANON_PRESENTATION_FLAT_ASSERTION_ID` (→ `flat-assertion`, version `purrdf_core::rdfc12::CANON_PRESENTATION_FLAT_ASSERTION_VERSION` → `1`) (§3.3) |
| hash algorithm | `CanonHash::Sha256` or `CanonHash::Sha384` (§2) |
| corpus digest | `purrdf_core::rdfc12::CANON_CORPUS_DIGEST` (§8) |
| release | the tagged release the above were read from |

Running the corpus of §8 against a linked build turns that pin into a receipt: it
demonstrates that this build produces the bytes the profile specifies and refuses
the inputs the stated corpus configuration refuses.

The presentation coordinate is also readable back off a produced result, not only
off the entry point a caller happened to call: every `purrdf_core::Canonicalized`
exposes a `presentation()` accessor naming exactly which of the two presentations
produced its `nquads()` document. A consumer holding a `Canonicalized` value can
therefore verify its pin's presentation coordinate directly, rather than having
to remember or re-derive it from the call site. Its text and ordered blank labels
are immutable borrowed views; cloning shares the payload and its original owned
storage reservation. This ownership does not change canonical identity or bytes.

The execution pin additionally states the per-run search policy and charging-law
version. Read the complete typed configuration and actual work from the caller's
control receipts. Equal finite limits have equal policy identity regardless of
which convenience value supplied the number. A receipt for a BLAKE3 output states
that output separately from the RDFC label hash; the two hashes have different
jobs.
