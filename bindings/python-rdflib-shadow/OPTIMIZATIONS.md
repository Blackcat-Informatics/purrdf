<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-rdflib`

`purrdf-rdflib` is a thin pure-Python distribution that claims the top-level `rdflib`
import name and re-exports `purrdf.compat.rdflib`; see the [README](./README.md). It
holds no engine code and no tunable of its own, so every optimization below belongs to
the `purrdf` package it re-exports. See the [Python package notes](../python/OPTIMIZATIONS.md).

## Automatic

Code that does `import rdflib` runs on the native-backed compat surface with no source
changes. The engine releases the GIL during its heavy native calls, as described for the
Python package.

## Opt-in

Install with `pip install purrdf[rdflib]`. There is no flag. The shadow and real
`rdflib` must never share an environment, so a process that needs real `rdflib`
(for example a differential oracle) does not install this distribution.

## Maximum throughput and minimum memory

For hot paths, use the native `purrdf` API directly instead of the `rdflib`-shaped
surface, which adapts calls in Python. The README of this package states no performance
figure, and the report-only harness that compares the two is
`bindings/python/benchmarks/bench_compat.py` (`make bench-python`), a measurement tool
and not a production path. Memory options (query governors, GTS limits) are those of
the `purrdf` package.

## Trade-offs

Drop-in compatibility lets existing `rdflib` code run unchanged and keeps its call shapes,
which are less direct than the native API.
