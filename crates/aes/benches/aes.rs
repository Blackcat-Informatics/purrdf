// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Sealing and opening throughput of AES-256-GCM and AES-256-GCM-SIV on every
//! path the processor runs, at the frame sizes GTS produces (64 bytes and
//! 1 KiB) and in bulk (64 KiB and 1 MiB), and the cost of one frame from a
//! fresh key (key expansion and derivation included), which is how the sealed
//! frame writer uses `Aes256GcmSiv`. Report-only; not a gate.

#![allow(missing_docs)] // a bench target is not public API

use std::hint::black_box;

use purrdf_aes::{Aes256Gcm, Aes256GcmSiv, Backend};
use purrdf_hash::Backend as _;
use purrdf_testkit::bench::{Bench, BenchmarkId, Throughput, bench_group, bench_main};

const SIZES: [usize; 4] = [64, 1 << 10, 64 << 10, 1 << 20];
const KEY: [u8; 32] = [0x42; 32];
const NONCE: [u8; 12] = [7; 12];
const AAD: &[u8] = b"associated data of a typical frame header";

fn seal_gcm(c: &mut Bench) {
    let mut group = c.benchmark_group("aes256gcm-seal");
    for backend in Backend::all_available() {
        let cipher = Aes256Gcm::with_backend(&KEY, backend).expect("available");
        for len in SIZES {
            let mut buffer = vec![0x5a_u8; len];
            group.throughput(Throughput::Bytes(len as u64));
            group.bench_with_input(BenchmarkId::new(backend.name(), len), &len, |b, _| {
                b.iter(|| {
                    black_box(
                        cipher
                            .encrypt_in_place_detached(&NONCE, AAD, black_box(&mut buffer))
                            .expect("within bounds"),
                    )
                });
            });
        }
    }
    group.finish();
}

fn open_gcm(c: &mut Bench) {
    let mut group = c.benchmark_group("aes256gcm-open");
    for backend in Backend::all_available() {
        let cipher = Aes256Gcm::with_backend(&KEY, backend).expect("available");
        for len in SIZES {
            let mut sealed = vec![0x5a_u8; len];
            let tag = cipher
                .encrypt_in_place_detached(&NONCE, AAD, &mut sealed)
                .expect("within bounds");
            let mut buffer = sealed.clone();
            group.throughput(Throughput::Bytes(len as u64));
            group.bench_with_input(BenchmarkId::new(backend.name(), len), &len, |b, _| {
                b.iter(|| {
                    buffer.copy_from_slice(&sealed);
                    cipher
                        .decrypt_in_place_detached(&NONCE, AAD, black_box(&mut buffer), &tag)
                        .expect("authentic");
                });
            });
        }
    }
    group.finish();
}

fn seal_siv(c: &mut Bench) {
    let mut group = c.benchmark_group("aes256gcmsiv-seal");
    for backend in Backend::all_available() {
        let cipher = Aes256GcmSiv::with_backend(&KEY, backend).expect("available");
        for len in SIZES {
            let mut buffer = vec![0x5a_u8; len];
            group.throughput(Throughput::Bytes(len as u64));
            group.bench_with_input(BenchmarkId::new(backend.name(), len), &len, |b, _| {
                b.iter(|| {
                    black_box(
                        cipher
                            .encrypt_in_place_detached(&NONCE, AAD, black_box(&mut buffer))
                            .expect("within bounds"),
                    )
                });
            });
        }
    }
    group.finish();
}

/// One frame from a fresh key on the selected path: construction plus seal.
fn fresh_key_frame(c: &mut Bench) {
    let mut group = c.benchmark_group("aes-fresh-key-frame");
    for len in [64usize, 1 << 10] {
        let mut buffer = vec![0x5a_u8; len];
        group.throughput(Throughput::Bytes(len as u64));
        group.bench_with_input(BenchmarkId::new("gcm-siv", len), &len, |b, _| {
            b.iter(|| {
                Aes256GcmSiv::new(black_box(&KEY))
                    .encrypt_in_place_detached(&NONCE, AAD, black_box(&mut buffer))
                    .expect("within bounds")
            });
        });
        group.bench_with_input(BenchmarkId::new("gcm", len), &len, |b, _| {
            b.iter(|| {
                Aes256Gcm::new(black_box(&KEY))
                    .encrypt_in_place_detached(&NONCE, AAD, black_box(&mut buffer))
                    .expect("within bounds")
            });
        });
    }
    group.finish();
}

bench_group!(benches, seal_gcm, open_gcm, seal_siv, fresh_key_frame);
bench_main!(benches);
