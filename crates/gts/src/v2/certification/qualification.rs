// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Generic P11 admission is independent of explicit evidence verification.

use crate::v2::{self, FrameRecordFinding, ReadCapacity};
use purrdf_hash::{hex, sha2::Sha256};
use purrdf_lex::json::{self, Value as Json};
use std::io::Write as _;

#[path = "../../../tests/support/p11_carrier.rs"]
mod carrier;
#[path = "../../../tests/support/p11.rs"]
mod p11;
use p11::load;

thread_local! {
    pub(super) static EVIDENCE_OPERATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes))
}

/// Check the generic finding and evidence work independently of the
/// explicit status. Join the latter only on the same edited carrier.
#[test]
#[ignore = "requires the authenticated external GTS suite and explicit verification observations"]
fn registry_three_admission_observations() {
    let setting = |key| {
        std::path::PathBuf::from(std::env::var_os(key).unwrap_or_else(|| panic!("set {key}")))
    };
    let root = setting("PURRDF_GTS_QUALIFICATION_VECTORS");
    let suite = digest(&std::fs::read(root.join("SHA256SUMS")).unwrap());
    assert_eq!(
        suite,
        "e0ad3732ea132de16ec281cae4d3ba6747034527bf879e078b2c848a90a9be13"
    );
    let input = load("admission.json");
    assert_eq!(
        std::fs::read(root.join("P11/admission.json")).unwrap(),
        input
    );
    let measured = digest(&input);
    let statuses =
        std::fs::read_to_string(setting("PURRDF_GTS_QUALIFICATION_CERTIFICATION")).unwrap();
    let explicit = statuses
        .lines()
        .map(|row| json::read(row).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(explicit.len(), 40);
    let output = setting("PURRDF_GTS_QUALIFICATION_ADMISSION");
    let mut writer = std::io::BufWriter::new(std::fs::File::create_new(output).unwrap());
    let mut index = 0;
    carrier::cases(|case, bytes, offset, negative| {
        let before = EVIDENCE_OPERATIONS.get();
        let (first, commit) = carrier::judge(bytes, offset);
        let mut stream = v2::forward::Stream::new(ReadCapacity::default());
        stream.feed(bytes, |_| {}).unwrap();
        stream
            .result_delta(true, &mut v2::forward::ResultCursor::default(), |_| {})
            .unwrap();
        let operations = EVIDENCE_OPERATIONS.get() - before;
        assert_eq!(
            operations, 0,
            "generic admission invoked explicit verification for case {index}"
        );
        let mut fields = vec![
            ("id", Json::String(format!("P11/admission.json#{index}"))),
            ("suite_sha256", Json::from(suite.as_str())),
            ("input_sha256", Json::from(measured.as_str())),
        ];
        if let Some((step, reason)) = first {
            fields.push(("step", Json::from(step)));
            fields.push(("reason", Json::from(carrier::reason(reason))));
        } else {
            fields.push(("finding", Json::Null));
        }
        if let Some(job) = negative {
            let row = &explicit[job];
            assert_eq!(row["id"], Json::String(format!("P11/negative.json#{job}")));
            assert_eq!(row["suite_sha256"].as_str(), Some(suite.as_str()));
            assert_eq!(row["input_sha256"], Json::String(digest(bytes)));
            fields.push(("explicit_status", row["expect"]["status"].clone()));
        } else if case["label"].as_str() == Some("valid") {
            fields.push(("generic_evidence_operations", Json::from(operations)));
        }
        match commit.as_slice() {
            [] => {}
            [FrameRecordFinding::CommitCountMismatch(_)] => {
                fields.push(("independent_step_13", Json::from("commit_count_mismatch")));
            }
            other => panic!("unexpected commit findings {other:?}"),
        }
        writeln!(writer, "{}", json::write_compact(&Json::object(fields))).unwrap();
        index += 1;
    });
    assert_eq!(index, 17);
    writer.flush().unwrap();
}
