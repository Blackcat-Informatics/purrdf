// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 executable operations. Inspect and dispatch each carrier through the
//! same release API and record only events or outcomes returned by the engine.

use super::super::{
    Admission, Descriptor, Error, Failure, File, Mode, Parameters, Program, Protection, ReadLimits,
    Release, Request, ValueName,
    executable::{crate_grant, definition},
    meter, operation_writer,
};
use crate::v2::{
    self, FrameField, FrameType, Item, ReadCapacity, ReadGraph,
    fields::Fields,
    forward::{ArrivalKind, Event, ResultCursor, Stream},
    state::{Action, Invocation, observation::FieldRange},
};
use purrdf_hash::hex;
use purrdf_lex::json::{self, Value as Json};

pub(super) fn observe(label: &str, read: impl Fn(&str) -> Vec<u8>) -> Json {
    let carriers: &[&str] = match label {
        "wasm" => &["wasm"],
        "lua" => &["lua"],
        "absent-code" => &["missing-code"],
        "unavailable-runtime" => &["other-runtime"],
        "guest-retry" | "flush-failure" | "fuel" | "memory" => &["wasm", "lua"],
        "wrong-contract" => {
            return agree(
                ["code", "abi", "schema", "release"].map(|variant| derived(label, variant)),
            );
        }
        _ => return derived(label, ""),
    };
    let document = read("P12/executables.json");
    let document = json::read(std::str::from_utf8(&document).unwrap()).unwrap();
    agree(carriers.iter().map(|name| {
        let case = document["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["label"].as_str() == Some(*name))
            .unwrap();
        let bytes = read(&format!("P12/{}", case["input_file"].as_str().unwrap()));
        let pins = Admission {
            release: hex::decode_32(case["release"].as_str().unwrap()).unwrap(),
            definition: definition(&bytes),
            previous: None,
        };
        run(
            label,
            &bytes,
            pins,
            case["operation"].as_str().unwrap(),
            "",
            None,
            None,
        )
    }))
}

fn agree(results: impl IntoIterator<Item = Json>) -> Json {
    let mut iter = results.into_iter();
    let first = iter.next().unwrap();
    for other in iter {
        assert_eq!(first, other);
    }
    first
}

fn derived(label: &str, variant: &str) -> Json {
    let code=match label{
        "inspect"|"forward-descriptor"=>b"local x=1//0 return {run=function(h) return 0 end}".to_vec(),
        "unsigned-width"=>b"return {run=function(h) gts.output(h,0,gts.input(h,0)) return 0 end}".to_vec(),
        "wasm-start"=>b"\0asm\x01\0\0\0\x01\x09\x02\x60\0\0\x60\x01\x7f\x01\x7f\x03\x03\x02\0\x01\x05\x04\x01\x01\x01\x01\x07\x10\x02\x06memory\x02\0\x03run\0\x01\x08\x01\0\x0a\x09\x02\x02\0\x0b\x04\0\x41\0\x0b".to_vec(),
        "lua-binary"=>hex::decode("1b4c7561540019930d0a1a0a0408087856000000000000000000000028774000808181000002830180ff7f480002004700010080808080808080").unwrap(),
        "neighbour"=>b"return {run=function(h) gts.write(h,1,257,2,char(1,1,1,1)) return 0 end}".to_vec(),
        "unknown-import"|"slot"|"trap"|"invalid-output"|"wrong-contract"=>{
            let write=if label=="slot"{8}else{7};
            let finish=match label{
                "trap"=>"return 7//0",
                "invalid-output"=>"return 0",
                _=>"gts.output(h,0,char(x,0)) return 0",
            };
            format!("return {{run=function(h) local x=byte(gts.read(h,2,7,1),2)+byte(gts.input(h,0),1) gts.write(h,2,{write},1,char(1,x,0)) {finish} end}}").into_bytes()
        }
        _=>panic!("unknown executable operation {label}"),
    };
    let program = Program {
        parameters: match label {
            "neighbour" => Parameters::Status,
            "slot" => Parameters::Neighbour,
            "unsigned-width" => Parameters::Unsigned,
            _ => Parameters::Minutes,
        },
        runtime: if label == "wasm-start" {
            "wasm-core-1"
        } else {
            "lua-5.4"
        },
        code: &code,
        descriptor: if label == "unknown-import" {
            Descriptor::UnknownImport
        } else {
            Descriptor::Valid
        },
        ..Program::default()
    };
    let (writer, pins) = operation_writer(false, Some(program));
    if variant == "code" {
        // Retain the original program grant while admitting a valid release
        // with a distinct code asset and its own matching descriptor.
        let input = writer.into_inner();
        let original = Release::admit(&input, pins, ReadLimits::default(), &mut meter()).unwrap();
        let operation = "https://example.org/execute";
        let grant = crate_grant(&original.inspect_operation(operation, &mut meter()).unwrap());
        let other = Program {
            code: b"return {run=function(h) gts.output(h,0,char(42,0)) return 0 end}",
            ..program
        };
        let (writer, pins) = operation_writer(false, Some(other));
        return run(
            label,
            &writer.into_inner(),
            pins,
            operation,
            variant,
            None,
            Some(grant.program),
        );
    }
    let substitute = matches!(variant, "abi" | "schema").then(|| {
        let other = Program {
            descriptor: if variant == "abi" {
                Descriptor::WrongAbi
            } else {
                Descriptor::StaleSchema
            },
            ..program
        };
        let (other, _) = operation_writer(false, Some(other));
        let input = other.into_inner();
        let ReadGraph::Second(graph) = v2::read(&input, ReadCapacity::default()).unwrap() else {
            panic!("generation 2")
        };
        let frame = graph
            .frame_wire
            .iter()
            .find(|f| f.frame_type == Some(FrameType::Executable as u64))
            .unwrap();
        let envelope = Item::first(&input[frame.offset..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        Fields::new(envelope.field(FrameField::Identifier))
            .bytes()
            .unwrap()
            .try_into()
            .unwrap()
    });
    run(
        label,
        &writer.into_inner(),
        pins,
        "https://example.org/execute",
        variant,
        substitute,
        None,
    )
}

fn run(
    label: &str,
    bytes: &[u8],
    pins: Admission,
    operation: &str,
    variant: &str,
    substitute: Option<[u8; 32]>,
    program_grant: Option<ValueName>,
) -> Json {
    use crate::v2::state::guest;
    let entries = guest::ENTRY_CALLS.get();
    let intents = guest::RELEASED_INTENTS.get();
    let release = Release::admit(bytes, pins, ReadLimits::default(), &mut meter()).unwrap();
    let mut inspection = meter();
    let selected = release
        .inspect_operation(operation, &mut inspection)
        .unwrap();
    if matches!(label, "inspect" | "forward-descriptor") {
        assert!(inspection.guest_charges().is_none() && selected.code_available);
        let mut arrivals = Vec::new();
        if label == "forward-descriptor" {
            let mut stream = Stream::new(ReadCapacity::default());
            for part in bytes.chunks(17) {
                stream
                    .feed(part, |event| {
                        if let Event::Identifier(at, id) = event
                            && id == selected.descriptor
                        {
                            assert_eq!(at.kind, ArrivalKind::Frame);
                            arrivals.push(Json::from("frame"));
                        }
                    })
                    .unwrap();
            }
            stream
                .result_delta(true, &mut ResultCursor::default(), |_| {})
                .unwrap();
        }
        let calls = Json::from(guest::ENTRY_CALLS.get() - entries);
        let effects = Json::from(guest::RELEASED_INTENTS.get() - intents);
        return if label == "forward-descriptor" {
            Json::object([
                ("guest_calls", calls),
                ("descriptor_arrivals", Json::array(arrivals)),
            ])
        } else {
            Json::object([
                ("guest_calls", calls),
                ("effects", effects),
                ("descriptor", Json::from("verified")),
            ])
        };
    }
    let candidate = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let base = candidate
        .verify_installation(&release, candidate.bytes(), None, &mut meter())
        .unwrap();
    let mut file = File::new(candidate.bytes(), &base.head());
    let mut grant = crate_grant(&selected);
    match label {
        "unknown-import" => grant.imports = &["input", "read", "other", "write", "output"],
        "neighbour" => {
            file.status = true;
            grant.reads = &[];
            grant.writes = &[FieldRange {
                field: 1,
                first: 257,
                count: 1,
            }];
            grant.authorize_bits = &|access, _| {
                if access.field == 1 && access.index == 257 {
                    Ok(())
                } else {
                    Err(Error::Denied)
                }
            };
        }
        "fuel" => grant.budget.execution[0] = 0,
        "memory" => grant.budget.execution[1] = 0,
        "flush-failure" => file.fail_flush = Some(3),
        _ => {}
    }
    let mut request = Request {
        action: Action::Invoke(Invocation {
            operation,
            descriptor: substitute.unwrap_or(selected.descriptor),
            inputs: if label == "unsigned-width" {
                &[&[255; 8]]
            } else {
                &[&[2, 0]]
            },
            observations: &[],
        }),
        release: pins.release,
        definition: pins.definition,
        expected: 0,
        actor: [0x61; 32],
        audience: [0x62; 32],
        invocation: [0x69; 32],
    };
    if substitute.is_some() {
        assert_ne!(substitute, Some(selected.descriptor));
    }
    match variant {
        "release" => request.release[0] ^= 1,
        "code" => {
            let original = program_grant.unwrap();
            assert_ne!(original, grant.program);
            grant.program = original;
        }
        _ => {}
    }
    file.guest = Some(grant);
    let invoke = |file: &mut File, mode, work: &mut super::super::Meter| {
        release.transact(file, &request, mode, Protection::Clear, work)
    };
    let mut work = meter();
    let outcome = invoke(&mut file, Mode::Submit, &mut work);
    if label == "wrong-contract" {
        assert_eq!(
            guest::ENTRY_CALLS.get(),
            entries,
            "{variant} reached guest dispatch"
        );
    }
    let released = outcome
        .as_ref()
        .ok()
        .and_then(|result| result.execution.as_ref());
    let outputs = released.map_or(0, |e| e.outputs().count());
    let effects = released.map_or(0, |e| e.intents().len());
    match outcome {
        Ok(publication) if label == "guest-retry" => {
            let written = file.bytes;
            let mut retry = meter();
            let recovered = invoke(&mut file, Mode::Resolve, &mut retry).unwrap();
            assert!(recovered.recovered && recovered.head == publication.head);
            assert_eq!(written, file.bytes);
            let effects = recovered
                .execution
                .as_ref()
                .map_or(0, |e| e.intents().len());
            assert!(recovered.execution.is_none() && retry.guest_charges().is_none());
            Json::object([
                ("generation", Json::from(recovered.head.generation)),
                (
                    "additional_guest_calls",
                    Json::from(u64::from(retry.guest_charges().is_some())),
                ),
                ("additional_effects", Json::from(effects as u64)),
            ])
        }
        Err(Failure::Indeterminate(Error::Storage(_))) if label == "flush-failure" => {
            assert_eq!((file.flushes, file.bytes), (3, 337));
            let recovered = invoke(&mut file, Mode::Resolve, &mut meter()).unwrap();
            assert!(recovered.recovered && recovered.execution.is_none());
            Json::object([
                ("status", Json::from("indeterminate")),
                ("released_outputs", Json::from(outputs as u64)),
                ("released_effects", Json::from(effects as u64)),
            ])
        }
        Ok(publication) if label == "unsigned-width" => {
            let execution = publication.execution.unwrap();
            let output = execution.outputs().next().unwrap();
            Json::object([("bytes", Json::from(hex::encode(output)))])
        }
        Ok(publication) if matches!(label, "wasm" | "lua") => {
            let mut updated = [0_u8; 132];
            updated[30] = 46;
            assert_eq!(publication.head.image, ValueName::of(&updated).digest);
            assert_eq!(
                publication.execution.unwrap().outputs().next().unwrap(),
                &[46, 0]
            );
            Json::object([
                ("image", Json::from("updated-crate")),
                ("generation", Json::from(publication.head.generation)),
            ])
        }
        Err(Failure::Refused(error)) => {
            assert_eq!(file.data, candidate.bytes());
            assert_eq!(file.writes, 0);
            Json::from(match error {
                Error::Trap => "trap",
                Error::Unsupported | Error::GuestLuaInteger(_) => "unsupported",
                Error::GuestCapacity { .. } => "capacity",
                Error::InvalidResult | Error::GuestStatus { .. } => "invalid_result",
                Error::GuestLuaUtf8(_) | Error::GuestWasmUtf8(_) => "invalid",
                other => return super::refusal(other),
            })
        }
        result => panic!("{label} unexpected outcome {result:?}"),
    }
}
