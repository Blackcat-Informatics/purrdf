#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
#
# Why not Rust: pySHACL and RDFLib are Python libraries; only a Python process can call them.
"""Execute one request with real pySHACL/RDFLib and print raw, ungraded evidence.

The request is one JSON object on stdin and carries execution inputs only, never an
expected result. The response is one JSON object on stdout. Comparison, capability
decisions and EARL belong to the Rust runner. SERVICE requests reach the declared
loopback endpoint through the proxy environment variables the runner sets:
`http_proxy`, `HTTP_PROXY`, `https_proxy`, `HTTPS_PROXY`, `all_proxy` and `ALL_PROXY`.
"""

from __future__ import annotations

import json
import sys
import traceback
from pathlib import Path

import rdflib
from pyparsing import ParseBaseException
from pyshacl import shacl_rules, validate
from pyshacl.errors import ValidationFailure
from rdflib import BNode, Dataset, Graph, URIRef
from rdflib.plugins.sparql import prepareQuery

# RDFLib rewrites a typed literal's lexical form to its canonical one by default, so
# "01"^^xsd:integer would be read as "1"^^xsd:integer. A conformance run must see the
# terms the case wrote, so every parse below keeps each lexical form as written.
rdflib.NORMALIZE_LITERALS = False

# The exact diagnostic prefixes of the pinned engine mapped to the corpus's stable
# refusal reasons. An unknown failure keeps its class and message and satisfies no reason.
REFUSALS = {
    "A SPARQL Constraint must not contain a MINUS clause.": "minus",
    "A SPARQL Constraint must not contain a VALUES clause.": "explicit-values",
    "A SPARQL Constraint must not contain a federated query (SERVICE).": "service",
    "All potentially pre-bound variables must be selected from a nested SELECT query.": "subquery-projection",
    "Using 'SELECT *' in a nested SELECT query does not select potentially pre-bound variables.": "subquery-projection",
    "Cannot use AS to re-bind potentially pre-bound variables": "prebound-as",
}


def carrier(graph: Graph) -> str:
    return graph.serialize(format="nt")


def blanks(graph: Graph) -> set[BNode]:
    return {term for triple in graph for term in triple if isinstance(term, BNode)}


def load(source: dict) -> Graph:
    return Graph().parse(source["path"], format=source.get("format", "turtle"), publicID=source["base"])


def refusal(failure: ValidationFailure) -> dict:
    message = str(failure)
    reason = next((value for prefix, value in REFUSALS.items() if message.startswith(prefix)), None)
    return {
        "kind": "refusal" if reason else "engine-failure",
        "reason": reason,
        "exception": type(failure).__name__,
        "message": message,
    }


def payload(report: Graph, data: Graph, shapes: Graph) -> dict:
    # A blank node shared by object identity between the report and a source keeps
    # one label in every serialization; the correspondence names those labels.
    shared = blanks(report)
    links = [
        {"report_label": str(term), "source_role": role, "source_label": str(term)}
        for role, source in (("data", data), ("shapes", shapes))
        for term in sorted(shared & blanks(source), key=str)
    ]
    return {"report": carrier(report), "data": carrier(data), "shapes": carrier(shapes),
            "correspondence": links}


def query(request: dict) -> dict:
    text = Path(request["query"]).read_text(encoding="utf-8")
    try:
        prepared = prepareQuery(text, base=request.get("base"))
    except ParseBaseException as error:
        return {"kind": "syntax-rejection", "exception": type(error).__name__, "message": str(error)}
    dataset = Dataset(default_union=False)
    for source in request["data"]:
        target = dataset.graph(URIRef(source["graph"])) if source.get("graph") else dataset.default_graph
        for triple in load(source):
            target.add(triple)
    output = dataset.query(prepared).serialize(format="json")
    return {"kind": "query-result", "result": output.decode("utf-8") if isinstance(output, bytes) else output}


def shapes_operation(request: dict) -> dict:
    data = Graph()
    for source in request["data"]:
        for triple in load(source):
            data.add(triple)
    shapes = Graph().parse(request["shapes"], format="turtle", publicID=request["shapes_base"])
    if request["kind"] == "rules":
        before = set(data)
        expanded = shacl_rules(data, shacl_graph=shapes, inference="none", inplace=True, iterate_rules=False)
        if not isinstance(expanded, Graph):
            return {"kind": "engine-failure", "message": "the rules API did not return a graph"}
        delta = Graph()
        for triple in expanded.triples((None, None, None)):
            if triple not in before:
                delta.add(triple)
        return {"kind": "inferences", "result": carrier(delta)}
    original_data = Graph()
    for triple in data:
        original_data.add(triple)
    original_shapes = Graph()
    for triple in shapes:
        original_shapes.add(triple)
    try:
        conforms, report, _text = validate(
            data, shacl_graph=shapes, inference="none", advanced=True, inplace=True,
            abort_on_first=False, allow_infos=False, allow_warnings=False,
            do_owl_imports=False, meta_shacl=False,
        )
    except ValidationFailure as error:
        return refusal(error)
    if isinstance(report, ValidationFailure):
        return refusal(report)
    if not isinstance(report, Graph):
        return {"kind": "engine-failure", "message": "the validation API did not return a graph"}
    return {"kind": "report", "conforms": bool(conforms),
            "payload": payload(report, original_data, original_shapes)}


def main() -> int:
    try:
        request = json.load(sys.stdin)
        kind = request["kind"]
        if kind == "query-evaluation":
            result = query(request)
        elif kind in ("validation", "rules"):
            result = shapes_operation(request)
        else:
            raise ValueError(f"unknown execution kind: {kind}")
        status = 0
    except Exception as error:  # the runner records the class and message as a crash
        traceback.print_exc(file=sys.stderr)
        result = {"kind": "crash", "exception": type(error).__name__, "message": str(error)}
        status = 1
    json.dump(result, sys.stdout, ensure_ascii=False, sort_keys=True)
    sys.stdout.write("\n")
    return status


if __name__ == "__main__":
    raise SystemExit(main())
