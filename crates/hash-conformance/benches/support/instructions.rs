// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Fixed-work instruction counts with setup and output checks outside each window.

use purrdf_hash::{
    blake3, hex,
    multiset::Multiset256,
    sha3::Shake,
    word_id::{self, Reference},
};
use purrdf_testkit::bench::counter::{CounterCommand, CounterControl, collect_instructions};
use std::{env, ffi::OsString, hint::black_box, path::Path};

/// Run the operation once before measurement to touch the working storage.
fn measure(iterations: usize, mut operation: impl FnMut()) {
    let mut control = CounterControl::required().expect("native instruction counter");
    operation();
    control
        .command(CounterCommand::Enable)
        .expect("enable counter");
    for _ in 0..iterations {
        operation();
    }
    control
        .command(CounterCommand::Disable)
        .expect("disable counter");
}

fn shake<const SECURITY: usize, const BYTES: usize, const WIDTH: usize>(
    iterations: usize,
) -> String {
    let input = super::input(34);
    let mut sponge = Shake::<SECURITY>::new();
    sponge.update(&input);
    let start = sponge.finalize();
    let mut out = [0; BYTES];
    measure(iterations, || {
        super::squeeze::<SECURITY, BYTES, WIDTH>(&start, &mut out);
    });
    let mut expected = [0; BYTES];
    Shake::<SECURITY>::digest(&input, &mut expected);
    assert_eq!(out, expected);
    hex::encode(blake3::hash(&out).as_bytes())
}

fn hex_decode(iterations: usize) -> String {
    let bytes = super::input(1 << 20);
    let digits = hex::encode(&bytes);
    let mut out = vec![0; bytes.len()];
    measure(iterations, || {
        black_box(hex::decode_to_slice(
            black_box(&digits),
            black_box(&mut out),
        ))
        .unwrap();
    });
    assert_eq!(out, bytes);
    hex::encode(blake3::hash(&out).as_bytes())
}

fn word_encode(iterations: usize) -> String {
    let reference = Reference::Full(hex::Digest32::new([0x5a; 32]));
    let mut out = [0; word_id::MAX_ENCODED_LEN];
    let mut len = 0;
    measure(iterations, || {
        len = black_box(reference.encode(black_box(&mut out))).unwrap();
    });
    assert_eq!(word_id::decode(&out[..len]), Ok(reference));
    hex::encode(blake3::hash(&out[..len]).as_bytes())
}

fn word_decode(iterations: usize) -> String {
    let reference = Reference::Full(hex::Digest32::new([0x5a; 32]));
    let text = reference.to_text().unwrap();
    let mut result = reference;
    measure(iterations, || {
        result = black_box(word_id::decode(black_box(text.as_bytes()))).unwrap();
    });
    assert_eq!(result, reference);
    hex::encode(blake3::hash(result.to_text().unwrap().as_bytes()).as_bytes())
}

fn multiset(iterations: usize) -> String {
    let data = super::input(1024 * 32);
    let members = data.as_chunks::<32>().0;
    let mut sum = Multiset256::default();
    measure(iterations, || {
        sum = Multiset256::default();
        for &member in black_box(members) {
            sum.insert(member).unwrap();
        }
        black_box(&sum);
    });
    assert_eq!(sum.population(), 1024);
    hex::encode(sum.sum())
}

type Workload = (&'static str, usize, fn(usize) -> String);

const ROWS: &[Workload] = &[
    ("empty", 0, |n| {
        measure(n, || {});
        String::from("empty")
    }),
    ("hex-slice-1MiB", 16, hex_decode),
    ("word-encode", 16384, word_encode),
    ("word-decode", 16384, word_decode),
    ("multiset-insert-1024", 1024, multiset),
    ("shake256-136-1", 16384, shake::<256, 136, 1>),
    ("shake128-168-3", 16384, shake::<128, 168, 3>),
    ("shake256-128-128", 16384, shake::<256, 128, 128>),
    ("shake256-3072-1", 1024, shake::<256, 3072, 1>),
    ("shake128-3072-3", 1024, shake::<128, 3072, 3>),
    ("shake256-3072-8", 1024, shake::<256, 3072, 8>),
    ("shake256-3072-128", 1024, shake::<256, 3072, 128>),
    ("shake128-3072-3072", 1024, shake::<128, 3072, 3072>),
    ("shake256-3072-3072", 1024, shake::<256, 3072, 3072>),
];

pub(super) fn collect_row(
    exe: &Path,
    directory: &Path,
    label: &str,
    args: &[OsString],
) -> ([u64; 3], String) {
    let mut counts = [0; 3];
    let mut expected = None;
    for (index, count) in counts.iter_mut().enumerate() {
        let dir = directory.join(format!("{label}-{index}"));
        *count = collect_instructions(exe, args, &dir)
            .expect("complete counter receipt")
            .instructions;
        let witness = std::fs::read_to_string(dir.join("workload.stdout")).expect("sample witness");
        assert_eq!(&witness, expected.get_or_insert_with(|| witness.clone()));
    }
    (counts, expected.expect("three retained samples"))
}

fn collect(directory: &Path) {
    let exe = env::current_exe().expect("benchmark executable");
    std::fs::create_dir(directory).expect("new output directory");
    println!("workload,iterations,instructions_0,instructions_1,instructions_2,witness");
    for &(name, iterations, _) in ROWS {
        let args = ["--hash-instruction-sample".into(), name.into()];
        let ([a, b, c], witness) = collect_row(&exe, directory, name, &args);
        println!("{name},{iterations},{a},{b},{c},{}", witness.trim());
    }
}

pub(super) fn dispatch() -> bool {
    let args: Vec<_> = env::args().skip(1).filter(|arg| arg != "--bench").collect();
    match args.as_slice() {
        [command, output] if command == "--hash-instructions" => collect(Path::new(output)),
        [command, row] if command == "--hash-instruction-sample" => {
            let &(_, iterations, run) = ROWS
                .iter()
                .find(|(name, _, _)| name == row)
                .expect("known workload");
            println!("{}", run(iterations));
        }
        _ => return super::blake3_instructions::dispatch(&args),
    }
    true
}
