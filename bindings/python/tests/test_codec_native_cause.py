# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: the exception's native_cause attribute is observed through the
# installed PyO3 extension and the public Python entry point.

"""A codec refusal exposes the original IRI error's typed fields to Python."""

import pytest

import purrdf
from purrdf import RdfFormat


def test_unusable_base_iri_exposes_the_native_iri_error() -> None:
    with pytest.raises(ValueError) as raised:
        purrdf.parse(b"", RdfFormat.TURTLE, base="not an iri")
    cause = raised.value.native_cause
    assert cause["code"].startswith("iri")
    assert cause["fields"], "the IRI error's fields cross the boundary, not only its message"


def test_usable_base_iri_parses_the_same_document() -> None:
    assert purrdf.parse(b"", RdfFormat.TURTLE, base="https://example.org/base") == []
