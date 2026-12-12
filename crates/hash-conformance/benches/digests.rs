// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Digest throughput at 64 B, 1 KiB and 1 MiB per available path, SHAKE
//! streaming, base16 codecs, content addresses, word IDs and multisets.

#![allow(missing_docs)] // a bench target is not public API

use std::hint::black_box;

use purrdf_hash::Backend as _;
use purrdf_hash::backend::{Crc32Backend, HexBackend, Sha1Backend};
use purrdf_hash::hex::{
    Lower, decode, decode_32, decode_32_canonical, decode_canonical, decode_to_slice, decoded_len,
    encode, encode_into, encode_to_slice, encode_upper_to_slice,
};
use purrdf_hash::md5::Md5;
use purrdf_hash::sha2::{Sha256, Sha512};
use purrdf_hash::sha3::{Sha3_224, Sha3_256, Sha3_384, Sha3_512, Shake, ShakeReader};
use purrdf_testkit::bench::{Bench, BenchmarkId, Throughput, bench_group};
use purrdf_testkit::rng::xorshift64_next;

const SIZES: [(usize, &str); 3] = [(64, "64B"), (1024, "1KiB"), (1 << 20, "1MiB")];

/// Deterministic, non-trivial input bytes.
fn input(len: usize) -> Vec<u8> {
    let mut state = purrdf_hash::mix::GOLDEN_GAMMA;
    (0..len)
        .map(|_| xorshift64_next(&mut state) as u8)
        .collect()
}

fn bench_one(c: &mut Bench, group: &str, path: &str, digest: &dyn Fn(&[u8]) -> u8) {
    let mut group = c.benchmark_group(group);
    for (len, label) in SIZES {
        let data = input(len);
        group.throughput(Throughput::Bytes(len as u64));
        group.bench_with_input(BenchmarkId::new(path, label), &data, |b, data| {
            b.iter(|| digest(black_box(data)));
        });
    }
    group.finish();
}

fn digests(c: &mut Bench) {
    bench_one(c, "md5", "portable", &|data| Md5::digest(data)[0]);
    for backend in Sha1Backend::all_available() {
        bench_one(c, "sha1", backend.name(), &|data| {
            backend.digest(data).map_or(0, |digest| digest[0])
        });
    }
    bench_one(c, "sha256", "selected", &|data| Sha256::digest(data)[0]);
    bench_one(c, "sha512", "selected", &|data| Sha512::digest(data)[0]);
    bench_one(c, "sha3-224", "portable", &|data| Sha3_224::digest(data)[0]);
    bench_one(c, "sha3-256", "portable", &|data| Sha3_256::digest(data)[0]);
    bench_one(c, "sha3-384", "portable", &|data| Sha3_384::digest(data)[0]);
    bench_one(c, "sha3-512", "portable", &|data| Sha3_512::digest(data)[0]);
    for backend in Crc32Backend::all_available() {
        bench_one(c, "crc32", backend.name(), &|data| {
            backend.checksum(data).map_or(0, |crc| crc as u8)
        });
    }
}

fn squeeze<const SECURITY: usize, const BYTES: usize, const WIDTH: usize>(
    start: &ShakeReader<SECURITY>,
    out: &mut [u8; BYTES],
) {
    const { assert!(BYTES.is_multiple_of(WIDTH)) }
    let mut reader = black_box(start).clone();
    for chunk in out.as_chunks_mut::<WIDTH>().0 {
        reader.squeeze(chunk);
    }
    black_box(out);
}

fn shake(c: &mut Bench) {
    use purrdf_testkit::bench::BenchmarkGroup;
    use std::time::Duration;

    fn stream<const SECURITY: usize, const BYTES: usize, const WIDTH: usize>(
        group: &mut BenchmarkGroup<'_>,
    ) {
        let mut sponge = Shake::<SECURITY>::new();
        sponge.update(&input(34));
        let start = sponge.finalize();
        let mut out = [0; BYTES];
        group.throughput(Throughput::Bytes(BYTES as u64));
        let id = BenchmarkId::new(format!("shake{SECURITY}/{BYTES}"), WIDTH);
        group.bench_function(id, |b| {
            b.iter(|| squeeze::<SECURITY, BYTES, WIDTH>(&start, &mut out));
        });
    }

    let mut group = c.benchmark_group("shake");
    group
        .sample_size(40)
        .warm_up_time(Duration::from_millis(200))
        .measurement_time(Duration::from_millis(600));
    // Measure sampler reads within the first rate block, then include permutations.
    stream::<256, 136, 1>(&mut group);
    stream::<128, 168, 3>(&mut group);
    stream::<256, 128, 128>(&mut group);
    stream::<256, 3072, 1>(&mut group);
    stream::<128, 3072, 3>(&mut group);
    stream::<256, 3072, 8>(&mut group);
    stream::<256, 3072, 128>(&mut group);
    stream::<128, 3072, 3072>(&mut group);
    stream::<256, 3072, 3072>(&mut group);
    group.finish();
}

/// The length classes base16 is selected over: 8 bytes, a 16-, 20- and
/// 32-byte digest (32 is the length switch), one past it, 64 bytes, a
/// 4 KiB blob and a 1 MiB payload.
const HEX_SIZES: [usize; 8] = [8, 16, 20, 32, 33, 64, 4096, 1 << 20];

fn hex(c: &mut Bench) {
    let mut group = c.benchmark_group("hex");
    for len in HEX_SIZES {
        let data = input(len);
        let mut out = vec![0u8; 2 * len];
        group.throughput(Throughput::Bytes(len as u64));
        // Each path on its own, at every length class.
        for backend in HexBackend::all_available() {
            group.bench_with_input(
                BenchmarkId::new(format!("path-{}", backend.name()), len),
                &data,
                |b, data| b.iter(|| backend.encode(black_box(data), black_box(&mut out))),
            );
        }
        // The public entry points, through the length switch.
        group.bench_with_input(
            BenchmarkId::new("encode_to_slice", len),
            &data,
            |b, data| {
                b.iter(|| encode_to_slice(black_box(data), black_box(&mut out)).map(str::len));
            },
        );
        group.bench_with_input(
            BenchmarkId::new("encode_upper_to_slice", len),
            &data,
            |b, data| {
                b.iter(|| {
                    encode_upper_to_slice(black_box(data), black_box(&mut out)).map(str::len)
                });
            },
        );
        group.bench_with_input(BenchmarkId::new("encode", len), &data, |b, data| {
            b.iter(|| encode(black_box(data)));
        });
        let mut text = String::with_capacity(2 * len);
        group.bench_with_input(BenchmarkId::new("encode_into", len), &data, |b, data| {
            b.iter(|| {
                text.clear();
                encode_into(black_box(data), &mut text);
                text.len()
            });
        });
        group.bench_with_input(BenchmarkId::new("lower-display", len), &data, |b, data| {
            b.iter(|| {
                use std::fmt::Write as _;
                text.clear();
                let _ = write!(text, "{}", Lower(black_box(data)));
                text.len()
            });
        });
        let digits = encode(&data);
        group.bench_with_input(
            BenchmarkId::new("decoded_len", len),
            &digits,
            |b, digits| {
                b.iter(|| decoded_len(black_box(digits)));
            },
        );
        group.bench_with_input(
            BenchmarkId::new("decode_to_slice", len),
            &digits,
            |b, digits| b.iter(|| decode_to_slice(black_box(digits), black_box(&mut out))),
        );
        group.bench_with_input(BenchmarkId::new("decode", len), &digits, |b, digits| {
            b.iter(|| decode(black_box(digits)));
        });
        group.bench_with_input(
            BenchmarkId::new("decode_canonical", len),
            &digits,
            |b, digits| {
                b.iter(|| decode_canonical(black_box(digits)));
            },
        );
        let mut invalid = digits;
        invalid.replace_range(..1, "!");
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(
            BenchmarkId::new("reject_first", len),
            &invalid,
            |b, digits| b.iter(|| decode(black_box(digits))),
        );
    }
    // The content-address readers: exactly 64 digits.
    let digits = encode(&input(32));
    let upper = digits.to_ascii_uppercase();
    group.throughput(Throughput::Bytes(32));
    group.bench_function("decode_32_canonical/32", |b| {
        b.iter(|| decode_32_canonical(black_box(&digits)));
    });
    group.bench_function("decode_32/32", |b| b.iter(|| decode_32(black_box(&upper))));
    group.finish();
}

fn blake3(c: &mut Bench) {
    let mut group = c.benchmark_group("blake3");
    for len in [0, 64, 1024, 4096, 16384, 65536, 1 << 20] {
        let data = input(len);
        group.throughput(Throughput::Bytes(len as u64));
        group.bench_with_input(BenchmarkId::new("one-shot", len), &data, |b, data| {
            b.iter(|| purrdf_hash::blake3::hash(black_box(data)));
        });
        for width in [8, 64, 1024, 16384, 65536] {
            if width > len {
                continue;
            }
            bench_stream::<16384>(&mut group, &data, width, "stream");
            bench_stream::<1024>(&mut group, &data, width, "record");
        }
    }
    group.finish();
}

fn bench_stream<const BUFFER: usize>(
    group: &mut purrdf_testkit::bench::BenchmarkGroup<'_>,
    data: &[u8],
    width: usize,
    name: &str,
) {
    use purrdf_hash::blake3::Streaming;
    group.bench_function(
        BenchmarkId::new(format!("{name}/fresh/{width}"), data.len()),
        |b| {
            b.iter(|| {
                let mut state = Streaming::<BUFFER>::new();
                for part in black_box(data).chunks(width) {
                    state.update(part);
                }
                state.finalize()
            });
        },
    );
    let mut state = Streaming::<BUFFER>::new();
    group.bench_function(
        BenchmarkId::new(format!("{name}/reused/{width}"), data.len()),
        |b| {
            b.iter(|| {
                state.reset();
                for part in black_box(data).chunks(width) {
                    state.update(part);
                }
                state.finalize()
            });
        },
    );
}

fn blake3_backends(c: &mut Bench) {
    use purrdf_hash::backend::Blake3Backend;
    let mut group = c.benchmark_group("blake3-backends");
    for backend in Blake3Backend::all_available() {
        for len in [0, 64, 1024, 4096, 16384, 65536, 1 << 20] {
            let data = input(len);
            group.throughput(Throughput::Bytes(len as u64));
            group.bench_function(
                BenchmarkId::new(format!("{backend:?}/one-shot"), len),
                |b| {
                    b.iter(|| backend.hash(black_box(&data)).expect("available backend"));
                },
            );
            for width in [64, 16384] {
                group.bench_function(
                    BenchmarkId::new(format!("{backend:?}/stream/{width}"), len),
                    |b| {
                        b.iter(|| {
                            let mut state = backend.hasher().expect("available backend");
                            for part in black_box(&data).chunks(width) {
                                state.update(part);
                            }
                            state.finalize()
                        });
                    },
                );
            }
        }
    }
    group.finish();
}

fn word_ids(c: &mut Bench) {
    use purrdf_hash::{
        hex::Digest32,
        word_id::{self, Reference},
    };
    use purrdf_hash_conformance::word_lookup::Lookup;
    use std::time::Duration;
    let words: Vec<_> = (0..4096)
        .map(|index| word_id::dictionary_word(index).unwrap())
        .collect();
    let lookup = Lookup::new(&words).unwrap();
    let invalid: Vec<_> = words.iter().map(|word| format!("{word}z")).collect();
    for word in &invalid {
        assert_eq!(
            lookup.perfect(word.as_bytes()),
            lookup.bucket(word.as_bytes())
        );
    }
    let digest = Digest32::new([0x5a; 32]);
    let reference = Reference::Full(digest);
    let prefix_reference = Reference::from_digest(digest, 2).unwrap();
    let prefix = prefix_reference.to_text().unwrap();
    let overlong = format!("b3p1: {}", "z".repeat(4096));
    let text = reference.to_text().unwrap();
    let mut bad = text.clone().into_bytes();
    *bad.last_mut().unwrap() = b'z';
    assert!(word_id::decode(&bad).is_err());
    let rows: Vec<_> = (0_u64..256)
        .map(|index| {
            Reference::Full(Digest32::new(
                *purrdf_hash::blake3::hash(&index.to_le_bytes()).as_bytes(),
            ))
        })
        .collect();
    let texts: Vec<_> = rows.iter().map(|row| row.to_text().unwrap()).collect();
    let mut output = [0; word_id::MAX_ENCODED_LEN];
    let mut group = c.benchmark_group("word_ids");
    group
        .sample_size(20)
        .warm_up_time(Duration::from_millis(100))
        .measurement_time(Duration::from_millis(300));
    group.throughput(Throughput::Elements(4096));
    group.bench_function("lookup_perfect_valid", |b| {
        b.iter(|| {
            for word in &words {
                black_box(lookup.perfect(black_box(word.as_bytes())));
            }
        });
    });
    group.bench_function("lookup_bucket_valid", |b| {
        b.iter(|| {
            for word in &words {
                black_box(lookup.bucket(black_box(word.as_bytes())));
            }
        });
    });
    group.bench_function("lookup_perfect_invalid", |b| {
        b.iter(|| {
            for word in &invalid {
                black_box(lookup.perfect(black_box(word.as_bytes())));
            }
        });
    });
    group.bench_function("lookup_bucket_invalid", |b| {
        b.iter(|| {
            for word in &invalid {
                black_box(lookup.bucket(black_box(word.as_bytes())));
            }
        });
    });
    group.throughput(Throughput::Elements(1));
    group.bench_function("encode_buffer", |b| {
        b.iter(|| black_box(reference.encode(black_box(&mut output))).unwrap());
    });
    group.bench_function("encode_exact", |b| {
        let exact = &mut output[..text.len()];
        b.iter(|| black_box(reference.encode(black_box(&mut *exact))).unwrap());
    });
    group.bench_function("encode_prefix_2", |b| {
        b.iter(|| black_box(prefix_reference.encode(black_box(&mut output))).unwrap());
    });
    group.bench_function("encode_owned", |b| {
        b.iter(|| black_box(reference.to_text()).unwrap());
    });
    group.bench_function("decode_valid", |b| {
        b.iter(|| black_box(word_id::decode(black_box(text.as_bytes()))).unwrap());
    });
    group.bench_function("decode_prefix_2", |b| {
        b.iter(|| black_box(word_id::decode(black_box(prefix.as_bytes()))).unwrap());
    });
    group.bench_function("decode_overlong", |b| {
        b.iter(|| black_box(word_id::decode(black_box(overlong.as_bytes()))).unwrap_err());
    });
    group.bench_function("decode_invalid", |b| {
        b.iter(|| black_box(word_id::decode(black_box(&bad))));
    });
    group.throughput(Throughput::Elements(256));
    group.bench_function("encode_batch_256", |b| {
        b.iter(|| {
            word_id::encode_batch(rows.iter().copied(), &mut output, |_, value| {
                black_box(value.unwrap());
                Ok::<_, core::convert::Infallible>(())
            })
            .unwrap();
        });
    });
    group.bench_function("decode_batch_256", |b| {
        b.iter(|| {
            for value in word_id::decode_batch(texts.iter().map(String::as_bytes)) {
                black_box(value.unwrap());
            }
        });
    });
    // Deliberately measured with the pressure work included: no claim of a
    // DRAM-cold isolated decoder or uncontended machine-wide cache control.
    let mut pressure = vec![0_u8; 16 * 1024 * 1024];
    group.throughput(Throughput::Elements(1));
    group.bench_function("decode_with_16MiB_cache_pressure", |b| {
        b.iter(|| {
            for byte in pressure.iter_mut().step_by(64) {
                *byte = byte.wrapping_add(1);
            }
            black_box(&pressure);
            black_box(word_id::decode(black_box(text.as_bytes()))).unwrap()
        });
    });
}

fn multiset(c: &mut Bench) {
    use purrdf_hash::{Domain, multiset::Multiset256};

    const ROWS: Domain = Domain::new(b"purrdf-hash/bench/rows/v1");
    let data = input(1024 * 32);
    let members = data.as_chunks::<32>().0;
    let mut full = Multiset256::default();
    for &member in members {
        full.insert(member).unwrap();
    }
    let mut group = c.benchmark_group("multiset");
    group.throughput(Throughput::Elements(members.len() as u64));
    group.bench_function("insert", |b| {
        b.iter(|| {
            let mut sum = Multiset256::default();
            for &member in black_box(members) {
                sum.insert(member).unwrap();
            }
            sum
        });
    });
    group.bench_function("remove", |b| {
        b.iter(|| {
            let mut sum = black_box(full);
            for &member in black_box(members) {
                sum.remove(member).unwrap();
            }
            sum
        });
    });
    group.throughput(Throughput::Elements(1));
    group.bench_function("accounting_check", |b| {
        b.iter(|| black_box(&full).accounting_check(black_box(ROWS)));
    });
    group.finish();
}

bench_group!(
    benches,
    digests,
    shake,
    hex,
    blake3,
    blake3_backends,
    word_ids,
    multiset
);

#[cfg(target_os = "linux")]
#[path = "support/blake3_instructions.rs"]
mod blake3_instructions;

#[cfg(target_os = "linux")]
#[path = "support/instructions.rs"]
mod instructions;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    if instructions::dispatch() {
        return std::process::ExitCode::SUCCESS;
    }
    purrdf_testkit::bench::main(option_env!("CARGO_TARGET_TMPDIR"), &[benches])
}
