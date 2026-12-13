// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Equal JSON workloads for an isolated comparison package.

use std::{borrow::Cow, fmt::Write as _};

use purrdf_model::{
    Compound, Decode, Describe, Description, Encode, Event, InputLimits, Model, ModelError,
    ModelPath, ReadHint, ValueReader, ValueWriter, decode, encode, json::Json, read_record_fields,
};
use serde::{Deserialize, Serialize};

pub const SIZES: [usize; 2] = [16, 256];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Model, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record<'a> {
    port: u16,
    host: &'a str,
    enabled: bool,
}

#[repr(transparent)]
pub struct Manual<'a>(Record<'a>);

impl Describe for Manual<'_> {
    fn describe() -> Description {
        Record::describe()
    }
}

impl Encode for Manual<'_> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Record,
                members: Some(3),
            },
        )?;
        write_field(path, writer, "port", &self.0.port)?;
        write_field(path, writer, "host", &self.0.host)?;
        write_field(path, writer, "enabled", &self.0.enabled)?;
        writer.write(path, Event::End)
    }
}

fn write_field(
    path: &ModelPath<'_>,
    writer: &mut dyn ValueWriter,
    name: &'static str,
    value: &impl Encode,
) -> Result<(), ModelError> {
    let field = path.field(name);
    writer.write(&field, Event::Field(Cow::Borrowed(name)))?;
    value.encode(&field, writer)
}

fn once<'de, T: Decode<'de>>(
    slot: &mut Option<T>,
    field: &ModelPath<'_>,
    reader: &mut dyn ValueReader<'de>,
) -> Result<(), ModelError> {
    if slot.is_some() {
        return Err(ModelError::mismatch(field, "one value for the field"));
    }
    *slot = Some(T::decode(field, reader)?);
    Ok(())
}

impl<'de> Decode<'de> for Manual<'de> {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        let Some(Event::Begin {
            kind: Compound::Record,
            members,
        }) = reader.read(path, ReadHint::Value(Record::describe().shape))?
        else {
            return Err(ModelError::mismatch(path, "configuration record"));
        };
        let (mut port, mut host, mut enabled) = (None, None, None);
        read_record_fields(path, reader, members, |name, reader| match name {
            "port" => once(&mut port, &path.field("port"), reader),
            "host" => once(&mut host, &path.field("host"), reader),
            "enabled" => once(&mut enabled, &path.field("enabled"), reader),
            _ => Err(ModelError::mismatch(&path.key(name), "known field")),
        })?;
        Ok(Self(Record {
            port: port.ok_or_else(|| ModelError::mismatch(&path.field("port"), "port"))?,
            host: host.ok_or_else(|| ModelError::mismatch(&path.field("host"), "host"))?,
            enabled: enabled
                .ok_or_else(|| ModelError::mismatch(&path.field("enabled"), "enabled"))?,
        }))
    }
}

const fn input_limits(bytes: &[u8]) -> InputLimits {
    InputLimits {
        max_bytes: bytes.len(),
    }
}

pub fn decode_derived<'de>(bytes: &'de [u8], json: &Json) -> Vec<Record<'de>> {
    decode(json, bytes, input_limits(bytes)).expect("admitted fixed JSON fixture")
}

pub fn decode_manual<'de>(bytes: &'de [u8], json: &Json) -> Vec<Manual<'de>> {
    decode(json, bytes, input_limits(bytes)).expect("admitted fixed JSON fixture")
}

pub fn decode_serde(bytes: &[u8]) -> Vec<Record<'_>> {
    serde_json::from_slice(bytes).expect("admitted fixed JSON fixture")
}

pub fn encode_model(json: &Json, records: &impl Encode) -> Vec<u8> {
    let mut out = Vec::new();
    encode(json, records, &mut out).expect("representable fixed JSON fixture");
    out
}

pub fn encode_serde(records: &[Record<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    serde_json::to_writer(&mut out, records).expect("representable fixed JSON fixture");
    out
}

pub fn document(rows: usize) -> String {
    let mut input = String::from("[");
    for index in 0..rows {
        let comma = if index == 0 { "" } else { "," };
        write!(
            input,
            r#"{comma}{{"port":{},"host":"node{index}.example.org","enabled":{}}}"#,
            8000 + index,
            index.is_multiple_of(2),
        )
        .expect("formatting to an owned string");
    }
    input.push(']');
    input
}

pub fn verify<'de>(
    input: &'de [u8],
    rows: usize,
    json: &Json,
) -> (Vec<Record<'de>>, Vec<Manual<'de>>) {
    let derived = decode_derived(input, json);
    let manual = decode_manual(input, json);
    let serde = decode_serde(input);
    assert_eq!(derived.len(), rows);
    assert_eq!(manual.len(), rows);
    assert_eq!(serde, derived);
    for (index, (model, (hand, baseline))) in
        derived.iter().zip(manual.iter().zip(&serde)).enumerate()
    {
        assert_eq!(*model, hand.0);
        assert_eq!(usize::from(model.port), 8000 + index);
        assert_eq!(model.enabled, index.is_multiple_of(2));
        let hostname = format!("node{index}.example.org");
        let start = input
            .windows(hostname.len())
            .position(|window| window == hostname.as_bytes())
            .expect("unique host spelling in input");
        for host in [model.host, hand.0.host, baseline.host] {
            assert_eq!(host, hostname);
            assert!(std::ptr::eq(host.as_ptr(), input[start..].as_ptr()));
        }
    }
    assert_eq!(encode_model(json, &derived), input);
    assert_eq!(encode_model(json, &manual), input);
    assert_eq!(encode_serde(&serde), input);
    (derived, manual)
}
