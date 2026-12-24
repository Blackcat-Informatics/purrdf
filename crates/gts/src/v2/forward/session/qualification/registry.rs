// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Registry observations from the current native Core reader.

use super::{
    Frozen, Json, admission, array, dependencies, folds, framing, hex, limits, lowering, prefix,
    projection, read_stop, recovery, seals, signatures, stop_record, storage, text, uint, whole,
};
use crate::v2::{
    ReadLimits, SourceReadFailure, read_core_with_dispatch, read_core_with_failed_source,
    read_core_with_file_outcome,
};
pub(super) mod findings;
mod tables;

pub(super) fn selected(job: &Json) -> bool {
    let id = text(&job["id"]);
    let holder = matches!(id.split('/').next(), Some("P3" | "P4" | "P7"))
        && whole::requested(job)
        && !storage::READS.contains(&id);
    let stopped = matches!(id.split('/').next(), Some("P3" | "P7"))
        && matches!(array(&job["fields"]),[only] if text(only)=="read_stopped");
    holder
        || stopped
        || lowering::requested(job)
        || seals::requested(job)
        || id == "P9/convert__not-first-generation.json#0"
        || id.starts_with("P9/convert__")
            && matches!(array(&job["fields"]), [a,b] if text(a)=="result" && text(b)=="result_sha256")
        || projection::requested(job)
        || recovery::requested(job)
        || dependencies::requested(job)
        || folds::requested(job)
        || framing::requested(job)
        || signatures::requested(job)
        || matches!(id, "P7/read__read-failed.json#0" | "P7/admission.json#18")
        || id.starts_with("P2/")
            && !admission::JOBS.contains(&id)
            && array(&job["fields"])
                .iter()
                .any(|field| matches!(text(field), "result" | "read_stopped"))
}

fn inner(case: &Json) -> Vec<(&'static str, Json)> {
    use crate::v2::forward::{ContentFinding, OpaqueReason};
    use crate::v2::sealing::{OpenedInner, plain};
    use crate::v2::{FrameType, PayloadBudget, REGISTRY_VERSION, ReadCapacity};
    use core::num::NonZeroU64;
    assert_eq!(uint(&case["reader_registry_version"]), REGISTRY_VERSION);
    let bytes = plain(
        u8::try_from(uint(&case["inner_type"])).unwrap(),
        &[0x80],
        &[0x82, 1, 0x40],
        &[0x81, 1],
    );
    // P8 §7.2 step eight starts with the authenticated padded plaintext.
    let open = |version| {
        OpenedInner::decode(
            &bytes,
            NonZeroU64::new(version).unwrap(),
            &mut PayloadBudget::new(ReadCapacity::default().payload),
            |_| {},
        )
    };
    assert!(open(REGISTRY_VERSION).is_ok());
    let error = open(uint(&case["header_registry_version"])).unwrap_err();
    let finding = ContentFinding::read(error, FrameType::Sealed).unwrap();
    let ContentFinding::Malformed(cause) = finding else {
        panic!("unexpected inner finding {finding:?}")
    };
    let OpaqueReason::Malformed = finding.reason() else {
        panic!("inner fold")
    };
    vec![
        ("reason", Json::from(cause.reason.code())),
        ("finding", Json::from("malformed_value")),
        ("opaque_reason", Json::from("malformed")),
    ]
}

#[derive(Debug)]
struct Cancel;
impl purrdf_core::StopSignal for Cancel {
    fn stopped(&self) -> bool {
        true
    }
}

/// P7 §1 permits a record-only job to supply its reader arguments in the
/// declaration. Decode the capacity in the same order as write_capacity.
fn implicit_limits(
    declaration: &[purrdf_lex::cbor::Value; 6],
) -> (
    super::ReadCapacity,
    super::ReadWork,
    super::ReadLabellingLimits,
) {
    let [
        stored,
        decoded,
        labelling,
        crypto,
        lines,
        total,
        items,
        rebuilt,
        formed,
        labelled,
        access,
    ] = prefix::array(&declaration[3])
    else {
        panic!("P7 capacity requires eleven unsigned integers")
    };
    assert_eq!(prefix::uint(access), 1, "expected a whole-file reader");
    (
        super::ReadCapacity {
            payload: super::PayloadCapacity {
                stored_bytes_per_frame: prefix::uint(stored),
                decoded_bytes_per_frame: prefix::uint(decoded),
                decoded_bytes_per_read: prefix::uint(total),
            },
            items: prefix::uint(items),
            rebuilt_bytes: prefix::uint(rebuilt),
            formed_bytes: prefix::uint(formed),
        },
        super::ReadWork {
            labelling_units: prefix::uint(labelling),
            cryptographic_units: prefix::uint(crypto),
        },
        super::ReadLabellingLimits {
            lines_per_fold: prefix::uint(lines),
            bytes_per_read: prefix::uint(labelled),
        },
    )
}

pub(super) fn with_read<T>(
    case: &Json,
    input: &[u8],
    observe: impl FnOnce(&mut crate::v2::WholeFileRead<'_, '_>) -> T,
) -> Result<T, crate::v2::ReadStopped> {
    let declaration = case.get("read_result").map(|_| whole::declaration(case));
    let (second_generation, work, labelling) = case.get("capacity").map_or_else(
        || implicit_limits(declaration.as_ref().expect("P7 reader declaration")),
        limits,
    );
    let limits = ReadLimits {
        second_generation,
        work,
        labelling: Some(labelling),
        ..ReadLimits::default()
    };
    let mut dist = false;
    let mut mark_limits = None;
    let mut dispatch = case
        .get("read")
        .and_then(|r| r.get("readers"))
        .is_some_and(|v| text(v) == "first_and_second");
    let keys = if let Some([readers, registry, profiles, _, marks, keys]) = &declaration {
        dispatch = match prefix::uint(readers) {
            1 => false,
            2 => true,
            _ => panic!("reader declaration"),
        };
        assert_eq!(prefix::uint(registry), crate::v2::REGISTRY_VERSION);
        dist = match prefix::array(profiles) {
            [] => false,
            [profile]
                if dispatch
                    && prefix::array(profile)
                        == [
                            purrdf_lex::cbor::Value::from(1_u8),
                            purrdf_lex::cbor::Value::from(5_u8),
                        ] =>
            {
                true
            }
            _ => panic!("reader profiles"),
        };
        match prefix::array(marks) {
            [tag] if prefix::uint(tag) == 1 => {}
            [tag, values] if prefix::uint(tag) == 2 => {
                let fields = prefix::array(values);
                assert_eq!(fields.len(), 8);
                let field = |index: usize| prefix::uint(&fields[index]);
                mark_limits = Some(crate::v2::MarkLimits {
                    payload: super::PayloadCapacity {
                        stored_bytes_per_frame: field(0),
                        decoded_bytes_per_frame: field(1),
                        decoded_bytes_per_read: field(4),
                    },
                    labelling_units: field(2),
                    labelled_lines: field(3),
                    rebuilt_bytes: field(5),
                    formed_bytes: field(6),
                    labelled_bytes: field(7),
                });
            }
            _ => panic!("marks"),
        }
        Some(keys)
    } else {
        None
    };
    let (public_keys, sealing) = whole::operands(case, dispatch);
    let mut signatures = whole::keys(case, &public_keys, keys);
    if let Some(limits) = &mark_limits {
        signatures = signatures.with_marks(limits);
    }
    let signatures = if let Some(signal) = case.get("read").and_then(|read| read.get("signal")) {
        assert_eq!(text(signal), "observed at the first debit");
        signatures.with_stop(&Cancel)
    } else {
        signatures
    };
    let outcome = if let Some(failure) = case.get("read").and_then(|read| read.get("read_failure"))
    {
        assert!(!dispatch);
        let failed = SourceReadFailure {
            offset: uint(&failure["offset"]),
            length: uint(&failure["length"]),
        };
        read_core_with_failed_source(
            &input[..usize::try_from(failed.offset).unwrap()],
            failed,
            limits,
            &signatures,
            sealing.as_ref(),
        )
    } else if dist {
        crate::v2::read_profile_with_dispatch(
            input,
            crate::v2::Profile::Dist,
            limits,
            &signatures,
            sealing.as_ref(),
        )
    } else if dispatch {
        read_core_with_dispatch(input, limits, &signatures, sealing.as_ref())
    } else {
        read_core_with_file_outcome(input, limits, &signatures, sealing.as_ref())
    };
    let mut file = outcome.map_err(|err| read_stop(err.failure))?;
    if case
        .get("read")
        .and_then(|read| read.get("holds_reference_encoder"))
        .and_then(Json::as_bool)
        == Some(true)
        && let crate::v2::WholeFileRead::Opened(opened) = &mut file
        && let crate::v2::ReadGraph::Second(graph) = &mut opened.graph
    {
        graph.check_reference_storage(storage::reference).unwrap();
    }
    Ok(observe(&mut file))
}

pub(super) fn report(case: &Json, input: &[u8]) -> Result<Vec<u8>, crate::v2::ReadStopped> {
    with_read(case, input, |file| {
        let mut wire = Vec::new();
        file.write_read_result(&mut wire, |_| panic!("generation one"))
            .unwrap();
        wire
    })
}

pub(super) fn observe(
    frozen: &Frozen,
    job: &Json,
    suite: &str,
    case: &Json,
    input: &[u8],
    measured: &str,
) -> Json {
    let id = text(&job["id"]);
    let mut fields = vec![
        ("id", Json::from(id)),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
    ];
    let table = frozen
        .registry
        .get_or_init(|| frozen.description("P2/registry__tables.bin"));
    match id {
        _ if lowering::requested(job) => fields.extend(lowering::observe(table, job, case, input)),
        _ if seals::requested(job) => fields.extend(seals::observe(table, job, case, input)),
        _ if projection::requested(job) => fields.extend(projection::observe(job, case, input)),
        _ if recovery::requested(job) => {
            fields.extend(recovery::observe(frozen, table, job, case, input));
        }
        _ if dependencies::requested(job) => fields.extend(dependencies::observe(job, case, input)),
        _ if folds::requested(job) => fields.extend(folds::observe(job, case, input)),
        _ if framing::requested(job) => {
            fields.extend(framing::observe(frozen, table, job, case, input));
        }
        _ if signatures::requested(job) => {
            fields.extend(signatures::observe(table, job, case, input));
        }
        "P7/admission.json#18" => fields.extend(inner(case)),
        "P2/registry__example__6.json#0" => fields.push(("result", findings::reasons(table))),
        "P2/registry__tables.json#0" => fields.push(("result", tables::compare(table, input))),
        _ => match report(case, input) {
            Err(stop) => fields.push((
                "read_stopped",
                Json::String(hex::encode(&stop_record(stop))),
            )),
            Ok(wire) => {
                fields.push(("read_result", Json::String(hex::encode(&wire))));
                if id.starts_with("P2/") {
                    let result = findings::observe(table, id, input, &wire)
                        .unwrap_or_else(|| tables::values(table, id, input, case));
                    fields.push(("result", result));
                }
            }
        },
    }
    Json::object(fields)
}
