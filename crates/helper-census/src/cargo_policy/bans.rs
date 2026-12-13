// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The packages the native homes replaced, banned on every edge.
//!
//! [`BANNED`] is the complete removed dependency inventory. Every name in it
//! is refused on runtime, build, dev and transitive edges in every
//! git-tracked `Cargo.lock`, an excluded fixture's lock included, and each
//! failure names the lockfile. An independent scan reads every git-tracked
//! `Cargo.toml` and every manifest the root workspace declares, members not
//! yet added to git and excluded workspaces before they have a lock included,
//! and refuses a banned package declared under any alias, in any dependency,
//! target, workspace, `[patch]` or `[replace]` table. The fuzz lock's approved
//! native build closure is accepted only for the exact bytes whose locked graph
//! the fuzz isolation policy validated; overrides and alternate sources never
//! inherit it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::Glob;
use super::evidence::{Error, Evidence, TomlTable, with_basename};
use crate::toml::Value;

/// Package name and the first-party replacement that took over its job.
pub(super) const BANNED: &[(&str, &str)] = &[
    (
        "sha2",
        "purrdf_hash::sha2 (native one-shot, streaming, and batch SHA-2)",
    ),
    (
        "twox-hash",
        "purrdf_hash::xxh64 (seeded one-shot and streaming XXH64)",
    ),
    (
        "visual-hashing",
        "purrdf_lex::visual_fingerprint (admitted native rendering over shared BLAKE3)",
    ),
    (
        "structured-zstd",
        "purrdf_zstd (shared native frame codec and FastCOVER trainer)",
    ),
    (
        "hashbrown",
        "purrdf_core::hash::table (shared native probes and transactional growth)",
    ),
    (
        "petgraph",
        "purrdf_core::graph::tarjan_scc (the first-party iterative Tarjan SCC)",
    ),
    (
        "thiserror",
        "plain error types and std::error::Error implementations",
    ),
    (
        "thiserror-impl",
        "plain error types and std::error::Error implementations (thiserror macro backend)",
    ),
    (
        "tempfile",
        "purrdf_testkit::{TempDir, NamedTempFile} (temp_dir!/temp_file!, for_unit_test)",
    ),
    (
        "insta",
        "purrdf_testkit::assert_golden! (byte-exact checked-in goldens)",
    ),
    (
        "console",
        "purrdf_testkit::assert_golden! (no interactive snapshot UI)",
    ),
    (
        "encode_unicode",
        "purrdf_testkit::assert_golden! (no terminal Unicode encoder)",
    ),
    (
        "similar",
        "purrdf_testkit::assert_golden! (no snapshot diff engine)",
    ),
    (
        "pretty_assertions",
        "ordinary Rust assertions and purrdf_testkit goldens",
    ),
    (
        "diff",
        "ordinary Rust assertions (no assertion diff engine)",
    ),
    (
        "yansi",
        "ordinary Rust assertions (no coloured assertion output)",
    ),
    (
        "proptest",
        "purrdf_testkit::prop (the choice-sequence property harness, prop_test!)",
    ),
    (
        "rand",
        "purrdf_testkit::prop's in-house SplitMix64/xoshiro256** stream",
    ),
    (
        "rand_chacha",
        "purrdf_testkit::prop's in-house SplitMix64/xoshiro256** stream",
    ),
    (
        "rand_xorshift",
        "purrdf_testkit::prop's in-house SplitMix64/xoshiro256** stream",
    ),
    (
        "rand_core",
        "purrdf_testkit::prop's in-house SplitMix64/xoshiro256** stream (old signature optional edge also left)",
    ),
    (
        "ppv-lite86",
        "purrdf_testkit::prop's in-house SplitMix64/xoshiro256** stream",
    ),
    (
        "unarray",
        "purrdf_testkit::prop (no array strategies are needed)",
    ),
    (
        "rusty-fork",
        "purrdf_testkit::prop (cases run in-process under catch_unwind)",
    ),
    (
        "wait-timeout",
        "purrdf_testkit::prop (cases run in-process under catch_unwind)",
    ),
    (
        "quick-error",
        "purrdf_testkit::prop (cases run in-process under catch_unwind)",
    ),
    (
        "fnv",
        "purrdf_testkit::prop (cases run in-process under catch_unwind)",
    ),
    (
        "bit-set",
        "purrdf_testkit::prop (no bit-set strategies are needed)",
    ),
    (
        "bit-vec",
        "purrdf_testkit::prop (no bit-set strategies are needed)",
    ),
    (
        "datatest-stable",
        "purrdf_testkit::harness fed by purrdf_sparql_conformance::paths::suite_manifests",
    ),
    (
        "camino",
        "std::path (case names are the UTF-8-checked, /-joined relative path)",
    ),
    (
        "libtest-mimic",
        "purrdf_testkit::harness (the libtest-compatible harness = false runner)",
    ),
    (
        "escape8259",
        "purrdf_testkit::harness (the libtest-compatible harness = false runner)",
    ),
    (
        "fancy-regex",
        "purrdf_sparql_conformance::paths::suite_manifests (an exact file-name match)",
    ),
    (
        "boon",
        "purrdf-jsonschema (native JSON Schema 2020-12, 2019-09 and draft-07 validation)",
    ),
    (
        "appendlist",
        "purrdf-jsonschema (compiled subschemas live in one arena)",
    ),
    (
        "fluent-uri",
        "purrdf-iri (the workspace's one RFC 3986 resolver)",
    ),
    (
        "borrow-or-share",
        "purrdf-iri (the workspace's one RFC 3986 resolver)",
    ),
    (
        "ref-cast",
        "purrdf-iri (the workspace's one RFC 3986 resolver)",
    ),
    (
        "ref-cast-impl",
        "purrdf-iri (the workspace's one RFC 3986 resolver)",
    ),
    (
        "base64",
        "purrdf-jsonschema (the draft-07 contentEncoding check decodes RFC 4648 base64 in-house)",
    ),
    (
        "url",
        "purrdf-iri (RFC 3986/3987 parsing and reference resolution)",
    ),
    (
        "form_urlencoded",
        "purrdf-iri (RFC 3986/3987 parsing and reference resolution)",
    ),
    (
        "percent-encoding",
        "purrdf-iri (RFC 3986/3987 parsing and reference resolution)",
    ),
    (
        "idna",
        "purrdf-iri (RFC 3987 IRIs carry Unicode hosts without IDNA mapping)",
    ),
    (
        "idna_adapter",
        "purrdf-iri (RFC 3987 IRIs carry Unicode hosts without IDNA mapping)",
    ),
    (
        "utf8_iter",
        "purrdf-iri (RFC 3987 IRIs carry Unicode hosts without IDNA mapping)",
    ),
    (
        "icu_collections",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "icu_locale_core",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "icu_normalizer",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "icu_normalizer_data",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "icu_properties",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "icu_properties_data",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "icu_provider",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "litemap",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "potential_utf",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "tinystr",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "writeable",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "yoke",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "yoke-derive",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "zerofrom",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "zerofrom-derive",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "zerotrie",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "zerovec",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "zerovec-derive",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "stable_deref_trait",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "displaydoc",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "synstructure",
        "purrdf-iri (no Unicode normalization on the IRI path)",
    ),
    (
        "wasm-bindgen-test",
        "purrdf_testkit::harness run on wasm32 by scripts/wasm-test-runner.sh",
    ),
    (
        "js-sys",
        "direct wasm-bindgen imports of Date.now and Math.random",
    ),
    (
        "wasm-bindgen-test-macro",
        "purrdf_testkit::harness_main! (cases named by their functions)",
    ),
    (
        "wasm-bindgen-test-shared",
        "purrdf_testkit::harness run on wasm32 by scripts/wasm-test-runner.sh",
    ),
    (
        "wasm-bindgen-futures",
        "purrdf_testkit::harness (wasm32 cases run synchronously)",
    ),
    (
        "async-trait",
        "purrdf_testkit::harness (wasm32 cases run synchronously)",
    ),
    (
        "scoped-tls",
        "purrdf_testkit::harness (wasm32 cases run synchronously)",
    ),
    (
        "minicov",
        "purrdf_testkit::harness (no coverage hook in the wasm32 test binaries)",
    ),
    (
        "nu-ansi-term",
        "purrdf_testkit::harness (libtest's own ANSI colour codes)",
    ),
    (
        "futures-util",
        "js-sys with default-features = false (its `std` feature pulled it in)",
    ),
    (
        "futures-core",
        "js-sys with default-features = false (its `std` feature pulled it in)",
    ),
    (
        "futures-task",
        "js-sys with default-features = false (its `std` feature pulled it in)",
    ),
    (
        "pin-project-lite",
        "js-sys with default-features = false (its `std` feature pulled it in)",
    ),
    (
        "slab",
        "js-sys with default-features = false (its `std` feature pulled it in)",
    ),
    (
        "blake3",
        "purrdf_hash::blake3 (native streaming and caller-scheduled subtrees)",
    ),
    ("arrayref", "native BLAKE3 fixed-size array views"),
    ("arrayvec", "native BLAKE3 fixed-capacity tree stack"),
    (
        "constant_time_eq",
        "native unkeyed BLAKE3 content identities",
    ),
    (
        "cc",
        "Rust intrinsics for native hashing (no C or assembler build)",
    ),
    ("find-msvc-tools", "native Rust hashing kernels"),
    (
        "shlex",
        "native Rust hashing kernels (old cc build closure)",
    ),
    ("md-5", "purrdf_hash::md5 (RFC 1321)"),
    (
        "hex",
        "purrdf_hash::hex (base16 in either case, rendering and reading, and the Digest32 value)",
    ),
    ("sha1", "purrdf_hash::sha1 (FIPS 180-4)"),
    ("sha3", "purrdf_hash::sha3 (FIPS 202)"),
    (
        "keccak",
        "purrdf_hash::sha3::keccak_f1600 (FIPS 202 Keccak-f[1600])",
    ),
    ("ahash", "purrdf_hash::fixed::FixedHasher"),
    (
        "allocator-api2",
        "purrdf_core::hash::table (native global allocator)",
    ),
    (
        "foldhash",
        "purrdf_hash::fixed::FixedHasher (old hashbrown 0.15 closure)",
    ),
    (
        "version_check",
        "const and build-time declarations (old ahash/generic-array version probe)",
    ),
    (
        "aes",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "aes-gcm",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "aes-gcm-siv",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "ghash",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "polyval",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "aead",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "cipher",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "ctr",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "universal-hash",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "inout",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "crypto-common",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "hybrid-array",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "typenum",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "block-buffer",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "cpubits",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "cpufeatures",
        "purrdf_aes (AES-256-GCM, AES-256-GCM-SIV and the closure of the old crates)",
    ),
    (
        "cmov",
        "purrdf_ed25519::constant_time_eq (the one comparison)",
    ),
    (
        "ctutils",
        "purrdf_ed25519::constant_time_eq (the one comparison)",
    ),
    (
        "generic-array",
        "RustCrypto 0.11 hybrid-array-backed traits",
    ),
    (
        "opaque-debug",
        "current RustCrypto GHash/POLYVAL implementation",
    ),
    (
        "pkcs8",
        "purrdf-ed25519 raw 32-byte keys (no PKCS#8 import path)",
    ),
    (
        "spki",
        "purrdf-ed25519 raw 32-byte keys (no SPKI import path)",
    ),
    (
        "der",
        "purrdf-ed25519 raw 32-byte keys (no DER import path)",
    ),
    (
        "base64ct",
        "purrdf-ed25519 raw 32-byte keys (no SPKI closure)",
    ),
    (
        "ed25519-dalek",
        "purrdf-ed25519 (RFC 8032 signing and strict cofactorless verification)",
    ),
    (
        "curve25519-dalek",
        "purrdf-ed25519 (radix-2^51 field and Edwards point arithmetic)",
    ),
    (
        "curve25519-dalek-derive",
        "purrdf-ed25519 (no SIMD backend macros)",
    ),
    (
        "fiat-crypto",
        "purrdf-ed25519 (radix-2^51 field arithmetic)",
    ),
    ("ed25519", "purrdf_ed25519::Signature"),
    (
        "signature",
        "purrdf_ed25519 inherent sign and verify_strict (no signer/verifier traits)",
    ),
    (
        "subtle",
        "purrdf-ed25519 masked selection (no constant-time helper crate)",
    ),
    (
        "zeroize",
        "purrdf_ed25519::SigningKey overwrites its secrets on drop",
    ),
    ("rustc_version", "purrdf-ed25519 (no build script)"),
    (
        "semver",
        "purrdf-ed25519 (no build script; old rustc_version closure)",
    ),
    (
        "libm",
        "current num-traits configuration and purrdf_testkit wasm harness",
    ),
    (
        "wasi",
        "purrdf_testkit::rng (old getrandom 0.2 target closure)",
    ),
    (
        "filetime",
        "std::fs::File::set_times (purrdf-gts restores file and directory mtimes)",
    ),
    (
        "memmap2",
        "purrdf_cli::mmap::Mmap (read-only mmap/munmap through libc)",
    ),
    (
        "rustix",
        "purrdf_cli::mmap (memfd_create and fcntl F_ADD_SEALS/F_GET_SEALS through libc)",
    ),
    (
        "linux-raw-sys",
        "purrdf_cli::mmap (libc system-call bindings)",
    ),
    (
        "errno",
        "std::io::Error::last_os_error (in purrdf_cli::mmap)",
    ),
    (
        "bitflags",
        "plain libc::c_int seal masks (in purrdf_cli::mmap)",
    ),
    (
        "smallvec",
        "purrdf_core::SmallVec (an in-house small-vector type)",
    ),
    (
        "flate2",
        "purrdf-deflate (native RFC 1951 DEFLATE and RFC 1952 gzip)",
    ),
    (
        "miniz_oxide",
        "purrdf-deflate (native RFC 1951 DEFLATE and RFC 1952 gzip)",
    ),
    (
        "adler2",
        "purrdf-deflate (gzip carries no Adler-32; no zlib framing is used)",
    ),
    (
        "simd-adler32",
        "purrdf-deflate (gzip carries no Adler-32; no zlib framing is used)",
    ),
    (
        "crc32fast",
        "purrdf_hash::crc32 (CRC-32/ISO-HDLC with pclmulqdq and Armv8 CRC32 paths)",
    ),
    (
        "csv",
        "purrdf_core::csv (the W3C CSVW dialect reader/writer)",
    ),
    (
        "csv-core",
        "purrdf_core::csv (the W3C CSVW dialect reader/writer)",
    ),
    (
        "time",
        "purrdf_xsd::rfc3339 (RFC 3339 §5.6-5.8 parsed and formatted directly)",
    ),
    (
        "time-core",
        "purrdf_xsd::rfc3339 (RFC 3339 §5.6-5.8 parsed and formatted directly)",
    ),
    (
        "time-macros",
        "purrdf_xsd::rfc3339 (RFC 3339 §5.6-5.8 parsed and formatted directly)",
    ),
    (
        "deranged",
        "purrdf_xsd::rfc3339 (RFC 3339 §5.6-5.8 parsed and formatted directly)",
    ),
    (
        "num-conv",
        "purrdf_xsd::rfc3339 (RFC 3339 §5.6-5.8 parsed and formatted directly)",
    ),
    (
        "powerfmt",
        "purrdf_xsd::rfc3339 (RFC 3339 §5.6-5.8 parsed and formatted directly)",
    ),
    (
        "caseless",
        "purrdf_text::unicode::case_fold (CaseFolding.txt C + F)",
    ),
    (
        "unicode-normalization",
        "purrdf_lex::unicode::{nfd, nfc, nfkd, nfkc} (UAX 15)",
    ),
    (
        "unicode-segmentation",
        "purrdf_text::unicode::{word_bounds, word_indices} (UAX 29)",
    ),
    (
        "tinyvec",
        "purrdf_lex::unicode (no inline-buffer crate is needed)",
    ),
    (
        "tinyvec_macros",
        "purrdf_lex::unicode (no inline-buffer crate is needed)",
    ),
    (
        "criterion",
        "purrdf_testkit::bench (warm-up, flat sampling, median/MAD with a seeded bootstrap interval, baselines, estimates.json)",
    ),
    (
        "criterion-plot",
        "purrdf_testkit::bench (no plots are drawn)",
    ),
    (
        "anes",
        "purrdf_testkit::bench (plain console lines, no terminal control sequences)",
    ),
    ("is-terminal", "std::io::IsTerminal"),
    (
        "hermit-abi",
        "std::io::IsTerminal (old is-terminal closure)",
    ),
    (
        "cast",
        "purrdf_testkit::bench::stats (plain numeric conversions)",
    ),
    (
        "num-traits",
        "purrdf_testkit::bench::stats (f64 statistics without numeric traits)",
    ),
    (
        "autocfg",
        "purrdf_testkit::bench::stats (old num-traits build probe)",
    ),
    ("itertools", "purrdf_testkit::bench (std iterators)"),
    (
        "oorandom",
        "purrdf_testkit::bench::stats (the bootstrap draws from purrdf_testkit::rng, seeded through purrdf_hash::mix)",
    ),
    ("tinytemplate", "purrdf_testkit::bench (no HTML report)"),
    (
        "walkdir",
        "purrdf_testkit::bench::store (one fixed path per record)",
    ),
    (
        "same-file",
        "purrdf_testkit::bench::store (one fixed path per record)",
    ),
    (
        "winapi-util",
        "purrdf_testkit::bench::store (old walkdir closure)",
    ),
    (
        "ciborium",
        "purrdf_lex::cbor (RFC 8949 encode, canonical encode and bounded decode)",
    ),
    (
        "ciborium-io",
        "purrdf_lex::cbor (std::io::Read and Write directly)",
    ),
    (
        "ciborium-ll",
        "purrdf_lex::cbor::head (the data-item head reader and writer)",
    ),
    (
        "half",
        "purrdf_lex::cbor (binary16 encode and decode by bit pattern)",
    ),
    (
        "crunchy",
        "purrdf_lex::cbor (no unrolled float conversion helper)",
    ),
    (
        "zerocopy",
        "purrdf_lex::cbor (f16/f32/f64 bit conversions through std to_bits/from_bits)",
    ),
    (
        "zerocopy-derive",
        "purrdf_lex::cbor (no byte-reinterpretation derives)",
    ),
    (
        "serde_json",
        "purrdf_lex::json (the RFC 8259 reader, lexeme-keeping value and deterministic writer)",
    ),
    (
        "serde_yaml_ng",
        "purrdf_lex::yaml (the YAML 1.2 core-schema reader and writer)",
    ),
    ("roxmltree", "purrdf_lex::xml (the XML 1.0 reader)"),
    (
        "serde",
        "hand-written to_json/from_json over purrdf_lex::json::Value",
    ),
    (
        "serde_core",
        "hand-written to_json/from_json over purrdf_lex::json::Value",
    ),
    (
        "serde_derive",
        "hand-written to_json/from_json over purrdf_lex::json::Value",
    ),
    (
        "itoa",
        "purrdf_lex::json::Number (integers keep their decimal lexeme)",
    ),
    (
        "ryu",
        "purrdf_lex::json::Number::from_f64 (shortest round-trip binary64 lexeme)",
    ),
    (
        "zmij",
        "purrdf_lex::json::Number::from_f64 (shortest round-trip binary64 lexeme)",
    ),
    (
        "unsafe-libyaml",
        "purrdf_lex::yaml (the YAML 1.2 core-schema reader and writer)",
    ),
    (
        "indexmap",
        "purrdf_lex::json::Object (members in document order)",
    ),
    (
        "equivalent",
        "purrdf_lex::json::Object (members in document order)",
    ),
    (
        "rayon",
        "purrdf_par (the pool, chunk plans, join and the ordered sort)",
    ),
    (
        "rayon-core",
        "purrdf_par (the pool, chunk plans, join and the ordered sort)",
    ),
    (
        "crossbeam-deque",
        "purrdf_par (the pool, chunk plans, join and the ordered sort)",
    ),
    (
        "crossbeam-epoch",
        "purrdf_par (the pool, chunk plans, join and the ordered sort)",
    ),
    (
        "crossbeam-utils",
        "purrdf_par (the pool, chunk plans, join and the ordered sort)",
    ),
    (
        "either",
        "purrdf_par (the pool, chunk plans, join and the ordered sort)",
    ),
    (
        "anstream",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "anstyle",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "anstyle-parse",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "anstyle-query",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "anstyle-wincon",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "clap",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "clap_builder",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "clap_derive",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "clap_lex",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "colorchoice",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "is_terminal_polyfill",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "once_cell_polyfill",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "strsim",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "utf8parse",
        "purrdf-args in-house command-line parser (crates/args)",
    ),
    (
        "regex",
        "purrdf_regex (Unicode pattern parser and matching engines)",
    ),
    (
        "regex-syntax",
        "purrdf_regex (Unicode pattern parser and matching engines)",
    ),
    (
        "regex-automata",
        "purrdf_regex (Unicode pattern parser and matching engines)",
    ),
    ("memchr", "purrdf_lex::scan::find_byte / find_byte2"),
];

/// The isolated fuzz workspace's lock.
pub(super) const FUZZ_LOCK: &str = "crates/gts/fuzz/Cargo.lock";
/// Banned packages the fuzz lock's validated native build closure may hold.
pub(super) const FUZZ_BANS: [&str; 3] = ["cc", "find-msvc-tools", "shlex"];
/// Packages only the fuzz lock may hold.
pub(super) const FUZZ_ONLY: [&str; 3] = ["arbitrary", "jobserver", "libfuzzer-sys"];
const DEP_TABLE_KEYS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// The replacement recorded for a banned package.
pub(super) fn replacement(name: &str) -> Option<&'static str> {
    BANNED
        .iter()
        .find(|(banned, _)| *banned == name)
        .map(|(_, replacement)| *replacement)
}

fn banned(name: &str) -> bool {
    replacement(name).is_some()
}

/// The value of a `KEY = "value"` line, exactly as Cargo writes lock lines.
fn quoted<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.strip_prefix(key)?
        .strip_prefix(" = \"")?
        .strip_suffix('"')
}

/// Banned names on any `name = "…"` line of a lock, `[[patch.unused]]`
/// blocks included.
fn any_edge_offenders(lock: &str) -> BTreeSet<&str> {
    lock.lines()
        .filter_map(|line| quoted(line, "name"))
        .filter(|name| banned(name))
        .collect()
}

/// Banned names behind a `replace = "name:version"` key or inside a
/// `[[patch.unused]]` block: an override that keeps the name but redirects
/// its source. Checked on top of [`any_edge_offenders`] so narrowing that scan
/// to `[[package]]` tables cannot drop this coverage.
fn substitution_offenders(lock: &str) -> BTreeSet<&str> {
    let mut names = BTreeSet::new();
    let mut in_patch = false;
    for line in lock.lines() {
        if line.starts_with("[[") {
            in_patch = line == "[[patch.unused]]";
            continue;
        }
        if let Some(target) = line
            .strip_prefix("replace = \"")
            .and_then(|rest| rest.split_once(':'))
            && !target.0.contains('"')
            && banned(target.0)
        {
            names.insert(target.0);
        }
        if in_patch {
            names.extend(quoted(line, "name").filter(|name| banned(name)));
        }
    }
    names
}

pub(super) fn string<'a>(table: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a str> {
    match table.get(key) {
        Some(Value::Str(text)) => Some(text),
        _ => None,
    }
}

fn tables(value: Option<&Value>) -> impl Iterator<Item = &BTreeMap<String, Value>> {
    let items: &[Value] = match value {
        Some(Value::Array(items)) => items,
        _ => &[],
    };
    items.iter().filter_map(|item| match item {
        Value::Table(table) => Some(table),
        _ => None,
    })
}

fn table(value: Option<&Value>) -> Option<&BTreeMap<String, Value>> {
    match value {
        Some(Value::Table(table)) => Some(table),
        _ => None,
    }
}

/// The failures of one lock, each naming `display`.
pub(super) fn lock_failures(
    display: &str,
    text: &str,
    lock: &TomlTable,
    fuzz_receipt: Option<&str>,
) -> Vec<String> {
    let locked: BTreeSet<&str> = tables(lock.get("package"))
        .filter_map(|package| string(package, "name"))
        .collect();
    let mut any_edge = any_edge_offenders(text);
    any_edge.extend(
        FUZZ_BANS
            .iter()
            .copied()
            .filter(|name| locked.contains(name)),
    );
    let mut substituted: BTreeSet<&str> =
        table(lock.get("patch")).map_or_else(BTreeSet::new, |patch| {
            tables(patch.get("unused"))
                .filter_map(|package| string(package, "name"))
                .collect()
        });
    substituted.extend(
        tables(lock.get("package"))
            .filter_map(|package| string(package, "replace"))
            .map(|replace| replace.split_once(':').map_or(replace, |(name, _)| name)),
    );
    let mut substitution = substitution_offenders(text);
    substitution.extend(
        FUZZ_BANS
            .iter()
            .copied()
            .filter(|name| substituted.contains(name)),
    );
    let mut failures = Vec::new();
    if display == FUZZ_LOCK {
        if let Some(receipt) = fuzz_receipt {
            if text == receipt {
                for name in FUZZ_BANS {
                    any_edge.remove(name);
                }
            } else {
                failures.push(format!(
                    "FAIL: {FUZZ_LOCK} changed after locked graph validation"
                ));
            }
        }
    } else {
        for name in FUZZ_ONLY.iter().filter(|name| locked.contains(*name)) {
            failures.push(format!(
                "FAIL: fuzz-only package `{name}` is outside {FUZZ_LOCK}: {display}"
            ));
        }
    }
    let every: BTreeSet<&str> = any_edge.union(&substitution).copied().collect();
    for name in every {
        let replaced = replacement(name).unwrap_or_default();
        if any_edge.contains(name) {
            failures.push(format!(
                "FAIL: `{name}` is back in {display}; it was replaced by {replaced} and must not be \
                 reintroduced through any runtime, build, or test edge"
            ));
        } else {
            failures.push(format!(
                "FAIL: `{name}` reappears via a patch/replace override in {display} with no plain \
                 resolved entry; it was replaced by {replaced} and must not be reintroduced under any source"
            ));
        }
    }
    failures
}

/// Every real package name a dependency table declares: an alias's
/// `package` value, otherwise its key. An inherited entry
/// (`name.workspace = true`) names the package its workspace declaration
/// does, which the `[workspace.dependencies]` scan of the owning manifest
/// already judges, so it adds none here.
fn declared_names(dependencies: Option<&Value>, names: &mut BTreeSet<String>) {
    for (alias, declaration) in table(dependencies).into_iter().flatten() {
        let package = match declaration {
            Value::Table(fields) if fields.get("workspace") == Some(&Value::Bool(true)) => continue,
            Value::Table(fields) => string(fields, "package").unwrap_or(alias),
            _ => alias,
        };
        names.insert(package.to_owned());
    }
}

/// Every package a manifest declares directly, in any dependency table and
/// under any `[target.'cfg(…)']` gate.
fn direct_dependency_names(manifest: &TomlTable) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for key in DEP_TABLE_KEYS {
        declared_names(manifest.get(key), &mut names);
    }
    for gated in table(manifest.get("target"))
        .into_iter()
        .flat_map(BTreeMap::values)
    {
        if let Value::Table(gated) = gated {
            for key in DEP_TABLE_KEYS {
                declared_names(gated.get(key), &mut names);
            }
        }
    }
    names
}

/// The package name of a `[replace]` key: `name:version`, or a source
/// qualified package ID such as `https://host/path#name@version`.
fn replace_key_name(key: &str) -> &str {
    if let Some((_, fragment)) = key.rsplit_once('#') {
        return fragment.split_once('@').map_or(fragment, |(name, _)| name);
    }
    key.split_once(':').map_or(key, |(name, _)| name)
}

/// Every package a manifest's `[patch]` and `[replace]` tables name.
fn manifest_override_names(manifest: &TomlTable) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for patches in table(manifest.get("patch"))
        .into_iter()
        .flat_map(BTreeMap::values)
    {
        declared_names(Some(patches), &mut names);
    }
    for (key, declaration) in table(manifest.get("replace")).into_iter().flatten() {
        names.insert(replace_key_name(key).to_owned());
        if let Value::Table(fields) = declaration
            && let Some(package) = string(fields, "package")
        {
            names.insert(package.to_owned());
        }
    }
    names
}

/// (banned names in `[workspace.dependencies]`, banned names declared
/// anywhere else) under the ban predicate `is_banned`.
fn manifest_banned_declarations(
    manifest: &TomlTable,
    is_banned: impl Fn(&str) -> bool,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut workspace = BTreeSet::new();
    declared_names(
        table(manifest.get("workspace")).and_then(|table| table.get("dependencies")),
        &mut workspace,
    );
    let mut declared = direct_dependency_names(manifest);
    declared.extend(manifest_override_names(manifest));
    workspace.retain(|name| is_banned(name));
    declared.retain(|name| is_banned(name));
    (workspace, declared)
}

/// Normalize a POSIX path: drop `.` components and fold `a/..`.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// The manifest path of a crate directory, `.` and trailing `.` folded.
fn manifest_path_for(directory: &str) -> String {
    let normalized = normalize(directory);
    if normalized == "." {
        "Cargo.toml".to_owned()
    } else {
        format!("{normalized}/Cargo.toml")
    }
}

/// The directories under `root` matching a `/`-separated glob `pattern`.
fn expand(root: &Path, pattern: &str) -> Result<Vec<String>, Error> {
    let mut found = vec![String::new()];
    for component in pattern
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
    {
        let mut next = Vec::new();
        let wild = component.contains(['*', '?', '[']);
        let glob = if wild {
            Some(Glob::new(component)?)
        } else {
            None
        };
        for base in &found {
            let join = |name: &str| {
                if base.is_empty() {
                    name.to_owned()
                } else {
                    format!("{base}/{name}")
                }
            };
            let Some(glob) = &glob else {
                next.push(join(component));
                continue;
            };
            let directory = root.join(base);
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(cause)
                    if matches!(
                        cause.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(cause) => {
                    return Err(Error::Read {
                        path: directory,
                        cause,
                    });
                }
            };
            let mut names = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|cause| Error::Read {
                    path: directory.clone(),
                    cause,
                })?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if glob.matches(&name)? {
                    names.push(name);
                }
            }
            names.sort();
            next.extend(names.iter().map(|name| join(name)));
        }
        found = next;
    }
    Ok(found)
}

/// The manifests one `[workspace]` table's `members` name, relative to the
/// directory `base` that owns the table. A glob member names whatever is on
/// disk.
fn declared_member_manifests(
    root: &Path,
    base: &str,
    workspace: Option<&BTreeMap<String, Value>>,
) -> Result<BTreeSet<String>, Error> {
    let mut manifests = BTreeSet::new();
    let members: &[Value] = match workspace.and_then(|table| table.get("members")) {
        Some(Value::Array(members)) => members,
        _ => &[],
    };
    for entry in members {
        let Value::Str(entry) = entry else { continue };
        let relative = normalize(&if base.is_empty() {
            entry.clone()
        } else {
            format!("{base}/{entry}")
        });
        if entry.contains(['*', '?', '[']) {
            for directory in expand(root, &relative)? {
                if root.join(&directory).join("Cargo.toml").is_file() {
                    manifests.insert(format!("{directory}/Cargo.toml"));
                }
            }
        } else {
            manifests.insert(manifest_path_for(&relative));
        }
    }
    Ok(manifests)
}

/// The manifests the root declares, directly or through an excluded root's
/// own `[workspace]` table. This half does not depend on git, so a member
/// not yet added is still scanned.
fn declared_manifests(evidence: &mut Evidence) -> Result<BTreeSet<String>, Error> {
    let root_manifest = evidence.manifest("Cargo.toml")?;
    let workspace = table(root_manifest.get("workspace"));
    let root = evidence.root().to_owned();
    let mut manifests = BTreeSet::from(["Cargo.toml".to_owned()]);
    manifests.extend(declared_member_manifests(&root, "", workspace)?);
    let excluded: &[Value] = match workspace.and_then(|table| table.get("exclude")) {
        Some(Value::Array(items)) => items,
        _ => &[],
    };
    for excluded in excluded {
        let Value::Str(excluded) = excluded else {
            continue;
        };
        let manifest = manifest_path_for(excluded);
        if !root.join(&manifest).is_file() {
            // An excluded directory may hold no crate at all; nothing to ban.
            continue;
        }
        let document = evidence.manifest(&manifest)?;
        manifests.insert(manifest);
        manifests.extend(declared_member_manifests(
            &root,
            &normalize(excluded),
            table(document.get("workspace")),
        )?);
    }
    Ok(manifests)
}

/// Every first-party manifest the direct scan reads: the git-tracked ones and
/// the declared ones, a union so neither derivation can narrow the scan.
pub(super) fn first_party_manifests(evidence: &mut Evidence) -> Result<Vec<String>, Error> {
    let tracked = evidence.tracked()?;
    let mut manifests: BTreeSet<String> =
        with_basename(tracked.iter().map(String::as_str), "Cargo.toml")
            .into_iter()
            .collect();
    manifests.extend(declared_manifests(evidence)?);
    let root = evidence.root().to_owned();
    Ok(manifests
        .into_iter()
        .filter(|path| root.join(path).is_file())
        .collect())
}

/// The failures of the direct manifest scan, and the manifests it read.
pub(super) fn manifest_failures(
    evidence: &mut Evidence,
) -> Result<(Vec<String>, Vec<String>), Error> {
    let manifests = first_party_manifests(evidence)?;
    let mut offenders: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in &manifests {
        let manifest = evidence.manifest(path)?;
        let (workspace, declared) = manifest_banned_declarations(&manifest, banned);
        for name in workspace {
            offenders
                .entry(name)
                .or_default()
                .push(format!("{path} [workspace.dependencies]"));
        }
        for name in declared {
            offenders.entry(name).or_default().push(path.clone());
        }
    }
    let failures = offenders
        .iter()
        .map(|(name, files)| {
            format!(
                "FAIL: `{name}` is a direct dependency of {}; it was replaced by {} and must not be \
                 reintroduced as a first-party edge",
                files.join(", "),
                replacement(name).unwrap_or_default()
            )
        })
        .collect();
    Ok((failures, manifests))
}

/// Workspace roots that carry no lock: the clean-room oracle template declares
/// no dependency and is never built in place, so Cargo never writes its lock.
const LOCKLESS_WORKSPACE_ROOTS: &[&str] = &["scripts/cleanroom/oracle_template/Cargo.toml"];

/// Each workspace root in `roots` must have its sibling `Cargo.lock` in
/// `locks`, unless it is a named lockless root. A lock lost from the tracked
/// listing, or discovery that narrowed, then fails even when every package in
/// the lost lock also appears in another lock.
fn lock_pairing_failures(roots: &[&str], locks: &[String], lockless: &[&str]) -> Vec<String> {
    roots
        .iter()
        .filter(|manifest| !lockless.contains(manifest))
        .filter_map(|manifest| {
            let lock = manifest
                .strip_suffix("Cargo.toml")
                .map(|dir| format!("{dir}Cargo.lock"))?;
            (!locks.contains(&lock)).then(|| {
                format!(
                    "FAIL: {manifest} declares a `[workspace]` root but {lock} is not among the \
                     committed lockfiles; a lost or undiscovered lock would go unscanned"
                )
            })
        })
        .collect()
}

/// The lock-discovery cross-check on this checkout: every tracked workspace
/// root has its lock in `locks`.
pub(super) fn lock_coverage_failures(
    evidence: &mut Evidence,
    locks: &[String],
) -> Result<Vec<String>, Error> {
    let tracked = evidence.tracked()?;
    let manifests = with_basename(tracked.iter().map(String::as_str), "Cargo.toml");
    let mut roots = Vec::new();
    for manifest in &manifests {
        if evidence.manifest(manifest)?.contains_key("workspace") {
            roots.push(manifest.as_str());
        }
    }
    Ok(lock_pairing_failures(
        &roots,
        locks,
        LOCKLESS_WORKSPACE_ROOTS,
    ))
}

/// The scan's coverage on this checkout: every root member and every
/// excluded root manifest is read, so a direct ban there cannot pass silently.
pub(super) fn coverage_failures(
    evidence: &mut Evidence,
    scanned: &[String],
) -> Result<Vec<String>, Error> {
    let root_manifest = evidence.manifest("Cargo.toml")?;
    let workspace = table(root_manifest.get("workspace"));
    let mut failures = Vec::new();
    let members: Vec<&str> = match workspace.and_then(|table| table.get("members")) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                if let Value::Str(text) = item {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect(),
        _ => Vec::new(),
    };
    for member in &members {
        if !member.contains(['*', '?', '[']) && !scanned.contains(&manifest_path_for(member)) {
            failures.push(format!(
                "FAIL: workspace member {member} is not scanned by the manifest ban"
            ));
        }
    }
    let excluded: Vec<&str> = match workspace.and_then(|table| table.get("exclude")) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                if let Value::Str(text) = item {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect(),
        _ => Vec::new(),
    };
    for excluded in excluded {
        let manifest = manifest_path_for(excluded);
        if evidence.root().join(&manifest).is_file() && !scanned.contains(&manifest) {
            failures.push(format!(
                "FAIL: {manifest} is a committed first-party manifest outside `[workspace] members` and \
                 is not scanned by the manifest ban; a direct ban there would pass silently"
            ));
        }
    }
    Ok(failures)
}

fn parsed(text: &str) -> TomlTable {
    super::fixture_toml(text)
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// Each refusal beside the valid neighbour that must still pass.
pub(super) fn self_test_cases() -> Vec<(&'static str, bool)> {
    let owned =
        |names: &[&str]| -> Vec<String> { names.iter().map(|name| (*name).to_owned()).collect() };
    let pairing_cases = [(
        "bans: a workspace root whose lock was lost is flagged beside a paired root and a named lockless root",
        lock_pairing_failures(
            &["Cargo.toml", "fuzz/Cargo.toml", "tpl/Cargo.toml"],
            &owned(&["Cargo.lock"]),
            &["tpl/Cargo.toml"],
        )
        .len()
            == 1
            && lock_pairing_failures(
                &["Cargo.toml", "fuzz/Cargo.toml"],
                &owned(&["Cargo.lock", "fuzz/Cargo.lock"]),
                &[],
            )
            .is_empty(),
    )];
    let declared = |text: &str| manifest_banned_declarations(&parsed(text), banned).1;
    let direct_variants = [
        "[dependencies]\nhex = { version = \"0.4\" }\n",
        "[dev-dependencies]\nhex = { version = \"0.4\" }\n",
        "[build-dependencies]\nhex = { version = \"0.4\" }\n",
        "[dependencies]\nrenamed_hex = { package = \"hex\", version = \"0.4\" }\n",
        "[target.'cfg(not(target_arch = \"wasm32\"))'.dependencies]\nhex = { version = \"0.4\" }\n",
    ];
    let synthetic = manifest_banned_declarations(
        &parsed(
            "[dependencies]\nalias = { package = \"synthetic-direct-only\", version = \"1\" }\n[workspace.dependencies]\nrenamed = { package = \"synthetic-direct-only\", version = \"1\" }\n",
        ),
        |name| name == "synthetic-direct-only",
    );
    let transitive = "name = \"purrdf-regex\"\nname = \"some-third-party-crate\"\ndependencies = [\n \"hex\",\n]\nname = \"hex\"\nversion = \"0.4.3\"\n";
    let patch_unused = "name = \"purrdf-regex\"\n\n[[patch.unused]]\nname = \"petgraph\"\nversion = \"0.6.5\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"purrdf-slice\"\nversion = \"2.0.2\"\n";
    let replace = "name = \"petgraph\"\nversion = \"0.6.4\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nreplace = \"petgraph:0.6.5\"\n";
    let benign = "[[patch.unused]]\nname = \"purrdf-regex\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    let listing = [
        "Cargo.toml",
        "Cargo.lock",
        "crates/excluded-root/Cargo.lock",
        "crates/gts/fuzz/Cargo.lock",
        "docs/Cargo.lock.md",
        "vendor/Cargo.lock.bak",
        "notes/not-a-Cargo.lock-really.txt",
        "scripts/check-shared-helpers.py",
    ];
    let manifests = [
        "Cargo.toml",
        "crates/iri/Cargo.toml",
        "crates/excluded-root/Cargo.toml",
        "crates/gts/fuzz/Cargo.toml",
        "docs/Cargo.toml.md",
        "vendor/Cargo.toml.orig",
    ];
    let nested_lock = "[[package]]\nname = \"thiserror\"\nversion = \"2.0.12\"\n";
    let nested = lock_failures(
        "crates/excluded-root/Cargo.lock",
        nested_lock,
        &parsed(nested_lock),
        None,
    );
    let clean_lock = "[[package]]\nname = \"purrdf-regex\"\nversion = \"1.0.0\"\n";
    let fuzz_lock = "[[package]]\nname = \"cc\"\nversion = \"1.0.0\"\n[[package]]\nname = \"libfuzzer-sys\"\nversion = \"1.0.0\"\n";
    let mut cases = vec![
        (
            "bans: a banned package in a lock is flagged and a clean lock is not",
            any_edge_offenders(
                "name = \"purrdf-regex\"\nname = \"thiserror\"\nversion = \"2.0.12\"\n",
            ) == BTreeSet::from(["thiserror"])
                && any_edge_offenders("name = \"purrdf-regex\"\nname = \"purrdf-iri\"\n")
                    .is_empty(),
        ),
        (
            "bans: petgraph and the regex family fail on direct and transitive edges",
            ["petgraph", "regex", "regex-syntax", "regex-automata"]
                .iter()
                .all(|name| {
                    any_edge_offenders(&format!("name = \"{name}\"\n")) == BTreeSet::from([*name])
                        && declared(&format!(
                            "[dependencies]\nalias = {{ package = \"{name}\" }}\n"
                        )) == set(&[name])
                }),
        ),
        (
            "bans: hex is flagged in every dependency table and through a rename",
            direct_variants
                .iter()
                .all(|text| declared(text) == set(&["hex"])),
        ),
        (
            "bans: a renamed synthetic direct-only dependency is caught in both tables",
            synthetic
                == (
                    set(&["synthetic-direct-only"]),
                    set(&["synthetic-direct-only"]),
                ),
        ),
        (
            "bans: a clean member manifest is not flagged",
            declared("[dependencies]\npurrdf-regex = { workspace = true }\n").is_empty(),
        ),
        (
            "bans: transitive hex and rand_core are flagged",
            any_edge_offenders(transitive) == BTreeSet::from(["hex"])
                && any_edge_offenders("name = \"rand_core\"\n") == BTreeSet::from(["rand_core"]),
        ),
        (
            "bans: renamed patch and replace declarations are flagged",
            declared("[patch.crates-io]\nalias = { package = \"hex\" }\n") == set(&["hex"])
                && declared("[replace]\n\"hex:0.4.3\" = { path = \"../hex\" }\n") == set(&["hex"]),
        ),
        (
            "bans: a [[patch.unused]] banned package is flagged",
            substitution_offenders(patch_unused) == BTreeSet::from(["petgraph"]),
        ),
        (
            "bans: a replace= override of a banned package is flagged",
            substitution_offenders(replace) == BTreeSet::from(["petgraph"]),
        ),
        (
            "bans: an unrelated [[patch.unused]] entry is not flagged",
            substitution_offenders(benign).is_empty(),
        ),
        (
            "bans: lock discovery matches the basename only, prose naming banned crates included",
            with_basename(listing, "Cargo.lock")
                == [
                    "Cargo.lock",
                    "crates/excluded-root/Cargo.lock",
                    "crates/gts/fuzz/Cargo.lock",
                ]
                && with_basename([""], "Cargo.lock").is_empty()
                && with_basename(
                    [
                        "crates/iri/tests/PROVENANCE.md",
                        "crates/iri/tests/langtag_differential_vectors.txt",
                    ],
                    "Cargo.lock",
                )
                .is_empty(),
        ),
        (
            "bans: manifest discovery matches the basename only",
            with_basename(manifests, "Cargo.toml")
                == [
                    "Cargo.toml",
                    "crates/excluded-root/Cargo.toml",
                    "crates/gts/fuzz/Cargo.toml",
                    "crates/iri/Cargo.toml",
                ],
        ),
        (
            "bans: a lock failure names its lockfile, a clean lock has none",
            nested.len() == 1
                && nested[0].contains("crates/excluded-root/Cargo.lock")
                && lock_failures("Cargo.lock", clean_lock, &parsed(clean_lock), None).is_empty(),
        ),
        (
            "bans: the fuzz closure passes only in the validated fuzz lock",
            lock_failures(FUZZ_LOCK, fuzz_lock, &parsed(fuzz_lock), Some(fuzz_lock)).is_empty()
                && lock_failures(FUZZ_LOCK, fuzz_lock, &parsed(fuzz_lock), Some("changed")).len()
                    == 2
                && lock_failures("Cargo.lock", fuzz_lock, &parsed(fuzz_lock), None).len() == 2,
        ),
        (
            "bans: a glob over member directories steps over regular files",
            purrdf_testkit::TempDir::for_unit_test().is_ok_and(|directory| {
                let root = directory.path();
                std::fs::create_dir_all(root.join("groups/one/a")).is_ok()
                    && std::fs::write(root.join("groups/README.md"), "x").is_ok()
                    && expand(root, "groups/*/*").is_ok_and(|found| found == ["groups/one/a"])
                    && expand(root, "missing/*").is_ok_and(|found| found.is_empty())
            }),
        ),
        (
            "bans: an inherited alias is judged by its workspace declaration, not its local key",
            declared("[dependencies]\nhex.workspace = true\n").is_empty()
                && !declared("[dependencies]\nhex = { version = \"0.4\" }\n").is_empty()
                && manifest_banned_declarations(
                    &parsed("[workspace.dependencies]\nhex = { package = \"hex\", version = \"0.4\" }\n"),
                    banned,
                )
                .0
                .contains("hex"),
        ),
        (
            "bans: a replace key names its package in short and source-qualified form",
            replace_key_name("hex:0.4.3") == "hex"
                && replace_key_name("https://example.org/index#hex@0.4.3") == "hex"
                && replace_key_name("hex") == "hex",
        ),
        (
            "bans: a manifest float is kept while a ledger float is refused",
            crate::toml::parse_manifest("[package.metadata]\nratio = 0.5\n").is_ok()
                && crate::toml::parse("[package.metadata]\nratio = 0.5\n").is_err(),
        ),
        (
            "bans: `.` and trailing-`.` member directories fold to one manifest",
            manifest_path_for("crates/gts/fuzz/.") == "crates/gts/fuzz/Cargo.toml"
                && manifest_path_for(".") == "Cargo.toml"
                && declared_member_manifests(
                    Path::new("/nonexistent"),
                    "crates/gts/fuzz",
                    table(parsed("[workspace]\nmembers = [\".\"]\n").get("workspace")),
                )
                .is_ok_and(|found| found == set(&["crates/gts/fuzz/Cargo.toml"])),
        ),
    ];
    cases.extend(pairing_cases);
    cases
}
