# GeoSPARQL 1.1 adapter checks

The [release table](CONFORMANCE.md#case-inventory) reports individual probes
of the embedded SPARQL engine and geometry API. A passing probe covers
one input, one expected answer and the named profile. A claim for a whole
class also requires every dependency and applicable test in
[OGC 22-047r1, clause 2 and Annex A](https://docs.ogc.org/is/22-047r1/22-047r1.html#_abstract_test_suite).
The embedded engine has no SPARQL Protocol endpoint in this test.
No complete OGC class is claimed.

## Replay

Run the native example from the workspace root.

```sh
cargo run --locked -p purrdf-geo --example geo_digest
```

The first two lines give the original 20-geometry digest and size.
The following records identify the profile, origin, revision, input
SHA-256, case, Annex A test, result and grade. A disagreement fails
the command. The [published case records](conformance-cases.tsv)
use the same identifiers. A slice marked `apart` has its own results
and contributes zero to the digest count.

The [fixture module](../crates/geo/examples/geo_digest/fixtures.rs)
contains the inputs and expected results. The
[runner](../crates/geo/examples/geo_digest/ogc.rs) uses the public
geometry and SPARQL interfaces. The probes derived from the abstract
tests are local executable examples. See the [source pins](../PROVENANCE.md)
for the independent data, reference tools and upstream file digests.

## Applicability

Each row lists the Annex A tests in order and the corresponding numbered
requirements. `A.12` links to `/req/geometry-extension/feature-properties`.
Requirement 7 uses `/req/core/feature-properties`.
The implementation uses the WKT and GeoJSON serializations. WKT
includes the zero-length lexical form. Geometry validation, conversion
and topology each have a separate result.

| Class or extension | Annex A | Requirements | Input and expected result, or reason outside the profile |
| --- | --- | --- | --- |
| Core | A.1 | 1 | Protocol transport is outside the embedded query profile. |
| Core | A.2–6 | 2–6 | The four class patterns and the spatial measurements in `ASSERTED` each satisfy the corresponding `ASK` in `PATTERNS`. |
| Topology vocabulary | A.7–9 | 8–10 | The graph explicitly asserts the eight predicates of each family. All three conjunctions must succeed without a relation registry. |
| Geometry | A.10–13 | 11, 12, 7, 13 | The geometry, collection, feature properties and geometry properties each satisfy one bound pattern. |
| Geometry | A.14 | 39 | Selected functions only. Measure a geodesic, test the inverse projection and check the typed refusal without the required binding. The residual construction functions preclude a complete claim. |
| Geometry | A.15 | 41 | The transformed point reports the `OGC:CRS84` IRI as `xsd:anyURI`. |
| Geometry | A.16 | 42 | Spatial aggregate functions are outside both scalar adapters. |
| WKT | A.17–20 | 14–17 | Test a valid and an incomplete point, implicit and explicit `OGC:CRS84`, latitude-first `EPSG:4326` and the empty string. |
| WKT | A.21–22 | 18–19 | Read the asserted property and convert a GeoJSON point to the expected typed WKT literal. |
| GML | A.23–27 | 20–24 | These profiles do not read or write GML. |
| GeoJSON | A.28–30 | 25–27 | A point is nonempty, its reference is `OGC:CRS84` and the empty string is an empty geometry. |
| GeoJSON | A.31–32 | 28–29 | Read the asserted property and convert a WKT point to the expected typed GeoJSON literal. |
| KML | A.33–37 | 30–34 | These profiles do not read or write KML. |
| DGGS | A.38–45 | DGGS functions and 35–38 | Neither adapter registers a discrete global grid serialization or its operations. The internal cell index has a different contract. |
| Geometry topology | A.46 | 43 | Compare `relate` with each independent intersection matrix. |
| Geometry topology | A.47–49 | 44–46 | Evaluate each listed positive and negative relation on the Cartesian inputs. |
| RDFS | A.50–52 | 47–49 | The queries run without an RDFS regime or an imported ontology. A.52 also requires GML. |
| Query rewrite | A.53–55 | 50–52 | Use each pair's feature IRIs and default geometry bindings. Its expected truth value also applies to the rewritten pattern. |

Requirement 40 concerns additional functions outside the Simple Features
set. Annex A has no separate test for these functions on the selected
serializations. The probes do not assign them an invented test identifier.

## Reference results

The standard geographic profile uses WGS 84. `OGC:CRS84` supplies longitude
then latitude in degrees. The `EPSG:4326` binding uses latitude then
longitude. A spherical Mercator inverse uses a radius of 6,378,137 metres.
Run these PROJ 9.9.0 commands with the indicated standard input.

| Command | Standard input | Expected result | Absolute tolerance |
| --- | --- | --- | --- |
| `cs2cs EPSG:4326 OGC:CRS84 -f %.8f` | `33.95 -83.38` | `-83.38 33.95` degrees | The two representations have zero distance. |
| `cs2cs EPSG:3857 OGC:CRS84 -f %.12f` | `111319.49079327357 0` | Longitude 1 degree | 0.0000000001 degree |
| `geod -I +ellps=WGS84 -f %.12f -F %.12f` | `51.501941 -0.118668 48.858092 2.352992` | 342,957.724608649791 metres | 0.000001 metre |

The final input uses the Natural Earth points for London and Paris.
The tolerance accommodates the twelve significant digits of the
metric result. A wrong datatype, an unbound value or a nonfinite
number fails every numerical comparison.

The default profile must refuse an undeclared `EPSG:4326` or `EPSG:3857`
reference with the original identifier. The same coordinates under the
registered profile must evaluate. The WKT parser must return a syntax
error for `POINT(1` and accept `POINT(1 0)`. In a SELECT expression
the malformed point produces one unbound cell. An empty result or a
failed query cannot satisfy that case.

The Cartesian adapter uses unitless planar coordinates in a declared
local reference. The nine local pairs and four JTS pairs each have a
nine-character DE-9IM intersection matrix. The nine positions give
the dimension of the intersection of each interior, boundary and
exterior in order, with `F` for an empty intersection. Reproduce a
matrix with GEOS 3.15.1 using the WKT strings named by the pair.

```sh
geosop -a "$left" -b "$right" -f txt relate
```

For `jts-pa-3`, moving the second point onto the boundary gives
`F00FFF212`. GEOS reports true for `touches` and false for `within`.
The interior neighbour `jts-pa-2` gives `0F0FFF212`. Using that
matrix as the mask for the boundary pair must return false.
The JTS and GEOS
matrices agree on all four common inputs. The remaining predicate
oracles apply the OGC relation tables to the matrix and operand
dimensions. The lists in `PAIRS` state those answers independently
of the evaluator. A relation omitted from both lists is ungraded.

### Intersections with a shared interior

OGC Table 6 prints the same three boundary patterns for
`geof:sfIntersects` and `geof:sfTouches`. Those patterns require
disjoint interiors. Table 2 includes `T********` for
`geo:sfIntersects`, and Table 5 makes intersection the complement
of disjointness. The [relation adapter](../crates/geo-kernel/src/relations.rs)
and these probes use Tables 2 and 5. The `overlap` matrix
`212101212` and the JTS `jts-pa-2` matrix `0F0FFF212` both
require true for intersection and false for contact alone.
The JTS expectation for the second case also states both answers.
The `meet` and `jts-pa-3` cases retain the boundary-only control.

The [query rewrite tests](../crates/geo/tests/query_rewrite_e2e.rs)
also check mixed geometry and feature operands. The
[cover tests](../crates/geo-kernel/src/cells/cover/tests.rs) check
disk coverage and thresholds under the [cover law](../crates/geo-kernel/src/cells/LAW.md).
The [chart checks](../crates/geo-kernel/src/cells/cover/chart.rs)
compare boxes with the exact classifier. These checks have separate
scope. No boundary proof for every disk follows from a passing
topological query.
