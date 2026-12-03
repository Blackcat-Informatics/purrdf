<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 -->

# P11 certification vectors

[manifest.json](manifest.json) describes four complete generation 2 files. The first contains an
ML-DSA-87 certification. The other three contain successively longer archival chains. Their last
carriers demonstrate genesis, renewal after an ordinary segment, and rotation of both signer keys.
Each `head` records the carrier's offset, encoded length, SHA-512 and SHA3-512. The statement's
`source_extent` stops at the first byte of that carrier. The test CA, role certificates and CRL
are public DER fixtures. The manifest supplies independent certificate and public-key fingerprints.

[negative.json](negative.json) gives repeatable tests against those files. For each case:

1. Load the positive case named by `source`. Apply each `patches` pair in order. Overwrite the
   bytes at the zero-based offset with the decoded hexadecimal value. If `truncate` is present,
   retain that many bytes from the beginning. Confirm the resulting file's SHA-256 against `sha256`.
2. Select the case's `mode` or the file-level default. Use the manifest archive and purpose, the
   signer grants for that mode, the listed TSA and policy, and the stated UTC verification time.
   Remove only the named `omit_grant`, when present. Apply supplied capacity limits.
3. Use the positive head named by `checkpoint` as the external checkpoint, when present.
   Compare the verification outcome with `expect.status` and the last verified head with
   `expect.head`. A null head means that no carrier was verified. An implementation may expose
   these through separate verification, stream and checkpoint operations.

The prefix-digest, predecessor, and signature edits include fresh outer payload digests, frame
identifiers and closing P5 commits. Each missing-grant case preserves all original signatures and
the timestamp, so the verifier reaches the rotated signer's independent role grant.
