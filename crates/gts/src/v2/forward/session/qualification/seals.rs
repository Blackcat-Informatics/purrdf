// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 companion results from the supplied whole-file inputs.

use super::{
    Json, dependencies, framing, graph, hex,
    prefix::{array, optional, uint},
    registry, signatures, text,
};
use crate::v2::{
    FrameField, FrameType, Header, Item, RdfGraph,
    references::StateResolution,
    sealing::{self, WrappedKey},
};
use purrdf_lex::cbor;

pub(super) fn requested(job: &Json) -> bool {
    matches!(
        text(&job["id"]),
        "P8/p8-state-sealed-blob.json#0" | "P8/p8-wrap-kat.json#0"
    )
}

fn wrap(read: &RdfGraph<'_>, input: &[u8], case: &Json) -> Json {
    let [key] = super::array(&case["read"]["sealing_input"]["recipient_keys"]) else {
        panic!("one recipient")
    };
    assert_eq!(super::uint(&key["suite"]), 1);
    assert_eq!(
        hex::decode(text(&key["seed"])).unwrap(),
        (0_u8..32).collect::<Vec<_>>()
    );
    let opener = Header::decode(Item::first(input).unwrap().unwrap())
        .unwrap()
        .identifier()
        .unwrap();
    let frame = read
        .frame_wire
        .iter()
        .find(|f| f.frame_type == Some(FrameType::Keys as u64))
        .unwrap();
    let item = Item::first(&input[frame.offset..]).unwrap().unwrap();
    let mut payload = item.frame().unwrap().unwrap().field(FrameField::Payload);
    let bytes = cbor::head::read_bytes(&mut payload).unwrap();
    let packet = cbor::decode_deterministic(bytes, cbor::Limits::DEFAULT).unwrap();
    let [entry] = array(&array(&packet)[1]) else {
        panic!("one wrap")
    };
    let [suite, id, target, enc, wrapped] = array(entry) else {
        panic!("wrap record")
    };
    assert_eq!(uint(suite), 1);
    assert_eq!(
        hex::encode(id.as_bytes().unwrap()),
        text(&key["recipient_key_id"])
    );
    let wrapped = WrappedKey {
        encapsulation: enc.as_bytes().unwrap().try_into().unwrap(),
        wrapped: wrapped.as_bytes().unwrap().try_into().unwrap(),
    };
    let measured = sealing::wrap_known_answer(
        &opener,
        target.as_bytes().unwrap().try_into().unwrap(),
        &wrapped,
    );
    assert_eq!(measured["recipient_key_id"], key["recipient_key_id"]);
    measured
}

// The supplier omits the inputs for the held and conflicting key reads.
// Keep only the measured keyless reading. Comparing the full result must
// report the missing readings.
fn keyless(table: &Json, read: &RdfGraph<'_>, input: &[u8], wire: &[u8]) -> Json {
    let (id, _) = dependencies::first_commit(read, input);
    let outcome = match read.state_resolution(&id) {
        StateResolution::Unavailable => "unavailable",
        StateResolution::Named(_) => "named",
        StateResolution::Missing => panic!("missing commit"),
    };
    assert_eq!(read.read_state(&id).unwrap().is_some(), outcome == "named");
    let report = cbor::decode_deterministic(wire, cbor::Limits::DEFAULT).unwrap();
    let file = array(&array(&report)[6]);
    let [segment] = array(&file[1]) else {
        panic!("one segment")
    };
    let folds = signatures::frames(&report)
        .filter(|f| optional(&f[3]) == Some(FrameType::Sealed as u64))
        .map(|frame| signatures::fold(table, frame)["fold"].clone());
    let findings = registry::findings::all(table, wire);
    let entries = super::array(&findings).iter().map(|item| {
        Json::array(
            ["code", "reason", "position", "count"]
                .map(|name| item.get(name).cloned().unwrap_or(Json::Null)),
        )
    });
    let reading = Json::object([
        ("folds", Json::array(folds)),
        (
            "integrity",
            framing::label(table, "integrity_state", uint(&array(segment)[8])),
        ),
        (
            "visible",
            Json::array(array(&file[4]).iter().map(|v| Json::from(uint(v)))),
        ),
        ("outcome", Json::from(outcome)),
        ("findings", Json::array(entries)),
    ]);
    Json::object([("keyless", reading)])
}

pub(super) fn observe(
    table: &Json,
    job: &Json,
    case: &Json,
    input: &[u8],
) -> [(&'static str, Json); 2] {
    registry::with_read(case, input, |file| {
        let mut wire = Vec::new();
        file.write_read_result(&mut wire, |_| panic!("generation one"))
            .unwrap();
        let read = graph(file);
        let result = match text(&job["id"]) {
            "P8/p8-wrap-kat.json#0" => wrap(read, input, case),
            "P8/p8-state-sealed-blob.json#0" => keyless(table, read, input, &wire),
            _ => unreachable!(),
        };
        [
            ("read_result", Json::String(hex::encode(&wire))),
            ("result", result),
        ]
    })
    .unwrap()
}
