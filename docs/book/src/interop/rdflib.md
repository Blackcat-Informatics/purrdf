<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: CC-BY-4.0
-->

# rdflib Compatibility

Python's [rdflib](https://rdflib.readthedocs.io/) is the incumbent RDF library
of the ecosystem, and PurRDF meets it in two tiers: an explicit compat module,
and an opt-in drop-in shadow.

## Tier 1: the explicit compat layer

The main `purrdf` wheel ships an rdflib compatibility layer backed by the
native engine:

```python
from purrdf.compat.rdflib import Graph

g = Graph()
g.parse(data="<https://example.org/a> <https://example.org/b> <https://example.org/c> .",
        format="turtle")
```

This is the recommended path for new code that wants an rdflib-shaped API on
the PurRDF engine: the import name is honest, and it coexists with a genuine
`rdflib` installation.

`Graph.query`, the SPARQL processor, `Dataset` and `ConjunctiveGraph` use
contextual initial-binding semantics compiled into the native evaluator. Query
assignments can replace an initial value while the initial mapping remains
available to enclosing operations. Named graph views and `default_union` select
the query's graph scope. The direct `purrdf.Store.query` and `Store.prepare`
interfaces retain native pre-binding rules.

## Tier 2: the `purrdf[rdflib]` shadow distribution

For a literal, zero-change `import rdflib`, install the opt-in extra:

```sh
pip install "purrdf[rdflib]"
```

This pulls in the separate `purrdf-rdflib` distribution, whose top-level
`rdflib` package re-exports the compat surface, so existing third-party code
doing `import rdflib` / `from rdflib.namespace import RDF` transparently runs
on purrdf. **Caveat:** that shadow claims the `rdflib` import name and must
never be installed alongside the genuine
[`rdflib`](https://pypi.org/project/rdflib/) — the two cannot co-inhabit one
environment. It is a separate distribution (never bundled into the main
`purrdf` wheel) precisely so environments that need the real rdflib simply
omit it.

## How compatibility is kept honest

The compat layer is not "best effort" — it is gated in CI as part of the
single conformance matrix
([`docs/CONFORMANCE.md`](https://github.com/Blackcat-Informatics/purrdf/blob/main/docs/CONFORMANCE.md)):

- **The rdflib drop-in (LSP) gate** runs rdflib 7.6's **own vendored test
  suite** against the purrdf drop-in.
- **The parity suite** runs first-party differential tests of
  `purrdf.compat` against the real rdflib 7.6.

Both use strict expected-failure ledgers: every known divergence is listed
with a per-test reason, an unexpected failure breaks the build, and a silently
fixed divergence also breaks the build until the ledger shrinks. The ledgers
state the current divergences and distinguish unsupported configured execution
from deliberate term and query admission differences.

## Case-by-case behaviour

The explicit compat import and the installed shadow use the same PurRDF
behaviour. Use genuine RDFLib 7.6.0 to compare the other column. The
[vendored ledger][vendored-ledger] covers upstream cases run against the
shadow. The [differential ledger][differential-ledger] covers first-party
compat cases. A failure outside these cases fails its suite as a regression.

| Behaviour and entry point | Genuine RDFLib 7.6.0 | PurRDF compat and shadow | Migration |
| --- | --- | --- | --- |
| Value equality in `Literal.eq` for `xsd:string` and [`test_normalized_string.py::TestNormalizedString::test2`][normalized-string] or [`test_tokendatatype.py::TestTokenDatatype::test2`][token] | Cross-datatype equality is false. | Equal character sequences compare equal after the whitespace facet of the subtype. Term identity remains distinct. | Compare literals with `==` when datatype identity matters. |
| Invalid upstream fixture [`test_having.py::test_group_by`][group-by] in `Graph.query` | Adjacent strings merge `?p` and `WHERE` into `?pWHERE`. The fixture returns two rows with that variable unbound. | The misspelled projection returns zero rows. | Write `SELECT ?p WHERE { ?s ?p ?o } GROUP BY ?p` to return the two group keys in the fixture. |
| Absolute RDF term identity on writes through `BatchAddGraph`. Cases [`test_batch_add.py::TestBatchAddGraph::test_exit_submits_partial_batch`][batch-exit], [`test_batch_add.py::TestBatchAddGraph::test_add_more_than_batch_size`][batch-size], [`test_batch_add.py::TestBatchAddGraph::test_add_quad_for_non_conjunctive_pass_on_context_matches`][batch-context] and [`test_batch_add.py::TestBatchAddGraph::test_no_addN_on_exception`][batch-error]. | In-memory writes accept relative `URIRef` values such as `a`. | A relative term at batch submission raises `ValueError` with `iri-relative-no-base`. | Resolve each reference against a caller-selected base with `urllib.parse.urljoin` before constructing its `URIRef`. |
| String term identity during `Graph.parse`, [`tests/test_graph_facade.py::test_parse_string_datatype_collapse_matches_oracle`][string-parse] | A plain literal and the same lexical form with explicit `xsd:string` produce two triples. | Both spellings map to the same RDF term and triple. | Use a consistent string spelling when comparing graph counts across engines. Use `xsd:string` explicitly in both input records, for example. |
| RDF 1.2 triple terms at the compat term conversion boundary, [`tests/test_term_model.py::test_rdf12_triple_term_has_no_rdflib_counterpart`][triple-term] | The term model has no RDF 1.2 triple term. | `term.from_native` raises `NotImplementedError` for a native `purrdf.Triple`. | Read triple terms directly through `purrdf.Store` and retain them as native `purrdf.Triple` values. |
| Unsupported Python callbacks in SPARQL, [`tests/test_query.py::test_register_custom_function_executes`][callback] | `register_custom_function` in `rdflib.plugins.sparql.operators` installs a callback that query evaluation invokes. | Compat registration records the callback. Query evaluation raises `ValueError` with `native-sparql-custom-function`. | Use a standard SPARQL function when available. Replace an uppercase callback with `UCASE(?o)`. |
| Unconfigured remote query host, [`tests/test_query.py::test_service_federation_matches_oracle`][service] | `Graph.query` dispatches `SERVICE` to the supplied endpoint. | The Python compat host raises `ValueError` with `native-sparql-service-unconfigured` before sending a request. | Load the authorized remote data into a local graph and run the graph pattern locally. |

[vendored-ledger]: https://github.com/Blackcat-Informatics/purrdf/blob/main/bindings/python/tests/rdflib_suite/xfail_ledger.toml
[differential-ledger]: https://github.com/Blackcat-Informatics/purrdf/blob/main/bindings/python/tests/xfail_ledger.toml
[normalized-string]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/rdflib_suite/vendor/test_normalized_string.py#L11
[token]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/rdflib_suite/vendor/test_tokendatatype.py#L10
[group-by]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/rdflib_suite/vendor/test_having.py#L13
[batch-exit]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/rdflib_suite/vendor/test_batch_add.py#L24
[batch-size]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/rdflib_suite/vendor/test_batch_add.py#L31
[batch-context]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/rdflib_suite/vendor/test_batch_add.py#L49
[batch-error]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/rdflib_suite/vendor/test_batch_add.py#L55
[string-parse]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/test_graph_facade.py#L235
[triple-term]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/test_term_model.py#L445
[callback]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/test_query.py#L157
[service]: https://github.com/Blackcat-Informatics/purrdf/blob/42779b49c6323aea92a2bcc64f5a302771e5b8e8/bindings/python/tests/test_query.py#L177

## Performance

A report-only benchmark harness times the native-backed
`purrdf.compat.rdflib` drop-in against the real rdflib on parse, serialize,
SPARQL, and triple-pattern iteration (`make bench-python`). Methodology and a
representative (host-dependent) results table live in
[`docs/BENCHMARKS.md`](https://github.com/Blackcat-Informatics/purrdf/blob/main/docs/BENCHMARKS.md)
— numbers vary by host, so reproduce locally rather than trusting a fixed
multiplier. See [Performance](../project/performance.md) for the philosophy.

## Related

- [Getting Started: Python](../getting-started/python.md)
- [Conformance & Testing](../project/conformance.md) — how the ledger
  discipline works.
