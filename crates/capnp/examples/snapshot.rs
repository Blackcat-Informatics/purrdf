// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Send one standard or packed frame and query a borrowed pack on receipt.

#[path = "support/snapshot_source.rs"]
mod fixture;
#[path = "support/generated/transfer_capnp.rs"]
#[allow(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::expl_impl_clone_on_copy,
    clippy::needless_pass_by_ref_mut,
    clippy::semicolon_if_nothing_returned,
    clippy::unnecessary_struct_initialization,
    clippy::use_self,
    clippy::used_underscore_binding,
    reason = "Generated caller bindings retain the schema compiler's API."
)]
mod transfer_capnp;

use capnp::message::Builder;
use purrdf_capnp::{Limits, PackLimits, Packed, PreparedSnapshot, Snapshot, Unpacked};
use purrdf_core::{CANON_CORPUS_POLICY, CanonicalizationControl, SparqlResult};
use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};
use std::io::{self, Read, Write};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const MAX: usize = 1 << 20;

fn read(input: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(MAX + 1)?;
    input.take((MAX + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX {
        return Err("example input exceeds one MiB".into());
    }
    Ok(bytes)
}

fn produce(caller: bool, packed: bool, path: Option<std::ffi::OsString>) -> Result<()> {
    let cache;
    let limits = PackLimits {
        bytes: MAX,
        ..PackLimits::default()
    };
    let sender = if let Some(file) = path {
        cache = read(std::fs::File::open(file)?)?;
        PreparedSnapshot::cached(&cache, limits)?
    } else {
        PreparedSnapshot::build(
            fixture::source(32)?.as_ref(),
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
            limits,
        )?
    };
    let mut message = Builder::new_default();
    if caller {
        let mut root = message.init_root::<transfer_capnp::transfer::Builder<'_>>();
        root.set_request(u64::MAX);
        root.set_source("https://example.org/snapshot");
        root.set_snapshot(sender.bytes());
    } else {
        sender.write(message.init_root());
    }
    send(&message, packed, MAX, MAX, io::stdout().lock())
}

fn send(
    message: &Builder<capnp::message::HeapAllocator>,
    packed: bool,
    expanded: usize,
    wire: usize,
    mut output: impl Write,
) -> Result<()> {
    let words = capnp::serialize::compute_serialized_size_in_words(message);
    if words > expanded / 8 || (!packed && words > wire / 8) {
        return Err("frame exceeds message budget".into());
    }
    if packed {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(wire)?;
        bytes.resize(wire, 0);
        let mut available = bytes.as_mut_slice();
        capnp::serialize_packed::write_message(&mut available, message)?;
        let len = wire - available.len();
        output.write_all(&bytes[..len])?;
    } else {
        capnp::serialize::write_message(output, message)?;
    }
    Ok(())
}

#[test]
fn sender_enforces_both_frame_ceilings_before_output() {
    let mut message = Builder::new_default();
    let sender = PreparedSnapshot::build(
        fixture::source(1).unwrap().as_ref(),
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
        PackLimits::default(),
    )
    .unwrap();
    sender.write(message.init_root());
    let expanded = capnp::serialize::write_message_to_words(&message).len();
    for packed in [false, true] {
        let mut frame = Vec::new();
        send(&message, packed, expanded, 4096, &mut frame).unwrap();
        let mut accepted = Vec::new();
        send(&message, packed, expanded, frame.len(), &mut accepted).unwrap();
        assert_eq!(accepted, frame);
        let mut out = Vec::new();
        assert!(send(&message, packed, expanded - 1, frame.len(), &mut out).is_err());
        assert!(send(&message, packed, expanded, frame.len() - 1, &mut out).is_err());
        assert!(out.is_empty());
    }
}

fn aligned_buffer(bytes: usize) -> Result<Vec<capnp::Word>> {
    let words = bytes.div_ceil(8);
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(words)?;
    buffer.resize(words, capnp::word(0, 0, 0, 0, 0, 0, 0, 0));
    Ok(buffer)
}

fn consume(caller: bool, packed: bool) -> Result<()> {
    let mut frame = aligned_buffer(MAX + 1)?;
    let buffer = capnp::Word::words_to_bytes_mut(&mut frame);
    let mut size = 0;
    let mut input = io::stdin().lock();
    while size <= MAX {
        let got = input.read(&mut buffer[size..])?;
        if got == 0 {
            break;
        }
        size += got;
    }
    drop(input);
    if size > MAX {
        return Err("example frame exceeds one MiB".into());
    }
    let frame = &buffer[..size];
    let limits = Limits {
        bytes: MAX,
        ..Limits::default()
    };
    let policy = PackLimits {
        bytes: MAX,
        ..PackLimits::default()
    };
    let mut scratch;
    let (compressed, standard);
    let content = if packed {
        scratch = aligned_buffer(MAX)?;
        compressed = Packed::open(frame, MAX, &mut scratch, limits)?;
        if caller {
            Snapshot::from_data(
                compressed
                    .root::<transfer_capnp::transfer::Reader<'_>>()?
                    .get_snapshot()?,
                policy,
            )?
        } else {
            compressed.snapshot(policy)?
        }
    } else {
        standard = Unpacked::open(frame, limits)?;
        if caller {
            Snapshot::from_data(
                standard
                    .root::<transfer_capnp::transfer::Reader<'_>>()?
                    .get_snapshot()?,
                policy,
            )?
        } else {
            standard.snapshot(policy)?
        }
    };
    let engine = NativeSparqlEngine::new();
    let plan = engine.prepare_query("SELECT ?s WHERE { ?s ?p ?o }", None)?;
    let SparqlResult::Solutions { rows, .. } =
        engine.query_prepared_view(content.view(), &plan, &[], &QueryOptions::EMPTY)?
    else {
        return Err("expected SELECT".into());
    };
    let verified = content
        .view()
        .verify(&mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None))?;
    println!(
        "version={} rows={} bytes={} sha256={} rdf={}",
        content.view().format_version(),
        rows.len(),
        verified.bytes().len(),
        content.exact_digest().to_hex(),
        verified.rdf_digest().to_hex()
    );
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    let caller = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("caller") => true,
        Some("schema") => false,
        _ => return Err("expected schema or caller".into()),
    };
    let packed = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("packed") => true,
        Some("standard") => false,
        _ => return Err("expected standard or packed".into()),
    };
    let input = args.next();
    if args.next().is_some() {
        return Err("too many arguments".into());
    }
    match mode.as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("produce") => produce(caller, packed, input),
        Some("consume") if input.is_none() => consume(caller, packed),
        _ => Err("expected produce with an optional pack path, or consume from stdin".into()),
    }
}
