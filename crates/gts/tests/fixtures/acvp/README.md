<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Archive signature verification vectors

The National Institute of Standards and Technology supplies these FIPS 204 and FIPS 205 known answers. The records use ML-DSA-87 group 5 and SLH-DSA-SHA2-256s group 23 from the pure external interface. Each record gives the algorithm, operation, group, case, public key, message, context, signature and expected verification result. The signing groups supply positive empty-context signatures. The verification groups supply additional positive controls and rejections covering the lattice commitment, hint, response and message, the hash-based signature randomizer, FORS, hypertree and length. [NIST ACVP source](https://github.com/usnistgov/ACVP-Server/tree/975de31eb83d87039ec88934fdc47d8c312b892d/gen-val/json-files)

On 2026-12-03 the public fields of the selected prompt, expected result and internal projection records were transcribed into the checksummed tab-separated testkit format. The test uses the original contexts, including the empty CMS context. The existing NIST notice applies to these records. [NIST notice](../../mldsa65/NIST-NOTICE.txt)
