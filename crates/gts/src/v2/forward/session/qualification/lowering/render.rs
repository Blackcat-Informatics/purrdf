// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P3 §12.8 notation for the source entries of the admitted set.

use super::{Evidence, Json, hex_text, node_name};
use purrdf_core::canonical_labelling::{Kind, reference::SourceToken as Token};
use purrdf_hash::hex;
use purrdf_lex::cbor;

fn bytes(input: &[u8]) -> &[u8] {
    let (length, rest) = input.split_first_chunk().unwrap();
    &rest[..usize::try_from(u64::from_be_bytes(*length)).unwrap()]
}

fn component<'a>(tokens: &mut impl Iterator<Item = Token<'a>>, names: &[String]) -> String {
    match tokens.next().unwrap() {
        Token::Node(n) => names[n].clone(),
        Token::Constant(value) => {
            let word = str::from_utf8(bytes(&value[1..])).unwrap();
            match value[0] {
                1 => format!("<{}>", word.strip_prefix("http://e/").unwrap()),
                2 => format!("b'{word}'"),
                _ => panic!("P3 source leaf"),
            }
        }
        _ => panic!("nested term in a lowered component"),
    }
}

fn line<'a>(
    tokens: impl ExactSizeIterator<Item = Token<'a>>,
    names: &[String],
    greatest: &mut u64,
) -> Json {
    let mut tokens = tokens.peekable();
    let Token::Tag(kind) = tokens.next().unwrap() else {
        panic!("line tag")
    };
    let mut args = Vec::new();
    let name = match kind {
        k if k == Kind::Quad as u8 => "quad",
        k if k == Kind::Annotation as u8 => {
            let Token::Count(count) = tokens.next().unwrap() else {
                panic!("annotation count")
            };
            args.push(count.to_string());
            "annotation"
        }
        k if k == Kind::ReifierBinding as u8 => "reifier_binding",
        k if k == Kind::Record as u8 => {
            let Token::Constant(encoded) = tokens.next().unwrap() else {
                panic!("payload")
            };
            args.push(format!("P{}", hex::encode(bytes(encoded))));
            let Token::Length(count) = tokens.next().unwrap() else {
                panic!("record arity")
            };
            assert_eq!(count, tokens.len() as u64);
            "record"
        }
        _ => panic!("unknown worked line"),
    };
    while let Some(next) = tokens.peek() {
        match next {
            Token::Tag(0x20) => {
                tokens.next().unwrap();
                assert_eq!(tokens.next(), None);
                args.push("-".to_owned());
            }
            Token::Tag(3) => {
                tokens.next().unwrap();
                *greatest = 1;
                let [s, p, o] = std::array::from_fn(|_| component(&mut tokens, names));
                args.push(format!("<<{s} {p} {o}>>"));
            }
            _ => args.push(component(&mut tokens, names)),
        }
    }
    Json::String(format!("{name}({})", args.join(", ")))
}

pub(super) fn entries(evidence: &Evidence) -> (Json, u64) {
    let mut depth = 0;
    let rows = Json::array(
        evidence
            .fold
            .source_entries()
            .map(|entry| line(entry, &evidence.names, &mut depth)),
    );
    (rows, depth)
}

pub(super) fn node(evidence: &Evidence, index: usize, short: bool) -> Json {
    let (id, digest) = &evidence.nodes[index];
    let source = evidence.fold.lines.source(*id);
    let message = &evidence.inputs[digest];
    let mut fields = vec![
        ("d", hex_text(digest)),
        ("preimage", hex_text(message)),
        (
            "position",
            Json::from(evidence.fold.labelled.placements[*id].position),
        ),
    ];
    if !short {
        let value = cbor::decode_deterministic(message, cbor::Limits::DEFAULT).unwrap();
        let parts = value.as_array().unwrap();
        assert_eq!(parts.len(), 3);
        fields.extend([
            ("node", Json::String(node_name(digest))),
            (
                "K",
                Json::array(parts.iter().map(|k| hex_text(k.as_bytes().unwrap()))),
            ),
            ("preimage_bytes", Json::from(message.len() as u64)),
            ("source_identifier", hex_text(source)),
        ]);
    }
    Json::object(fields)
}

pub(super) fn positions(evidence: &Evidence) -> Json {
    Json::object(evidence.blanks.iter().map(|&i| {
        (
            evidence.names[i].as_str(),
            evidence.fold.labelled.placements[i].position,
        )
    }))
}

pub(super) fn failures(evidence: &Evidence) -> Json {
    Json::array(evidence.fold.labelled.record.broken_by.iter().map(|b| {
        Json::array([
            b.path_position,
            b.tied_cell,
            b.component_nodes,
            b.component_lines,
        ])
    }))
}

pub(super) fn walk(evidence: &Evidence, branching: bool) -> Json {
    let stats = &evidence.fold.labelled.record;
    let walk = evidence.fold.walk;
    let kinds = Json::object([
        ("START", walk.start),
        ("REFINE", walk.refine),
        ("FIX-SUM", walk.fix_sum),
        ("SPLIT", walk.split),
        ("TWIN", walk.twin),
    ]);
    let mut fields = vec![
        ("total", Json::from(walk.total())),
        ("kinds", kinds),
        ("allowance", Json::from(stats.allowance)),
    ];
    if branching {
        fields.push(("outcome", Json::from("labelled")));
        fields.push(("broken_by", failures(evidence)));
    } else {
        fields.push(("broken_by", Json::from(stats.broken_by.len() as u64)));
    }
    Json::object(fields)
}
