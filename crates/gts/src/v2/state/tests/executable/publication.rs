// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 publication operations. Use fresh storage for each language and
//! each interrupted commit. No operation takes a working file as input.

use super::super::{Parameters, Program, operation_writer};
use super::{
    Admission, Error, Failure, File, Json, Mode, Protection, ReadLimits, Release, Request,
    ValueName, crate_grant, definition, guest, hex, meter, wasm_read,
};
use crate::v2::state::{Action, Bank, Invocation, Publication};

pub(in crate::v2) fn observe(case: &Json, releases: &[(&Json, Vec<u8>)]) -> Json {
    assert_eq!(case["input"].as_str(), Some("operation"));
    let label = case["label"].as_str().unwrap();
    match label {
        "negative" | "minimum" | "divide-zero" | "shift" | "negative-shift" | "wrap" => {
            arithmetic(label, case)
        }
        "small-buffer" | "lua-char" | "bad-transfer" | "syntax" => malformed(label),
        _ => {
            let mut common = None;
            for (record, bytes) in releases {
                let pins = Admission {
                    release: hex::decode_32(record["release"].as_str().unwrap()).unwrap(),
                    definition: definition(bytes),
                    previous: None,
                };
                let release =
                    Release::admit(bytes, pins, ReadLimits::default(), &mut meter()).unwrap();
                let observed =
                    publication(label, &release, pins, record["operation"].as_str().unwrap());
                if let Some(first) = &common {
                    assert_eq!(first, &observed, "{label}");
                } else {
                    common = Some(observed);
                }
            }
            common.unwrap()
        }
    }
}

fn arithmetic(label: &str, case: &Json) -> Json {
    let field = match label {
        "wrap" => "add",
        "shift" | "negative-shift" => "left_shift",
        _ => "operands",
    };
    let [a, b] = case[field].as_array().unwrap().as_slice() else {
        panic!("two operands")
    };
    let (a, b) = (a.as_i64().unwrap(), b.as_i64().unwrap());
    let value = |result| match result {
        Ok(n) => Json::from(n),
        Err(Error::Trap) => Json::from("trap"),
        Err(failure) => panic!("integer operation: {failure:?}"),
    };
    let wasm = |op| {
        value(guest::arithmetic(op, a.cast_unsigned(), b.cast_unsigned()).map(u64::cast_signed))
    };
    let lua = |op| value(guest::calculate(op, a, b));
    let pair =
        |opcode, operator| Json::object([("wasm_i64", wasm(opcode)), ("lua", lua(operator))]);
    match label {
        "wrap" => pair(0x7c, "+"),
        "shift" | "negative-shift" => pair(0x86, "<<"),
        "divide-zero" => Json::object([("wasm_div", wasm(0x7f)), ("lua_div", lua("//"))]),
        "negative" => Json::object([
            ("wasm_div_rem", Json::array([wasm(0x7f), wasm(0x81)])),
            ("lua_div_rem", Json::array([lua("//"), lua("%")])),
        ]),
        "minimum" => Json::object([
            ("wasm_i64_div", wasm(0x7f)),
            ("wasm_i64_rem", wasm(0x81)),
            ("lua_div_rem", Json::array([lua("//"), lua("%")])),
        ]),
        _ => unreachable!(),
    }
}

fn invalid_call(runtime: &str, code: &[u8]) -> (Failure, Option<guest::Budget>) {
    let (writer, pins) = operation_writer(
        false,
        Some(Program {
            runtime,
            code,
            parameters: Parameters::Minutes,
            ..Default::default()
        }),
    );
    let bytes = writer.into_inner();
    let release = Release::admit(&bytes, pins, ReadLimits::default(), &mut meter()).unwrap();
    let operation = "https://example.org/execute";
    let op = release.inspect_operation(operation, &mut meter()).unwrap();
    let original = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let base = release
        .recover(original.bytes(), None, &mut meter())
        .unwrap();
    let mut file = File::new(original.bytes(), &base.head());
    file.guest = Some(crate_grant(&op));
    let mut work = meter();
    let request = request(pins, operation, op.descriptor);
    let result = release.transact(
        &mut file,
        &request,
        Mode::Submit,
        Protection::Clear,
        &mut work,
    );
    assert_eq!(file.writes, 0);
    assert_eq!(file.data, original.bytes());
    (
        result.expect_err("invalid program or call"),
        work.guest_charges(),
    )
}

fn malformed(label: &str) -> Json {
    match label {
        "small-buffer" => {
            let before = guest::READ_BYTES.get();
            let (outcome, charges) = invalid_call("wasm-core-1", &wasm_read(0, 2));
            assert!(matches!(outcome, Failure::Refused(Error::Trap)));
            assert_eq!(charges.unwrap().execution[2], 1);
            Json::object([
                ("status", Json::from("trap")),
                ("copied", Json::from(guest::READ_BYTES.get() - before)),
            ])
        }
        "bad-transfer" => {
            let mut wasm = super::wasm_transfer(b"\x02\x0d\x01\x03gts\x05write\0\0", 0, 3);
            // Active data at offset zero with an invalid presence byte.
            wasm.extend_from_slice(b"\x0b\x09\x01\0\x41\0\x0b\x03\x02\x2e\0");
            let lua = b"return {run=function(h) return gts.write(h,2,7,1,char(2,46,0)) end}";
            let trial = |runtime, code: &[u8], calls| {
                let (outcome, charges) = invalid_call(runtime, code);
                assert!(matches!(outcome, Failure::Refused(Error::Trap)));
                let execution = charges.unwrap().execution;
                assert_eq!((execution[2], execution[4]), (calls, 0));
                execution[4]
            };
            let staged = trial("wasm-core-1", &wasm, 1);
            // Lua also charges the call to char that builds the transfer.
            assert_eq!(trial("lua-5.4", lua, 2), staged);
            Json::object([
                ("status", Json::from("trap")),
                ("staged", Json::from(staged)),
            ])
        }
        "lua-char" => {
            assert!(matches!(
                invalid_call("lua-5.4", b"return {run=function(h) return char(256) end}").0,
                Failure::Refused(Error::Trap)
            ));
            Json::from("trap")
        }
        "syntax" => {
            for (runtime, bytes) in super::INVALID_PROGRAMS {
                let result = invalid_call(runtime, bytes);
                assert!(matches!(result.0, Failure::Refused(Error::Invalid)));
            }
            Json::from("invalid")
        }
        _ => unreachable!(),
    }
}

fn request(pins: Admission, operation: &str, descriptor: [u8; 32]) -> Request<'_> {
    Request {
        action: Action::Invoke(Invocation {
            operation,
            descriptor,
            inputs: &[&[2, 0]],
            observations: &[],
        }),
        release: pins.release,
        definition: pins.definition,
        expected: 0,
        actor: [0x61; 32],
        audience: [0x62; 32],
        invocation: [0x69; 32],
    }
}

fn publication(label: &str, release: &Release<'_>, pins: Admission, operation: &str) -> Json {
    let op = release.inspect_operation(operation, &mut meter()).unwrap();
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let base = initial
        .verify_installation(release, initial.bytes(), None, &mut meter())
        .unwrap();
    let mut file = File::new(initial.bytes(), &base.head());
    let request = request(pins, operation, op.descriptor);
    let mut grant = crate_grant(&op);
    let submit = |file: &mut File, work: &mut super::super::Meter| {
        release.transact(file, &request, Mode::Submit, Protection::Clear, work)
    };
    match label {
        "compile" => {
            // Exercise the same pinned program first with the full allowance.
            let mut warm = file.clone();
            warm.guest = Some(grant);
            submit(&mut warm, &mut meter()).unwrap();
            grant.budget.compilation = 0;
        }
        "initialize" => grant.budget.execution[1] = 19,
        "meter" => grant.runtime.meter += 1,
        "equivalent" => {}
        "flush-retry" | "flush-restart" | "flush-lost" | "flush-corrupt" => {
            file.fail_flush = Some(3);
        }
        _ => panic!("unknown operation {label}"),
    }
    file.guest = Some(grant);
    let entries = guest::ENTRY_CALLS.get();
    let mut work = meter();
    let outcome = submit(&mut file, &mut work);
    match label {
        "equivalent" => {
            let published = outcome.unwrap();
            let verified = release.recover(&file.data, None, &mut meter()).unwrap();
            assert_eq!(verified.head(), published.head);
            let results = published.execution.unwrap();
            let mut outputs = results.outputs();
            let output = outputs.next().unwrap();
            assert_eq!(outputs.next(), None);
            return Json::object([
                ("output_hex", Json::from(hex::encode(output))),
                (
                    "image_digest",
                    Json::from(hex::encode(
                        &ValueName::of(verified.image.as_bytes()).digest,
                    )),
                ),
                (
                    "intents",
                    Json::array(results.intents().map(|(name, bytes)| {
                        Json::array([Json::from(name), Json::from(hex::encode(bytes))])
                    })),
                ),
            ]);
        }
        "compile" | "initialize" => {
            let expected = if label == "compile" {
                guest::Cost::Compilation
            } else {
                guest::Cost::Memory
            };
            assert!(
                matches!(outcome,Err(Failure::Refused(Error::GuestCapacity{cost,..})) if cost==expected)
            );
            assert_eq!(file.data, initial.bytes());
            return Json::object([
                ("status", Json::from("capacity")),
                (
                    "entry_calls",
                    Json::from(guest::ENTRY_CALLS.get() - entries),
                ),
            ]);
        }
        "meter" => {
            assert!(matches!(outcome, Err(Failure::Refused(Error::Unsupported))));
            assert_eq!(file.writes, 0);
            assert!(work.guest_charges().is_none());
            return Json::from("unsupported");
        }
        _ => {}
    }
    assert!(matches!(
        outcome,
        Err(Failure::Indeterminate(Error::Storage(_)))
    ));
    assert_eq!((file.bytes, file.flushes), (337, 3));
    assert_eq!(guest::ENTRY_CALLS.get() - entries, 1);
    let mut restart = File::new(&file.data, &base.head());
    match label {
        "flush-retry" => restart.fail_flush = Some(1),
        "flush-lost" => {
            let decision = base.extents.get(Bank::One, 2).unwrap();
            let span = decision.start..decision.end;
            restart.data[span.clone()].copy_from_slice(&initial.bytes()[span]);
        }
        "flush-corrupt" => restart.data[base.extents.get(Bank::One, 0).unwrap().payload] ^= 1,
        "flush-restart" => {}
        _ => unreachable!(),
    }
    let entries = guest::ENTRY_CALLS.get();
    let mut retry = meter();
    let resolved = release.transact(
        &mut restart,
        &request,
        Mode::Resolve,
        Protection::Clear,
        &mut retry,
    );
    assert_eq!((restart.writes, restart.flushes), (0, 1));
    assert!(retry.guest_charges().is_none());
    recovery_fields(label, resolved, entries)
}

fn recovery_fields(label: &str, resolved: Result<Publication, Failure>, entries: usize) -> Json {
    let mut fields = vec![(
        "additional_guest_calls",
        Json::from(guest::ENTRY_CALLS.get() - entries),
    )];
    let execution = match (label, resolved) {
        ("flush-restart", Ok(published)) => {
            assert!(published.recovered);
            fields.extend([
                ("status", Json::from("committed")),
                ("generation", Json::from(published.head.generation)),
            ]);
            published.execution
        }
        ("flush-corrupt", Err(Failure::Indeterminate(Error::Invalid))) => {
            fields.push(("diagnostic", Json::from("invalid")));
            fields.push(("status", Json::from("indeterminate")));
            None
        }
        ("flush-lost", Err(Failure::Indeterminate(Error::Unproven)))
        | ("flush-retry", Err(Failure::Indeterminate(Error::Storage(_)))) => {
            fields.push(("status", Json::from("indeterminate")));
            None
        }
        _ => panic!("unexpected recovery for {label}"),
    };
    fields.extend([
        (
            "outputs",
            Json::from(execution.as_ref().map_or(0, |e| e.outputs().len())),
        ),
        (
            "effects",
            Json::from(execution.as_ref().map_or(0, |e| e.intents().len())),
        ),
    ]);
    Json::object(fields)
}
