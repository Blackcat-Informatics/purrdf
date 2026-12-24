// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 executable release observations. Only the authenticated input,
//! operation IRI and release identifier come from the selected job.

use super::super::{
    Action, Failure, Invocation, Operation, Request, guest, observation::FieldRange,
};
use super::{Admission, Error, File, Mode, Protection, ReadLimits, Release, ValueName, meter};
use crate::v2::{self, ReadCapacity, ReadGraph, fields::Fields};
use purrdf_hash::hex;
use purrdf_lex::json::Value as Json;

pub(super) fn definition(input: &[u8]) -> ValueName {
    let ReadGraph::Second(graph) = v2::read(input, ReadCapacity::default()).unwrap() else {
        panic!("expected a generation 2 release");
    };
    graph.require_current_registry().unwrap();
    let mut definitions = graph.blobs.iter().filter(|blob| {
        let mut fields = Fields::new(&blob.bytes);
        fields.record(10).is_ok() && fields.text().is_ok_and(|text| text == "gts2 state")
    });
    let definition = definitions.next().unwrap().name;
    assert!(definitions.next().is_none());
    definition
}

pub(in crate::v2) fn observe_executable(case: &Json, input: &[u8]) -> Json {
    let operation = case["operation"].as_str().unwrap();
    let pins = Admission {
        release: hex::decode_32(case["release"].as_str().unwrap()).unwrap(),
        definition: definition(input),
        previous: None,
    };
    let release = Release::admit(input, pins, ReadLimits::default(), &mut meter()).unwrap();
    let mut inspection = meter();
    let op = release
        .inspect_operation(operation, &mut inspection)
        .unwrap();
    assert!(inspection.guest_charges().is_none());
    let pin = |name: ValueName| {
        Json::array([
            Json::from(hex::encode(&name.digest)),
            Json::from(name.length),
        ])
    };
    let mut fields = vec![
        ("descriptor", Json::from(hex::encode(&op.descriptor))),
        ("runtime", Json::from(op.runtime)),
        ("code_available", Json::from(op.code_available)),
        ("code", pin(op.code)),
        ("definition", pin(op.definition)),
        ("schema", pin(op.schema)),
        ("layout", pin(op.layout)),
    ];
    match execute_crate(&release, pins, &op, operation) {
        Ok((image, results)) => {
            let mut expected_image = [0; 132];
            expected_image[30] = 46;
            assert_eq!(image, expected_image);
            let outputs = results.outputs().collect::<Vec<_>>();
            assert_eq!(outputs, [&[46, 0]]);
            assert_eq!(results.intents().len(), 0);
            fields.extend([
                ("invocation", Json::from("committed")),
                ("output_hex", Json::from(hex::encode(outputs[0]))),
                (
                    "image_digest",
                    Json::from(hex::encode(&ValueName::of(&image).digest)),
                ),
                (
                    "intents",
                    Json::array(results.intents().map(|(name, bytes)| {
                        Json::array([Json::from(name), Json::from(hex::encode(bytes))])
                    })),
                ),
            ]);
        }
        Err(Failure::Refused(Error::Incomplete)) => {
            fields.push(("invocation", Json::from("incomplete")));
        }
        Err(Failure::Refused(Error::Unsupported)) => {
            fields.push(("invocation", Json::from("unsupported")));
        }
        Err(error) => panic!("operation failed: {error:?}"),
    }
    Json::object(fields)
}

pub(super) fn crate_grant(op: &Operation<'_>) -> guest::Grant<'static> {
    const RANGE: &[FieldRange] = &[FieldRange {
        field: 2,
        first: 7,
        count: 1,
    }];
    guest::Grant {
        policy: ValueName::of(b"crate operation"),
        program: op.code,
        runtime: if op.runtime == "wasm-core-1" {
            guest::WASM
        } else {
            guest::LUA
        },
        budget: guest::Budget {
            execution: [1 << 22; 5],
            compilation: 1 << 20,
            compiler_memory: 1 << 20,
        },
        imports: &["input", "read", "write", "output"],
        reads: RANGE,
        writes: RANGE,
        effects: &[],
        disclose: true,
        authorize_bits: &|access, _| {
            if access.value.bits == 16 {
                Ok(())
            } else {
                Err(Error::Denied)
            }
        },
        cancelled: &|| false,
    }
}

fn execute_crate(
    release: &Release<'_>,
    pins: Admission,
    op: &Operation<'_>,
    operation: &str,
) -> Result<(Vec<u8>, guest::Results), Failure> {
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let base = initial
        .verify_installation(release, initial.bytes(), None, &mut meter())
        .unwrap();
    let mut file = File::new(initial.bytes(), &base.head());
    let call = Invocation {
        operation,
        descriptor: op.descriptor,
        inputs: &[&[2, 0]],
        observations: &[],
    };
    let request = Request {
        action: Action::Invoke(call),
        release: pins.release,
        definition: pins.definition,
        expected: 0,
        actor: [0x61; 32],
        audience: [0x62; 32],
        invocation: [0x69; 32],
    };
    let submit = |file: &mut File, m: &mut super::Meter| {
        release.transact(file, &request, Mode::Submit, Protection::Clear, m)
    };
    assert!(matches!(
        submit(&mut file, &mut meter()),
        Err(Failure::Refused(Error::Denied))
    ));
    let grant = crate_grant(op);
    file.guest = Some(grant);
    let mut original = file.clone();
    let mut work = meter();
    let publication = submit(&mut file, &mut work).inspect_err(|_| {
        assert_eq!(file.data, original.data);
        assert!(work.guest_charges().is_none());
    })?;
    let result = publication.execution.unwrap();
    assert_eq!(result.record().previous, base.head());
    assert_eq!(result.record().program, op.code);
    assert_eq!(result.outputs().collect::<Vec<_>>(), [&[46, 0]]);
    assert_eq!(result.intents().len(), 0);
    assert_eq!(result.record().charges.execution[4], 2);
    assert_eq!(work.guest_charges(), Some(result.record().charges));
    let recovered = release.recover(&file.data, None, &mut meter()).unwrap();
    assert_eq!(recovered.head(), publication.head);
    let mut retry = meter();
    let response = submit(&mut file, &mut retry).unwrap();
    assert!(response.recovered && response.execution.is_none());
    assert!(retry.guest_charges().is_none());
    let changed = Request {
        action: Action::Invoke(Invocation {
            inputs: &[&[3, 0]],
            ..call
        }),
        ..request
    };
    assert!(matches!(
        release.transact(
            &mut file,
            &changed,
            Mode::Submit,
            Protection::Clear,
            &mut meter()
        ),
        Err(Failure::Refused(Error::Conflict))
    ));
    original.guest = Some(guest::Grant {
        disclose: false,
        ..grant
    });
    assert!(matches!(
        submit(&mut original, &mut meter()),
        Err(Failure::Refused(Error::Denied))
    ));
    let mut limited = grant;
    limited.budget.execution[4] = 1;
    original.guest = Some(limited);
    let mut work = meter();
    assert!(matches!(
        submit(&mut original, &mut work),
        Err(Failure::Refused(Error::GuestCapacity {
            cost: guest::Cost::Dirty,
            requested: 2
        }))
    ));
    assert_eq!(work.guest_charges().unwrap().execution[4], 1);
    assert_eq!(original.data, initial.bytes());
    Ok((recovered.image.as_bytes().to_vec(), result))
}

// Each program runs through a newly committed registry 3 descriptor and
// the public transaction path. The host permits just the first of the
// descriptor's two contiguous indexes.
fn run_program(
    runtime: &'static str,
    code: &[u8],
    configure: impl FnOnce(&mut guest::Grant<'static>),
) -> (Result<guest::Results, Failure>, Option<guest::Budget>) {
    let (writer, pins) = super::operation_writer(
        false,
        Some(super::Program {
            runtime,
            code,
            ..Default::default()
        }),
    );
    let prefix = writer.into_inner();
    let release = Release::admit(&prefix, pins, ReadLimits::default(), &mut meter()).unwrap();
    let operation = "https://example.org/execute";
    let op = release.inspect_operation(operation, &mut meter()).unwrap();
    let mut grant = crate_grant(&op);
    grant.imports = &["read", "input", "write", "output", "effect"];
    grant.effects = &["notify"];
    grant.writes = &[
        FieldRange {
            field: 1,
            first: 0,
            count: 3,
        },
        FieldRange {
            field: 2,
            first: 7,
            count: 1,
        },
    ];
    grant.authorize_bits = &|access, _| {
        if access.presence.is_some_and(|span| span.mask(128) != 0b010) {
            Err(Error::Denied)
        } else {
            Ok(())
        }
    };
    configure(&mut grant);
    let input = u64::MAX.to_le_bytes();
    let request = Request {
        action: Action::Invoke(Invocation {
            operation,
            descriptor: op.descriptor,
            inputs: &[&input],
            observations: &[],
        }),
        release: pins.release,
        definition: pins.definition,
        expected: 0,
        actor: [0x61; 32],
        audience: [0x62; 32],
        invocation: [0x69; 32],
    };
    let original = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let base = release
        .recover(original.bytes(), None, &mut meter())
        .unwrap();
    let mut file = File::new(original.bytes(), &base.head());
    file.fence = Some(1);
    file.guest = Some(grant);
    let mut work = meter();
    let submit = |file: &mut File, work: &mut super::Meter| {
        release.transact(file, &request, Mode::Submit, Protection::Clear, work)
    };
    let mut interrupted = file.clone();
    let publication = submit(&mut file, &mut work);
    let charges = work.guest_charges();
    match publication {
        Err(failure) => {
            assert_eq!(file.data, original.bytes());
            assert_eq!(file.writes, 0);
            (Err(failure), charges)
        }
        Ok(published) => {
            let result = published.execution.unwrap();
            assert_eq!(*result.head(), published.head);
            assert_eq!(
                result.head().request,
                request.identity(&mut meter()).unwrap()
            );
            assert_eq!(result.record().policy, grant.policy);
            assert_eq!(result.record().actor, request.actor);
            assert_eq!(result.record().audience, request.audience);
            assert_eq!(result.record().program, ValueName::of(code));
            assert_eq!(result.record().descriptor, op.descriptor);
            assert_eq!(result.record().previous, base.head());
            assert_eq!(result.record().runtime, grant.runtime);
            let recovered = release.recover(&file.data, None, &mut meter()).unwrap();
            assert_eq!(recovered.image.as_bytes()[30..32], [46, 0]);
            assert_eq!(recovered.image.as_bytes()[128], 0b111);
            // Loss of the last barrier response withholds results. An
            // authorized recovery needs no runtime and returns no effects.
            interrupted.fail_flush = Some(3);
            let mut replay = meter();
            assert!(matches!(
                submit(&mut interrupted, &mut replay),
                Err(Failure::Indeterminate(_))
            ));
            assert_eq!(replay.guest_charges(), charges);
            interrupted.guest = None;
            let writes = interrupted.writes;
            let mut retry = meter();
            let decision = release
                .transact(
                    &mut interrupted,
                    &request,
                    Mode::Resolve,
                    Protection::Clear,
                    &mut retry,
                )
                .unwrap();
            assert_eq!(decision.head, published.head);
            assert!(decision.recovered && decision.execution.is_none());
            assert!(retry.guest_charges().is_none());
            assert_eq!(interrupted.writes, writes);
            (Ok(result), charges)
        }
    }
}

fn lua(
    source: &str,
    configure: impl FnOnce(&mut guest::Grant<'static>),
) -> (Result<guest::Results, Failure>, Option<guest::Budget>) {
    let program = format!("return {{run=function(h) {source} end}}");
    run_program("lua-5.4", program.as_bytes(), configure)
}

#[test]
fn a_fault_after_staging_withholds_the_image_outputs_and_ordered_intents() {
    let updates = "local x=gts.input(h,0)
        gts.write(h,2,7,1,char(1,46,0))
        gts.write(h,1,1,1,char(1,0,0))
        gts.output(h,0,x)
        gts.effect(h,0,gts.read(h,2,7,1))
        gts.effect(h,0,x)";
    let program = format!("--[note]\n{updates} return 0");
    assert!(matches!(
        lua("--[=[long comment]=]\nreturn 0", |_| {}).0,
        Err(Failure::Refused(Error::Unsupported))
    ));
    let (success, charges) = lua(&program, |_| {});
    let result = success.unwrap();
    let wide = u64::MAX.to_le_bytes();
    assert_eq!(result.outputs().collect::<Vec<_>>(), [&wide]);
    assert_eq!(
        result.intents().collect::<Vec<_>>(),
        [("notify", &[1, 46, 0][..]), ("notify", &wide)]
    );
    assert_eq!(charges, Some(result.record().charges));
    check_delivery(result);
    let (failed, debits) = lua(&format!("{updates} return 7//0"), |_| {});
    assert!(matches!(failed, Err(Failure::Refused(Error::Trap))));
    assert_eq!(debits.unwrap().execution[3..], [19, 5]);
    assert!(matches!(
        lua(&program, |grant| grant.effects = &[]).0,
        Err(Failure::Refused(Error::Denied))
    ));
    assert!(matches!(
        lua(&program, |grant| grant.cancelled = &|| true).0,
        Err(Failure::Refused(Error::Cancelled))
    ));
}

// The destination can record a notification even when its reply is lost.
// Keep the reservation ledger independent of the destination's evidence.
struct Notifications {
    witness: super::super::Head,
    claims: Vec<(guest::EffectKey, Option<guest::Resolution>)>,
    received: Vec<(guest::EffectKey, Vec<u8>)>,
}

impl guest::EffectHost for Notifications {
    fn reserve<'a>(
        &'a mut self,
        effect: &'a guest::Effect<'_>,
    ) -> Result<guest::Reservation<impl FnOnce() -> Result<guest::Resolution, Error> + 'a>, Error>
    {
        if effect.head != &self.witness
            || effect.record.actor != [0x61; 32]
            || effect.record.audience != [0x62; 32]
            || effect.record.policy != ValueName::of(b"crate operation")
            || effect.label != "notify"
        {
            return Err(Error::Denied);
        }
        for &(key, outcome) in &self.claims {
            if key == effect.key {
                return Ok(outcome.map_or(guest::Reservation::Pending, guest::Reservation::Settled));
            }
        }
        self.claims.push((effect.key, None));
        Ok(guest::Reservation::Fresh(move || {
            self.received.push((effect.key, effect.bytes.to_vec()));
            if effect.key.ordinal == 0 {
                return Err(Error::Unproven);
            }
            Ok(guest::Resolution::Delivered)
        }))
    }

    fn settle(&mut self, key: guest::EffectKey, outcome: guest::Resolution) -> Result<(), Error> {
        if self.lookup(key)? != outcome {
            return Err(Error::Conflict);
        }
        let (_, slot) = self
            .claims
            .iter_mut()
            .find(|item| item.0 == key)
            .ok_or(Error::Unproven)?;
        if slot.is_some_and(|prior| prior != outcome) {
            return Err(Error::Conflict);
        }
        *slot = Some(outcome);
        Ok(())
    }

    fn lookup(&mut self, key: guest::EffectKey) -> Result<guest::Resolution, Error> {
        if self.received.iter().any(|item| item.0 == key) {
            return Ok(guest::Resolution::Delivered);
        }
        Err(Error::Unproven)
    }
}

// Both calls have the same label. Each ordinal must be consumed at most
// once, even if the first call loses its response and the host restarts.
fn check_delivery(result: guest::Results) {
    use guest::{Delivery, EffectKey, Resolution};
    let mut host = Notifications {
        witness: result.record().previous,
        claims: Vec::new(),
        received: Vec::new(),
    };
    assert!(matches!(result.dispatch(0, &mut host), Err(Error::Denied)));
    host.witness = *result.head();
    assert!(matches!(result.dispatch(2, &mut host), Err(Error::Invalid)));
    assert!(host.claims.is_empty() && host.received.is_empty());
    let first = EffectKey {
        release: host.witness.release,
        invocation: [0x69; 32],
        ordinal: 0,
    };
    let second = EffectKey {
        ordinal: 1,
        ..first
    };
    for _ in 0..2 {
        assert!(matches!(
            result.dispatch(0, &mut host).unwrap(),
            Delivery::Uncertain { key, .. } if key == first
        ));
        assert!(matches!(
            result.dispatch(1, &mut host).unwrap(),
            Delivery::Settled(Resolution::Delivered)
        ));
    }
    assert_eq!(host.claims[0], (first, None));
    drop(result);
    assert_eq!(first.reconcile(&mut host).unwrap(), Resolution::Delivered);
    assert_eq!(host.claims[0], (first, Some(Resolution::Delivered)));
    assert_eq!(
        host.received,
        [(first, vec![1, 46, 0]), (second, vec![255; 8])]
    );
}

#[test]
fn malformed_calls_consume_one_call_and_cannot_touch_a_neighbour() {
    let bad_handle = "return gts.read(0,2,7,1)";
    let (failure, charges) = lua(bad_handle, |_| {});
    assert!(matches!(failure, Err(Failure::Refused(Error::Trap))));
    assert_eq!(charges.unwrap().execution[2], 1);
    assert!(matches!(
        lua(bad_handle, |g| g.budget.execution[2] = 0).0,
        Err(Failure::Refused(Error::GuestCapacity {
            cost: guest::Cost::Calls,
            requested: 1
        }))
    ));
    for source in [
        "return char(256)",
        "return gts.write(h,2,7,1,char(2,46,0))",
        "return gts.write(h,2,7,1,char(1,46))",
    ] {
        let (failure, charges) = lua(source, |g| g.budget.execution[4] = 0);
        assert!(
            matches!(failure, Err(Failure::Refused(Error::Trap))),
            "{source}"
        );
        assert_eq!(charges.unwrap().execution[4], 0);
    }
    let bulk = "return gts.write(h,2,7,2,char(1,46,0,1,47,0))";
    let (failure, charges) = lua(bulk, |g| g.budget.execution[4] = 0);
    assert!(matches!(failure, Err(Failure::Refused(Error::Denied))));
    assert_eq!(charges.unwrap().execution[4], 0);
    let neighbour = "return gts.write(h,1,0,1,char(0,0,0))";
    let (failure, charges) = lua(neighbour, |_| {});
    assert!(matches!(failure, Err(Failure::Refused(Error::Denied))));
    assert_eq!(charges.unwrap().execution[4], 0);
}

#[test]
fn compilation_and_initialization_fail_before_guest_calls() {
    // A legal 65536-page minimum must hit the small memory allowance
    // before narrowing the byte count to a host pointer width.
    let large = b"\0asm\x01\0\0\0\x01\x06\x01\x60\x01\x7f\x01\x7f\x03\x02\x01\0\
        \x05\x08\x01\x01\x80\x80\x04\x80\x80\x04\x07\x10\x02\x06memory\x02\0\x03run\0\0\
        \x0a\x06\x01\x04\0\x41\0\x0b";
    let (failure, charges) = run_program("wasm-core-1", large, |_| {});
    assert!(
        matches!(failure, Err(Failure::Refused(Error::GuestCapacity {
        cost: guest::Cost::Memory, requested
    })) if requested == (1 << 32) + 25)
    );
    assert_eq!(charges.unwrap().execution[2], 0);
    for (source, code) in [
        (b"\xff".as_slice(), "std-utf8"),
        (b"return 9223372036854775808", "std-integer-parse"),
    ] {
        let (failure, charges) = run_program("lua-5.4", source, |_| {});
        let Err(Failure::Refused(error)) = failure else {
            panic!("invalid Lua chunk")
        };
        assert_eq!(
            purrdf_testkit::error_capture::Capture::read(&error)
                .child("cause")
                .code,
            code
        );
        assert_eq!(charges.unwrap().execution[2], 0);
    }
    for (runtime, source) in INVALID_PROGRAMS {
        let (failure, charges) = run_program(runtime, source, |_| {});
        assert!(matches!(failure, Err(Failure::Refused(Error::Invalid))));
        assert_eq!(charges.unwrap().execution[2], 0);
    }
    let source = "return gts.read(h,2,7,1)";
    let (failure, charges) = lua(source, |grant| grant.budget.compilation = 0);
    assert!(matches!(
        failure,
        Err(Failure::Refused(Error::GuestCapacity {
            cost: guest::Cost::Compilation,
            ..
        }))
    ));
    assert_eq!(charges.unwrap().execution[2], 0);
    let (failure, charges) = lua(source, |grant| grant.budget.execution[1] = 25);
    assert!(matches!(
        failure,
        Err(Failure::Refused(Error::GuestCapacity {
            cost: guest::Cost::Memory,
            ..
        }))
    ));
    assert_eq!(charges.unwrap().execution[2], 0);
    let (failure, charges) = lua(source, |grant| grant.runtime.meter += 1);
    assert!(matches!(failure, Err(Failure::Refused(Error::Unsupported))));
    assert_eq!(charges, None);
    let (failure, charges) = lua(source, |grant| grant.program = ValueName::of(b"other"));
    assert!(matches!(failure, Err(Failure::Refused(Error::Mismatch))));
    assert_eq!(charges, None);
    let (failure, charges) = lua(source, |grant| grant.imports = &["write"]);
    assert!(matches!(failure, Err(Failure::Refused(Error::Denied))));
    assert_eq!(charges.unwrap().execution[2], 0);
}

#[test]
fn wasm_checks_the_full_region_and_the_transfer_width_before_copying() {
    for (address, capacity, trapped) in [(0_u8, 2_u8, true), (0x7f, 3, true), (0, 3, false)] {
        let (result, charges) = run_program("wasm-core-1", &wasm_read(address, capacity), |_| {});
        assert_eq!(charges.unwrap().execution[2], 1);
        // A successful read returns its byte count, a nonzero entry status.
        if trapped {
            assert!(matches!(result, Err(Failure::Refused(Error::Trap))));
        } else {
            let Err(Failure::Refused(error)) = result else {
                panic!("nonzero guest status")
            };
            let fields = purrdf_testkit::error_capture::Capture::read(&error);
            assert!(matches!(
                fields.field("status"),
                purrdf_hash::error::ErrorValue::Signed(3)
            ));
            assert!(matches!(
                fields.field("actual"),
                purrdf_hash::error::ErrorValue::Unsigned(0)
            ));
            assert!(matches!(
                fields.field("expected"),
                purrdf_hash::error::ErrorValue::Unsigned(1)
            ));
        }
    }
}

#[test]
fn wasm_helper_loop_updates_packed_state_and_stops_at_the_first_refused_instruction() {
    // The helper increments a mutable global from 44 to 46. The entry
    // stores its result in an initialized transfer, writes both fields
    // and returns the full unsigned word through the output import.
    // The table and element sections each contain an empty vector.
    let mut module = *b"\x00\x61\x73\x6d\x01\x00\x00\x00\x01\x18\x03\x60\x06\x7f\x7f\x7f\
        \x7f\x7f\x7f\x01\x7f\x60\x04\x7f\x7f\x7f\x7f\x01\x7f\x60\x01\x7f\
        \x01\x7f\x02\x1a\x02\x03\x67\x74\x73\x05\x77\x72\x69\x74\x65\x00\
        \x00\x03\x67\x74\x73\x06\x6f\x75\x74\x70\x75\x74\x00\x01\x03\x03\
        \x02\x02\x02\x04\x01\x00\x05\x04\x01\x01\x01\x02\x06\x06\x01\x7f\
        \x01\x41\x2c\x0b\x07\x10\x02\x06\x6d\x65\x6d\x6f\x72\x79\x02\x00\
        \x03\x72\x75\x6e\x00\x03\x09\x01\x00\x0a\x55\x02\x15\x00\x03\x40\
        \x23\x00\x41\x01\x6a\x24\x00\x23\x00\x41\x2e\x49\x0d\x00\x0b\x23\
        \x00\x0b\x3d\x00\x41\x01\x20\x00\x10\x02\x3a\x00\x00\x20\x00\x41\
        \x02\x41\x07\x41\x01\x41\x00\x41\x03\x10\x00\x1a\x20\x00\x41\x01\
        \x41\x01\x41\x01\x41\x03\x41\x03\x10\x00\x1a\x41\x08\x42\x7f\x37\
        \x03\x00\x20\x00\x41\x00\x41\x08\x41\x08\x10\x01\x1a\x41\x00\x0b\
        \x0b\x0c\x01\x00\x41\x00\x0b\x06\x01\x00\x00\x01\x00\x00";
    let (publication, charges) = run_program("wasm-core-1", &module, |_| {});
    let result = publication.unwrap();
    assert_eq!(result.outputs().next().unwrap(), u64::MAX.to_le_bytes());
    let budget = charges.unwrap().execution[0];
    // A branch to the loop instead of a conditional branch never exits.
    module[124] = 0x0c;
    let (failure, charges) =
        run_program("wasm-core-1", &module, |g| g.budget.execution[0] = budget);
    assert!(
        matches!(failure, Err(Failure::Refused(Error::GuestCapacity {
        cost: guest::Cost::Instructions, requested
    })) if requested == budget + 1)
    );
    assert_eq!(charges.unwrap().execution[2], 0);
}

#[test]
fn lua_initialization_precedes_the_handle_and_loop_reuses_only_lexical_locals() {
    let program = b"local start=byte(char(44),1)
        return {run=function(h)
            local x = gts.input(h,0)
            while start < 46 do
                local y = start + 1
                start = y
            end
            if start == 46 then
                gts.write(h,2,7,1,char(1,start,0))
                gts.write(h,1,1,1,char(1,0,0))
            else return end
            gts.output(h,0,x)
            return 0
        end}";
    let (ok, charges) = run_program("lua-5.4", program, |_| {});
    assert_eq!(
        ok.unwrap().outputs().next().unwrap(),
        u64::MAX.to_le_bytes()
    );
    let budget = charges.unwrap().execution[0];
    // Lookup happens only after the top level finishes. A missing
    // entry cannot mask an earlier fuel refusal or initialization trap.
    let spinning = b"while true do end return {other=function(h) return 0 end}";
    let (failure, charges) = run_program("lua-5.4", spinning, |g| g.budget.execution[0] = budget);
    assert!(
        matches!(failure, Err(Failure::Refused(Error::GuestCapacity {
        cost: guest::Cost::Instructions, requested
    })) if requested == budget+1)
    );
    assert_eq!(charges.unwrap().execution[2], 0);
    for statement in ["return", "return;"] {
        assert!(matches!(
            lua(statement, |_| {}).0,
            Err(Failure::Refused(Error::InvalidResult))
        ));
    }
    let missing = b"return {other=function(h) return 0 end}";
    assert!(matches!(
        run_program("lua-5.4", missing, |_| {}).0,
        Err(Failure::Refused(Error::InvalidResult))
    ));
    let invalid = b"local x=gts.input(1,0) return {other=function(h) return 0 end}";
    let (failure, charges) = run_program("lua-5.4", invalid, |_| {});
    assert!(matches!(failure, Err(Failure::Refused(Error::Trap))));
    assert_eq!(charges.unwrap().execution[2], 1);
}

pub(super) fn add_indexes(writer: &mut v2::SegmentWriter<Vec<u8>>, code: &[u8], blob: [u8; 32]) {
    // The code follows the four definition assets and precedes the descriptor.
    let law = v2::SummaryLaw::Candidate;
    writer
        .add_summary(&v2::SegmentSummary {
            first_frame: 4,
            frame_count: 1,
            value_range: None,
            membership: Some(v2::Membership {
                law,
                filter: v2::MembershipFilter::new(128, 1, [0; 8]).unwrap(),
            }),
        })
        .unwrap();
    writer
        .add_string_index(&v2::StringIndex {
            target_position: 4,
            member: None,
            target_name: blob,
            target_length: code.len() as u64,
            law,
            filter: v2::UnitFilter::for_unit(code, 0).unwrap(),
        })
        .unwrap();
    writer
        .add_source_index(&v2::SourceIndex {
            family: v2::SourceIndexFamily::Binding,
            law,
            first_frame: 4,
            frame_count: 1,
            groups: vec![v2::PostingGroup {
                key: v2::blob_declaration_key(&blob).to_vec(),
                position: 4,
                ordinals: vec![0],
            }],
        })
        .unwrap();
}

#[test]
fn metadata_selection_and_inspection_leave_invalid_lua_inert() {
    let program = super::Program {
        runtime: "lua-5.4",
        code: b"return @ invalid source",
        indexed: true,
        ..Default::default()
    };
    let (writer, pins) = super::operation_writer(false, Some(program));
    let bytes = writer.into_inner();
    let mut work = meter();
    let limits = ReadLimits::default();
    let release = Release::admit(&bytes, pins, limits, &mut work).unwrap();
    let iri = "https://example.org/execute";
    let op = release.inspect_operation(iri, &mut work).unwrap();
    assert!(op.code_available);
    assert_eq!(op.code, ValueName::of(program.code));
    let ReadGraph::Second(graph) = v2::read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("generation 2");
    };
    graph.require_current_registry().unwrap();
    let summary = &graph.summaries()[0];
    let test = v2::SummaryTest::Term(v2::TermKey::Iri(iri));
    let plan = graph
        .select_summary(summary.segment(), &summary.identifier().unwrap(), &test)
        .unwrap();
    assert!(!plan.exclude);
    let signatures = v2::SignatureInputs::default();
    let audience = b"inspection";
    let strings = v2::WholeSubstringRead::read(&bytes, limits, &signatures, audience).unwrap();
    let unit = strings
        .occurrences(audience)
        .find(|unit| unit.name == op.code)
        .unwrap();
    assert!(
        strings
            .probe(unit, audience, b"invalid", 1024)
            .index_id
            .is_some()
    );
    let sources = v2::BindingSourceRead::read(&bytes, limits, &signatures, None, audience).unwrap();
    let index = sources.indexes(audience).next().unwrap();
    let probe = v2::BindingSourceProbe::Declaration(&op.code.digest);
    let source = sources.select(index, audience, probe, 1024, 1).unwrap();
    assert_eq!(source.locations, [[4, 0]]);
    assert!(work.guest_charges().is_none());
}

#[test]
fn inspection_requires_one_visible_descriptor_for_the_operation() {
    for suppressed in [true, false] {
        let program = super::Program {
            runtime: "lua-5.4",
            code: b"return {}",
            suppress_duplicate: Some(suppressed),
            ..Default::default()
        };
        let (writer, pins) = super::operation_writer(false, Some(program));
        let bytes = writer.into_inner();
        let release = Release::admit(&bytes, pins, ReadLimits::default(), &mut meter()).unwrap();
        let result = release.inspect_operation("https://example.org/execute", &mut meter());
        if suppressed {
            assert!(result.unwrap().code_available);
        } else {
            assert!(matches!(result, Err(Error::Mismatch)));
        }
    }
}

#[test]
fn invoking_a_stale_descriptor_requires_available_code_before_pin_comparison() {
    for missing in [true, false] {
        let program = super::Program {
            runtime: "lua-5.4",
            code: b"return {}",
            descriptor: super::Descriptor::StaleSchema,
            missing,
            ..Default::default()
        };
        let (writer, pins) = super::operation_writer(false, Some(program));
        let bytes = writer.into_inner();
        let mut work = meter();
        let release = Release::admit(&bytes, pins, ReadLimits::default(), &mut work).unwrap();
        let error = release
            .operation("https://example.org/execute", true, &mut work)
            .unwrap_err();
        assert!(matches!(
            (missing, error),
            (true, Error::Incomplete) | (false, Error::Mismatch)
        ));
        assert!(work.guest_charges().is_none());
    }
}

mod publication;
pub(in crate::v2) use publication::observe as observe_publication;
const INVALID_PROGRAMS: [(&str, &[u8]); 2] = [
    ("lua-5.4", b"return {run=function(h) return @ end}"),
    (
        "wasm-core-1",
        b"\0asm\x01\0\0\0\x01\x05\xff\xff\xff\xff\x0f",
    ),
];
fn wasm_read(address: u8, capacity: u8) -> Vec<u8> {
    wasm_transfer(b"\x02\x0c\x01\x03gts\x04read\0\0", address, capacity)
}

// One memory and an entry returning the imported transfer for field 2, index 7.
fn wasm_transfer(import: &[u8], address: u8, capacity: u8) -> Vec<u8> {
    const TYPES: &[u8] = b"\0asm\x01\0\0\0\
        \x01\x10\x02\x60\x06\x7f\x7f\x7f\x7f\x7f\x7f\x01\x7f\x60\x01\x7f\x01\x7f";
    const ENTRY: &[u8] = b"\x03\x02\x01\x01\x05\x04\x01\x01\x01\x01\
        \x07\x10\x02\x06memory\x02\0\x03run\0\x01";

    let body = [
        10, 18, 1, 16, 0, 0x20, 0, 0x41, 2, 0x41, 7, 0x41, 1, 0x41, address, 0x41, capacity, 0x10,
        0, 0x0b,
    ];

    [TYPES, import, ENTRY, &body].concat()
}
