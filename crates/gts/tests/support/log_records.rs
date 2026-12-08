// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

/// Log-shaped payloads of varying length: short repetitive text records.
pub(super) fn log_records(count: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|index| {
            let line = format!(
                "2026-01-01T00:00:{:02}Z INFO service=ingest shard={} status=ok duration_ms={}\n",
                index % 60,
                index % 7,
                10 + index % 13
            );
            line.repeat(1 + index % 3).into_bytes()
        })
        .collect()
}
