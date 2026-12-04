// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_testkit::vectors::{VectorFile, decode_str};

#[test]
fn archive_signature_verifiers_match_nist_known_answers() {
    let answers = VectorFile::load(include_str!(
        "../../../tests/fixtures/acvp/archive-signatures.txt"
    ));
    for record in answers.records() {
        let [
            family,
            mode,
            group,
            id,
            key,
            message,
            context,
            signature,
            verdict,
        ] = record.fields.as_slice()
        else {
            panic!("invalid signature vector fields")
        };
        let bytes = |field| purrdf_hash::hex::decode(&decode_str(field).unwrap()).unwrap();
        let (key, message, context, signature) =
            (bytes(key), bytes(message), bytes(context), bytes(signature));
        let valid = match *family {
            "ML-DSA-87" => crate::mldsa65::verify87(&key, &message, &context, &signature).is_ok(),
            "SLH-DSA-SHA2-256s" => super::slh::verify(&key, &message, &context, &signature),
            _ => panic!("unrecognized signature family {family}"),
        };
        let expected: bool = verdict.parse().unwrap();
        assert_eq!(valid, expected, "{family} {mode} group {group}, case {id}");
    }
}
