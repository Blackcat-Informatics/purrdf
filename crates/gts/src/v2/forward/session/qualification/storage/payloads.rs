// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P7 sections 4.2 to 4.4. Compare raw canonical payloads, independently
//! of file admission. Parity always uses plain storage.

use super::{Frozen, Json, digest, reference, text, use_compressed};
use crate::v2::{payload::zstd_bytes, writer};

pub(in super::super) const PREFIX: &str = "P7/canonical__storage__";
pub(in super::super) const ROWS: usize = 28;

pub(in super::super) fn observe(
    frozen: &Frozen,
    entry: &str,
    document: &Json,
    case: &Json,
    input: &[u8],
) -> Json {
    let name = entry
        .strip_prefix(PREFIX)
        .unwrap()
        .strip_suffix(".json")
        .unwrap();
    if let Some(recipe) = name.strip_prefix("2^26-") {
        return maximum(recipe, input);
    }
    // Each pair has two jobs. Treat the scheduled bytes as the named
    // side and authenticate the other side against the same manifest.
    let note = text(&document["note"]).strip_prefix("the ").unwrap();
    let (kind, position) = note.split_once(" frame at position ").unwrap();
    assert_eq!(position.split_whitespace().next(), Some(name));
    let peer = |label: &str| frozen.bytes(&format!("{PREFIX}{name}.{label}.bin"));
    let companion;
    let (decoded, stored) = match text(&case["label"]) {
        "decoded" => {
            companion = peer("stored");
            (input, companion.as_slice())
        }
        "stored" => {
            companion = peer("decoded");
            (companion.as_slice(), input)
        }
        label => panic!("unknown storage input {label}"),
    };
    let mut fields = measure(kind, decoded, Some(stored));
    fields.push(("position", Json::from(name.parse::<u64>().unwrap())));
    Json::object(fields)
}

fn measure(kind: &str, decoded: &[u8], supplied: Option<&[u8]>) -> Vec<(&'static str, Json)> {
    let encoded = if kind == "parity" {
        None
    } else {
        let output = reference(decoded).unwrap();
        use_compressed(&output, decoded).then_some(output)
    };
    let stored = encoded.as_deref().unwrap_or(decoded);
    if let Some(bytes) = supplied {
        assert!(bytes == stored, "P7 stored bytes differ for {kind}");
        if encoded.is_some() {
            let checked = zstd_bytes(bytes, decoded.len() as u64).unwrap().unwrap();
            assert!(checked == decoded, "P7 decoded bytes differ for {kind}");
        }
    }
    vec![
        ("frame_type", Json::from(kind)),
        ("decoded_length", Json::from(decoded.len())),
        ("decoded_sha256", Json::from(digest(decoded))),
        (
            "storage",
            Json::from(if encoded.is_some() {
                "compressed"
            } else {
                "plain"
            }),
        ),
        ("stored_length", Json::from(stored.len())),
        ("stored_sha256", Json::from(digest(stored))),
        ("encoder", Json::from("libzstd 1.5.7")),
        ("level", Json::from(12_u64)),
        ("window_log", Json::from(26_u64)),
    ]
}

fn maximum(recipe: &str, input: &[u8]) -> Json {
    const BODY: usize = 67_108_836;
    let mut iri = Vec::with_capacity(BODY + 10);
    iri.extend_from_slice(b"http://e/a");
    let (description, stored, status) = match recipe {
        "repeated" => {
            iri.resize(iri.len() + BODY, b'a');
            (
                "the byte 'a' repeated, 67108836 bytes of body, so that the decoded length is 2^26",
                Some(input),
                "kept",
            )
        }
        "letters" => {
            assert_eq!(input, []);
            let mut generator = Letters::new();
            for _ in 0..BODY / 4 {
                iri.extend(generator.next().to_le_bytes().map(|byte| b'A' + byte % 26));
            }
            (
                "67108836 letters, so that the decoded length is 2^26: the generator MT19937 initialised by init_by_array with the key [11], each 32-bit output written as four bytes in little-endian order, and each byte b taken as the letter chr(65 + b % 26)",
                None,
                "removed: above 20 MB; the digest and the length are the vector",
            )
        }
        name => panic!("unknown maximum frame recipe {name}"),
    };
    let decoded = writer::iri_payload(str::from_utf8(&iri).unwrap());
    assert_eq!(decoded.len(), 1 << 26);
    drop(iri);
    let mut fields = measure("terms", &decoded, stored);
    fields.push(("construction", Json::from(format!("the payload of one terms frame (order canonical, restart_group 64) of the one IRI http://e/a followed by an IRI of {description}"))));
    fields.push(("stored_file", Json::from(status)));
    Json::object(fields)
}

// The letters vector specifies MT19937 with the one-word array key [11].
// The two mixing passes run for 624 and 623 words, respectively.
struct Letters {
    words: [u32; 624],
    cursor: usize,
}

impl Letters {
    fn new() -> Self {
        let mut words = [0_u32; 624];
        words[0] = 19_650_218;
        let mix = |word: u32, factor| (word ^ (word >> 30)).wrapping_mul(factor);
        for i in 1..624 {
            words[i] = mix(words[i - 1], 1_812_433_253).wrapping_add(u32::try_from(i).unwrap());
        }
        let mut i = 1;
        for step in 0..1247 {
            let index = u32::try_from(i).unwrap();
            words[i] = if step < 624 {
                (words[i] ^ mix(words[i - 1], 1_664_525)).wrapping_add(11)
            } else {
                (words[i] ^ mix(words[i - 1], 1_566_083_941)).wrapping_sub(index)
            };
            i += 1;
            if i == 624 {
                words[0] = words[623];
                i = 1;
            }
        }
        words[0] = 1 << 31;
        Self { words, cursor: 0 }
    }

    fn next(&mut self) -> u32 {
        let i = self.cursor;
        self.cursor = (i + 1) % 624;
        let pair = (self.words[i] & 0x8000_0000) | (self.words[self.cursor] & 0x7fff_ffff);
        let mut value = self.words[(i + 397) % 624] ^ (pair >> 1);
        if pair & 1 != 0 {
            value ^= 0x9908_b0df;
        }
        self.words[i] = value;
        value ^= value >> 11;
        value ^= (value << 7) & 0x9d2c_5680;
        value ^= (value << 15) & 0xefc6_0000;
        value ^ (value >> 18)
    }
}
