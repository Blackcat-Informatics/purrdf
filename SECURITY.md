<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 -->

# PurRDF Security Policy

PurRDF (the RDF 1.2 toolkit workspace and its Python, WebAssembly, and C bindings) is
maintained by Blackcat Informatics® Inc. We take security reports seriously and ask
that vulnerabilities be reported privately so they can be investigated and fixed
responsibly.

## Supported versions

| Version | Supported |
| --- | --- |
| `5.0.x` | Yes |
| `< 5.0` | No |

## Reporting a vulnerability

Do not open a public GitHub issue for a security vulnerability.

Instead:

- email <security@blackcatinformatics.ca>
- include `SECURITY` in the subject line
- name the affected crate(s) or binding (Rust / Python / WebAssembly / C) and version(s)
- describe the vulnerability, impact, and affected versions
- provide reproduction steps, a proof-of-concept input document or `.gts` file, or
  patches when possible

The most relevant security surface for this project is **parsing untrusted data**:

- **RDF text codecs** — Turtle/TriG/N-Triples/N-Quads tokenization, RDF/XML parsing
  (entity and nesting handling), and JSON-LD/YAML-LD ingestion; resource-exhaustion
  inputs (deeply nested structures, pathological literals, blank-node graphs that
  stress canonicalization).
- **SPARQL** — query parsing and evaluation over untrusted queries (parser recursion,
  pathological property paths, regex built-ins), and the injectable SERVICE seam.
- **GTS container** — CBOR decoding, zstd decompression (decompression-bomb inputs),
  BLAKE3 chain verification, COSE signing/verification and encryption; incorrect
  verification that accepts a tampered or torn log.
- **FFI boundaries** — the PyO3 binding, the wasm binding, and the `libpurrdf` C ABI
  (panic containment, handle lifetime misuse, buffer ownership).
- **Supply chain** — the published crates on crates.io and the `purrdf` package on
  PyPI, and the release/CI workflows that produce them (both use OIDC trusted
  publishing with build-provenance attestations and SPDX SBOMs).

The [threat model](docs/THREAT-MODEL.md) defines the assets, trust boundaries and claim classes
behind this list, and which entry points suit hostile input.

## What to expect

- acknowledgment within 48 hours
- initial triage within 7 days
- coordinated remediation and disclosure after validation

Resolution timelines depend on severity, exploitability, and release constraints, but
we aim to address confirmed issues as quickly as practical. A fix that affects the GTS
wire format or shared behaviour will be coordinated with the
[`gmeow-gts`](https://github.com/Blackcat-Informatics/gmeow-gts) engines and the
conformance corpus.

## Responsible disclosure process

1. Report the vulnerability privately.
2. Maintainers validate and triage the report.
3. A fix is developed, reviewed, and tested (across affected crates and bindings).
4. A release or advisory is prepared.
5. Public disclosure follows after users have had reasonable time to update.

## Reporter credit

For each vulnerability report resolved in the last 12 months, public release notes or
security advisories should credit the reporter unless the reporter requests anonymity
or private handling. If multiple reporters contributed to a confirmed issue, credit
each reporter who wants public recognition.

Reporter credit should use the name, handle, or organization supplied by the reporter.
If a reporter requests anonymity, release notes and advisories should state that the
issue was reported privately without naming them.

Published vulnerability records and reporter acknowledgements are listed in the
[GitHub security advisories](https://github.com/Blackcat-Informatics/purrdf/security/advisories).

## Security updates

- watch the repository for releases and advisories
- keep dependencies current
- update to the latest supported release when fixes are published

## Contact

- Email: <security@blackcatinformatics.ca>
- PGP key for encrypted reports:
```text
-----BEGIN PGP PUBLIC KEY BLOCK-----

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
=rzmE
-----END PGP PUBLIC KEY BLOCK-----
```

For non-security questions or bug reports, use the normal public issue or discussion channels.
