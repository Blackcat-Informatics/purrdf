<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 -->

# Implementation references

## Canonical labelling and pack dictionaries

The refinement engine uses sparse sets of touched vertices and ordered cell
splits. The relevant algorithmic references are
[Tight Lower and Upper Bounds for the Complexity of Canonical Colour Refinement](https://arxiv.org/abs/1509.08251)
and [Practical graph isomorphism, II](https://arxiv.org/abs/1301.1493).
The PurRDF walk defines the queue order, branch visits and charges.

The dictionary assigns structural identities to triples in postorder.
[Type-safe modular hash-consing](https://usr.lmf.cnrs.fr/~jcf/publis/hash-consing2.pdf)
describes the sharing principle. The object-chain ordering adapts the
[prefix doubling construction](https://cp-algorithms.com/string/suffix-array.html)
for suffix arrays. Each jump follows an object id and ends at a scalar.
The pack codec uses the native term walk,
fixed-key tables and RDF term order. The design comparison also covers
[borrowed string views](https://datafusion.apache.org/blog/2024/09/13/string-view-german-style-strings-part-1/),
[string sorting](https://arxiv.org/abs/1403.2056),
[search layouts](https://arxiv.org/abs/1509.05053),
[factorized representations](https://www.vldb.org/pvldb/vol19/p3006-lehner.pdf)
and [hash table metadata](https://www.vldb.org/pvldb/vol19/p2168-tang.pdf).
These references supply algorithms and design context. The implementation
uses no external code from them.

## Segmented storage

The new `src/ir/segmented/` representation and read-session implementation were
written in this repository over its existing RDF interner, term walker, term
emitter, fixed table hasher, little-endian byte readers and native BLAKE3 home.
Front-code comparisons call `purrdf_deflate::common_prefix_len`; hashing calls
`purrdf_hash::blake3`. Their existing provenance and notice obligations remain
at those implementation homes. The format and certification laws are specified
in the new source and `STORAGE.md`; this note does not assert a clean-room process.
No external storage implementation source, corpus, or model artifact was copied
or consulted for these additions during this change.

The resident IR and retained eager pack are pre-existing first-party source;
the repository-level `PROVENANCE.md` records their extraction history. Unicode
and other inherited source/fixture notices are distributed by the repository's
license inventory and this crate's `licenses/` directory. Adding the read-session
seam does not remove those notices or alter the rights of caller-supplied data.
