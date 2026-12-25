// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-file observations with either P7 generation claim and the selected profiles.

use super::{
    Json, array, fs, held_fields, hex, key_id, limits, prefix, run_selection, signature_inputs,
    storage, text, uint,
};
use crate::v2::read::report_header::ReaderClaim;
use crate::v2::sealing::{RecipientInput, SealingInputs, SegmentInput};
use crate::v2::{
    HeldKey, ReadLimits, SignatureInputs, read_core_with_dispatch, read_core_with_file_outcome,
    read_profile_with_dispatch,
};
use purrdf_lex::cbor::{self, Value, head};
use std::path::{Path, PathBuf};

pub(super) fn requested(job: &Json) -> bool {
    if text(&job["access"]) != "whole" {
        return false;
    }
    match array(&job["fields"]) {
        [field] => text(field) == "read_result",
        [field, companion] => {
            text(field) == "read_result" && text(companion) == "first_generation_result"
        }
        _ => false,
    }
}

/// P7 §1 and the suite README supply implicit arguments in the first six
/// fields. Stop decoding before the file result, which belongs to the checker.
pub(super) fn declaration(case: &Json) -> [Value; 6] {
    let record = hex::decode(text(&case["read_result"])).expect("P7 record");
    let mut bytes = record.as_slice();
    assert_eq!(head::read_argument(&mut bytes, head::ARRAY), Some(7));
    std::array::from_fn(|_| {
        let (value, used) =
            cbor::decode_prefix(bytes, cbor::Limits::DEFAULT).expect("P7 declaration");
        bytes = &bytes[used..];
        value
    })
}

pub(super) struct CoreInputs {
    pub(super) readers: ReaderClaim,
    pub(super) keys: Value,
}

pub(super) fn reader_inputs(case: &Json, storage: bool) -> Option<CoreInputs> {
    if case.get("read").is_some_and(|options| {
        options.get("read_failure").is_some()
            || !storage
                && options
                    .get("holds_reference_encoder")
                    .is_some_and(|flag| flag.as_bool() != Some(false))
    }) {
        return None;
    }
    let [readers, registry, profiles, capacity, marks, signatures] = declaration(case);
    let readers = match (prefix::uint(&readers), prefix::array(&profiles)) {
        (1, []) => ReaderClaim::Core,
        (2, []) => ReaderClaim::CoreWithDispatch,
        (2, [profile])
            if storage && prefix::array(profile) == [Value::from(1_u8), Value::from(5_u8)] =>
        {
            ReaderClaim::Single(crate::v2::Profile::Dist)
        }
        _ => return None,
    };
    if prefix::uint(&registry) != crate::v2::REGISTRY_VERSION
        || prefix::array(&marks) != [Value::from(1_u8)]
    {
        return None;
    }
    assert_eq!(prefix::array(&capacity).len(), 11);
    assert_eq!(
        prefix::uint(&prefix::array(&capacity)[10]),
        1,
        "whole access"
    );
    Some(CoreInputs {
        readers,
        keys: signatures,
    })
}

pub(super) fn implicit_keys(inputs: &Value) -> SignatureInputs<'_> {
    let [trusted, held] = prefix::array(inputs) else {
        panic!("P7 signature inputs");
    };
    let id = |key: &Value| {
        key.as_bytes()
            .expect("key identifier")
            .try_into()
            .expect("key identifier length")
    };
    let trusted = prefix::array(trusted).iter().map(id).collect();
    let held = prefix::array(held)
        .iter()
        .map(|key| {
            let [key, algorithm, material] = prefix::array(key) else {
                panic!("P7 held key");
            };
            HeldKey {
                key_id: id(key),
                algorithm: prefix::uint(algorithm),
                public_key: material.as_bytes().expect("P7 held public key"),
            }
        })
        .collect();
    SignatureInputs::new(trusted, held)
}

pub(super) fn input(root: &Path, name: &str) -> Vec<u8> {
    use std::io::{ErrorKind, Read as _};
    let path = root.join(name);
    match fs::read(&path) {
        Ok(bytes) => return bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => panic!("{name}: {error}"),
    }
    // PACKED.md names inputs stored as zstd frames in the checkout.
    // Both job and companion digests cover the decoded bytes.
    match fs::File::open(root.join(format!("{name}.zst"))) {
        Ok(file) => {
            let mut bytes = Vec::new();
            purrdf_zstd::decoding::FrameSequence::new(file, None)
                .and_then(|mut frames| frames.read_to_end(&mut bytes))
                .unwrap_or_else(|error| panic!("packed {name}: {error}"));
            bytes
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let expanded = PathBuf::from(
                std::env::var_os("PURRDF_GTS_QUALIFICATION_INPUTS")
                    .expect("set PURRDF_GTS_QUALIFICATION_INPUTS to the expanded input root"),
            );
            fs::read(expanded.join("vectors/v2").join(name))
                .unwrap_or_else(|error| panic!("expanded {name}: {error}"))
        }
        Err(error) => panic!("{name}.zst: {error}"),
    }
}

fn sealing_input(value: &Json) -> SealingInputs {
    let segments = array(&value["segment_keys"]);
    let recipients = array(&value["recipient_keys"]);
    let keys: Vec<_> = segments
        .iter()
        .map(|row| key_id(&row["segment_key"]))
        .collect();
    let seeds: Vec<_> = recipients.iter().map(|row| key_id(&row["seed"])).collect();
    let direct: Vec<_> = segments
        .iter()
        .zip(&keys)
        .map(|(row, key)| SegmentInput {
            id: key_id(&row["key_id"]),
            key,
        })
        .collect();
    let held: Vec<_> = recipients
        .iter()
        .zip(&seeds)
        .map(|(row, seed)| RecipientInput {
            suite: uint(&row["suite"]),
            id: key_id(&row["recipient_key_id"]),
            seed,
        })
        .collect();
    SealingInputs::new(&direct, &held).expect("scheduled sealing inputs")
}

pub(super) fn operands(case: &Json, dispatch: bool) -> (Vec<Vec<u8>>, Option<SealingInputs>) {
    let field = |key: &str| case.get("read").and_then(|r| r.get(key));
    let claim = if dispatch {
        "first_and_second"
    } else {
        "second_only"
    };
    if let Some(readers) = field("readers") {
        assert_eq!(text(readers), claim);
    }
    if let Some(version) = field("registry_version") {
        assert_eq!(uint(version), crate::v2::REGISTRY_VERSION);
    }
    assert!(field("profiles").is_none_or(|profiles| array(profiles).is_empty()),);
    assert!(matches!(field("marks"), None | Some(Json::Null)));
    let public_keys: Vec<_> = field("held_keys").map_or_else(Vec::new, |held| {
        array(held)
            .iter()
            .map(|key| hex::decode(text(held_fields(key)[2])).expect("held key"))
            .collect()
    });
    let sealing = match field("sealing_input") {
        None | Some(Json::Null) => None,
        Some(value) if value.as_array().is_some_and(Vec::is_empty) => None,
        Some(value) => Some(sealing_input(value)),
    };
    (public_keys, sealing)
}
pub(super) fn keys<'a>(
    case: &Json,
    public_keys: &'a [Vec<u8>],
    keys: Option<&'a Value>,
) -> SignatureInputs<'a> {
    let field = |key: &str| case.get("read").and_then(|r| r.get(key));
    match (field("trusted_keys"), field("held_keys")) {
        (None, None) => keys.map_or_else(SignatureInputs::default, implicit_keys),
        (Some(_), Some(_)) => signature_inputs(&case["read"], public_keys),
        _ => panic!("incomplete key inputs"),
    }
}

pub(super) fn observe(
    frozen: &super::Frozen,
    job: &Json,
    suite: &str,
    case: &Json,
    bytes: &[u8],
    measured: &str,
    inputs: &CoreInputs,
) -> Json {
    let id = text(&job["id"]);
    let storage_case = storage::READS.contains(&id);
    assert!(requested(job) || storage_case, "{id}");
    assert_eq!(text(&case["capacity"]["access"]), "whole", "{id}");
    let (second_generation, work, labelling) = limits(&case["capacity"]);
    let limits = ReadLimits {
        second_generation,
        work,
        labelling: Some(labelling),
        ..ReadLimits::default()
    };
    let read = case.get("read");
    let field = |key: &str| read.and_then(|values| values.get(key));
    let dispatch = inputs.readers.reads_first();
    assert!(field("read_failure").is_none(), "{id}");
    let holder = field("holds_reference_encoder")
        .is_some_and(|flag| flag.as_bool().expect("encoder capability"));
    assert!(storage_case || !holder, "{id}");
    let (public_keys, sealing) = operands(case, dispatch);
    let signatures = keys(case, &public_keys, Some(&inputs.keys));
    let mut file = if let ReaderClaim::Single(profile) = inputs.readers {
        read_profile_with_dispatch(bytes, profile, limits, &signatures, sealing.as_ref())
    } else if dispatch {
        read_core_with_dispatch(bytes, limits, &signatures, sealing.as_ref())
    } else {
        read_core_with_file_outcome(bytes, limits, &signatures, sealing.as_ref())
    }
    .unwrap_or_else(|error| panic!("{id}: {error}"));
    let mut fields = vec![
        ("id", Json::from(id)),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
    ];
    // P9-3 leaves the result encoding to the first-generation reader.
    // Compare its ordered diagnostic report from two independent reads.
    if storage_case {
        fields.extend(storage::observe(
            frozen, job, case, &mut file, bytes, limits, holder,
        ));
    }
    let companion = array(&job["fields"])
        .iter()
        .any(|key| text(key) == "first_generation_result");
    if companion {
        assert!(dispatch, "{id}");
        let direct = crate::reader::read_with_limits(
            bytes,
            crate::reader::ReadOptions::new(true, None),
            limits.first_generation,
        )
        .unwrap_or_else(|error| panic!("{id}: {error}"));
        let result = crate::replication::diagnostics_json(&direct.diagnostics);
        fields.push((
            "first_generation_result",
            Json::String(hex::encode(result.as_bytes())),
        ));
    }
    let mut report = Vec::new();
    file.write_read_result(&mut report, |graph| {
        assert!(companion, "{id}: unexpected first-generation dispatch");
        Ok(crate::replication::diagnostics_json(&graph.diagnostics).into_bytes())
    })
    .unwrap_or_else(|error| panic!("{id}: {error}"));
    fields.push(("read_result", Json::String(hex::encode(&report))));
    Json::object(fields)
}

#[test]
#[ignore = "requires the authenticated external GTS suite and whole-file job list"]
fn registry_three_whole_observations() {
    run_selection(super::Selection::Whole);
}
