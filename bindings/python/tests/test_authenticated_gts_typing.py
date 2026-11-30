# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
# Why not Rust: this invokes mypy against the shipped Python declaration as a real typed consumer.

import subprocess
import sys
from pathlib import Path


def mypy(path: Path, cache: Path) -> subprocess.CompletedProcess[str]:
    config = Path(__file__).resolve().parent.parent / "pyproject.toml"
    return subprocess.run(
        [
            sys.executable,
            "-m",
            "mypy",
            "--strict",
            "--no-incremental",
            f"--cache-dir={cache}",
            f"--config-file={config}",
            str(path),
        ],
        capture_output=True,
        text=True,
        check=False,
    )


def test_authenticated_gts_literals_and_limits_match_real_consumer_typing(tmp_path: Path) -> None:
    valid = tmp_path / "valid.py"
    valid.write_text(
        "from purrdf import GtsReadLimits, GtsTrustedKeyV1, RdfDataset\n"
        "key = GtsTrustedKeyV1(b'k', 'ed25519', bytes(32))\n"
        "dataset, evidence = RdfDataset.from_gts_authenticated_v1(b'', [key], "
        "signature_policy='v1-all-trusted', expected_head=bytes(32), "
        "read_limits=GtsReadLimits())\n",
        encoding="utf-8",
    )
    accepted = mypy(valid, tmp_path / "valid-cache")
    assert accepted.returncode == 0, accepted.stdout + accepted.stderr

    invalid = tmp_path / "invalid.py"
    invalid.write_text(
        "from purrdf import GtsTrustedKeyV1, RdfDataset\n"
        "key = GtsTrustedKeyV1(b'k', 'rsa', bytes(32))\n"
        "RdfDataset.from_gts_authenticated_v1(b'', [key], signature_policy='v1-any', "
        "expected_head=bytes(32))\n",
        encoding="utf-8",
    )
    refused = mypy(invalid, tmp_path / "invalid-cache")
    assert refused.returncode != 0
    assert "rsa" in refused.stdout
    assert "v1-any" in refused.stdout
    assert "read_limits" in refused.stdout
