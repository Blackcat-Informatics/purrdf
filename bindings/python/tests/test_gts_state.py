# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: exercise Python token conversion and exception chaining in the installed extension.

import json
from pathlib import Path

import pytest

from purrdf.gts import GtsReadLimits, access_gts_state


def test_private_page_preserves_integer_tokens_and_custody_errors():
    base = Path(__file__).resolve().parents[3] / "crates/gts/tests/golden"
    image = (base / "working-private.bin").read_bytes()
    pins = json.loads((base / "working-private.json").read_text())
    trusted = {k: bytes.fromhex(v) if isinstance(v, str) else v for k, v in pins.items()}
    failure = OSError("custody report failed")

    class Host:
        token = 0
        holding = False
        refunded = False
        fail_report = False

        def authorize(self, decision, audience, identity, length, validator, kind, position, index):
            return decision == trusted["decision"] and kind == "page" and position == 0

        def fetch(self, identity, length, validator, offset, count):
            return dict(identity=identity, length=length, validator=validator, data=image[offset:offset + count])

        def key(self, name):
            assert name == bytes([32]) * 32
            return bytes([48]) * 32

        def remaining(self):
            return 64 - self.holding

        def opening(self):
            self.holding = type(self.token) is int
            return self.token

        def verified(self, token):
            assert type(token) is int and token == 0
            self.holding = False
            self.refunded = True

        def report(self, remaining, lost):
            if self.fail_report and self.refunded:
                raise failure

    host = Host()

    def page():
        return access_gts_state(
            image[:1562], trusted, host, "page", 0, read_limits=GtsReadLimits(), limits=[1 << 24] * 10
        )

    assert page()["data"][30] == 46
    host.token = False
    with pytest.raises(ValueError) as bad_token:
        page()
    assert isinstance(bad_token.value.__cause__, TypeError)
    host.token = 0
    host.refunded = False
    host.fail_report = True
    with pytest.raises(ValueError) as failed:
        page()
    assert failed.value.__cause__ is failure
    assert failed.value.charges[0] > 1562
