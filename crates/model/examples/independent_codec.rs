// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! An application model and a separate byte format using only the public API.

use std::borrow::Cow;
use std::error::Error as _;
use std::io::{self, Write};

use purrdf_model::{
    Codec, Compound, Decode, Describe, Description, Encode, Event, FieldDescription, InputLimits,
    Model, ModelError, ModelErrorKind, ModelPath, PathSegment, ReadHint, Scalar, Shape, Sink,
    ValueReader, ValueWriter, decode, encode, json::Json,
};

const LABEL_FIELDS: &[FieldDescription] = &[
    FieldDescription {
        name: "nonce",
        value: u128::describe,
    },
    FieldDescription {
        name: "text",
        value: <&str>::describe,
    },
];

#[derive(Debug, PartialEq, Eq)]
struct Label<'de> {
    nonce: u128,
    text: &'de str,
}

#[derive(Debug, PartialEq, Eq, Model)]
struct DerivedLabel<'a> {
    nonce: u128,
    text: &'a str,
}

impl Describe for Label<'_> {
    fn describe() -> Description {
        Description {
            name: Some("Label"),
            shape: Shape::Record(LABEL_FIELDS),
        }
    }
}

impl Encode for Label<'_> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Record,
                members: Some(LABEL_FIELDS.len()),
            },
        )?;
        let nonce = path.field("nonce");
        writer.write(&nonce, Event::Field(Cow::Borrowed("nonce")))?;
        self.nonce.encode(&nonce, writer)?;
        let text = path.field("text");
        writer.write(&text, Event::Field(Cow::Borrowed("text")))?;
        self.text.encode(&text, writer)?;
        writer.write(path, Event::End)
    }
}

impl<'de> Decode<'de> for Label<'de> {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        if !matches!(
            reader.read(path, ReadHint::Value(Self::describe().shape))?,
            Some(Event::Begin {
                kind: Compound::Record,
                ..
            })
        ) {
            return Err(ModelError::mismatch(path, "record"));
        }
        let nonce = path.field("nonce");
        read_field(reader, &nonce, "nonce")?;
        let nonce = u128::decode(&nonce, reader)?;
        let text = path.field("text");
        read_field(reader, &text, "text")?;
        let text = <&str>::decode(&text, reader)?;
        if !matches!(reader.read(path, ReadHint::End)?, Some(Event::End)) {
            return Err(ModelError::mismatch(path, "end of record"));
        }
        Ok(Self { nonce, text })
    }
}

fn read_field(
    reader: &mut dyn ValueReader<'_>,
    path: &ModelPath<'_>,
    expected: &'static str,
) -> Result<(), ModelError> {
    match reader.read(path, ReadHint::Field)? {
        Some(Event::Field(name)) if name == expected => Ok(()),
        _ => Err(ModelError::mismatch(path, expected)),
    }
}

// The format is independent of Label: the tags carry the record boundaries,
// field names, Unicode text, and full-width unsigned integers.
const RECORD: u8 = 1;
const END: u8 = 2;
const FIELD: u8 = 3;
const TEXT: u8 = 4;
const UNSIGNED: u8 = 5;
const SEQUENCE: u8 = 6;
const SOME: u8 = 7;
const NONE: u8 = 8;
const COUNTED_SEQUENCE: u8 = 9;

struct TinyRecords {
    text_limit: usize,
}
struct Reader<'codec, 'de> {
    codec: &'codec TinyRecords,
    left: &'de [u8],
    compounds: usize,
}
struct Writer<'codec, 'out, S: Sink + ?Sized> {
    codec: &'codec TinyRecords,
    sink: &'out mut S,
}

impl Codec for TinyRecords {
    type Reader<'codec, 'de> = Reader<'codec, 'de>;
    type Writer<'codec, 'out, S: Sink + ?Sized + 'out> = Writer<'codec, 'out, S>;

    fn reader<'de>(&self, input: &'de [u8]) -> Result<Reader<'_, 'de>, ModelError> {
        Ok(Reader {
            codec: self,
            left: input,
            compounds: 0,
        })
    }

    fn writer<'out, S: Sink + ?Sized + 'out>(
        &self,
        sink: &'out mut S,
    ) -> Result<Writer<'_, 'out, S>, ModelError> {
        Ok(Writer { codec: self, sink })
    }
}

impl<'de> Reader<'_, 'de> {
    fn take<const N: usize>(&mut self, path: &ModelPath<'_>) -> Result<&'de [u8; N], ModelError> {
        let (taken, left) = self
            .left
            .split_first_chunk()
            .ok_or_else(|| truncated(path))?;
        self.left = left;
        Ok(taken)
    }

    fn text(&mut self, path: &ModelPath<'_>) -> Result<&'de str, ModelError> {
        let [length] = *self.take(path)?;
        let length = usize::from(length);
        if length > self.codec.text_limit {
            return Err(ModelError::input_limit(path, length, self.codec.text_limit));
        }
        let (taken, left) = self
            .left
            .split_at_checked(length)
            .ok_or_else(|| truncated(path))?;
        self.left = left;
        std::str::from_utf8(taken).map_err(|cause| ModelError::malformed(path, "UTF-8 text", cause))
    }
}

fn truncated(path: &ModelPath<'_>) -> ModelError {
    ModelError::malformed(path, "event", io::Error::from(io::ErrorKind::UnexpectedEof))
}

impl<'de> ValueReader<'de> for Reader<'_, 'de> {
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        _: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError> {
        if self.left.is_empty() {
            return if self.compounds == 0 {
                Ok(None)
            } else {
                Err(truncated(path))
            };
        }
        let [tag] = *self.take(path)?;
        let event = match tag {
            RECORD | SEQUENCE | SOME | COUNTED_SEQUENCE => {
                // After reading an opener the depth is at most the bytes consumed.
                self.compounds += 1;
                Event::Begin {
                    kind: match tag {
                        RECORD => Compound::Record,
                        SEQUENCE | COUNTED_SEQUENCE => Compound::Sequence,
                        _ => Compound::Some,
                    },
                    members: if tag == COUNTED_SEQUENCE {
                        let [count] = *self.take(path)?;
                        Some(usize::from(count))
                    } else {
                        None
                    },
                }
            }
            END if self.compounds > 0 => {
                self.compounds -= 1;
                Event::End
            }
            FIELD => Event::Field(Cow::Borrowed(self.text(path)?)),
            TEXT => Event::Scalar(Scalar::Text(Cow::Borrowed(self.text(path)?))),
            UNSIGNED => Event::Scalar(Scalar::Unsigned(u128::from_be_bytes(*self.take(path)?))),
            NONE => Event::Scalar(Scalar::None),
            _ => return Err(ModelError::mismatch(path, "Tiny Records event tag")),
        };
        Ok(Some(event))
    }
}

impl<S: Sink + ?Sized> Writer<'_, '_, S> {
    fn bytes(&mut self, path: &ModelPath<'_>, bytes: &[u8]) -> Result<(), ModelError> {
        self.sink
            .write_all_bytes(bytes)
            .map_err(|cause| ModelError::sink(path, cause))
    }

    fn text(&mut self, path: &ModelPath<'_>, tag: u8, text: &str) -> Result<(), ModelError> {
        if text.len() > self.codec.text_limit {
            return Err(ModelError::mismatch(path, "text within the format limit"));
        }
        let length = u8::try_from(text.len())
            .map_err(|cause| ModelError::malformed(path, "short text", cause))?;
        self.bytes(path, &[tag, length])?;
        self.bytes(path, text.as_bytes())
    }
}

impl<S: Sink + ?Sized> ValueWriter for Writer<'_, '_, S> {
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        match event {
            Event::Begin {
                kind: Compound::Record,
                ..
            } => self.bytes(path, &[RECORD]),
            Event::Begin {
                kind: Compound::Sequence,
                ..
            } => self.bytes(path, &[SEQUENCE]),
            Event::Begin {
                kind: Compound::Some,
                ..
            } => self.bytes(path, &[SOME]),
            Event::End => self.bytes(path, &[END]),
            Event::Field(name) => self.text(path, FIELD, &name),
            Event::Scalar(Scalar::Text(text)) => self.text(path, TEXT, &text),
            Event::Scalar(Scalar::Unsigned(value)) => {
                self.bytes(path, &[UNSIGNED])?;
                self.bytes(path, &value.to_be_bytes())
            }
            Event::Scalar(Scalar::None) => self.bytes(path, &[NONE]),
            _ => Err(ModelError::mismatch(path, "Tiny Records value")),
        }
    }

    fn finish(&mut self, _: &ModelPath<'_>) -> Result<(), ModelError> {
        Ok(())
    }
}

struct ShortWriter {
    bytes: Vec<u8>,
    capacity: usize,
}

impl Write for ShortWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = bytes.len().min(2).min(self.capacity - self.bytes.len());
        if count == 0 {
            return Err(io::Error::from(io::ErrorKind::QuotaExceeded));
        }
        self.bytes.extend_from_slice(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn main() -> Result<(), ModelError> {
    let label = Label {
        nonce: u128::MAX,
        text: "borrowed",
    };
    let mut output = ShortWriter {
        bytes: Vec::new(),
        capacity: 64,
    };
    let codec = TinyRecords {
        text_limit: label.text.len(),
    };
    encode(&codec, &label, &mut output)?;
    let input = &output.bytes;
    let limits = InputLimits {
        max_bytes: input.len(),
    };
    let decoded: Label<'_> = decode(&codec, input, limits)?;
    assert_eq!(decoded, label);
    let text_offset = input.len() - label.text.len() - 1;
    assert!(std::ptr::eq(
        decoded.text.as_ptr(),
        input[text_offset..].as_ptr()
    ));

    // The derived model does not need code specific to either format.
    let typed: DerivedLabel<'_> = decode(&codec, input, limits)?;
    let json = Json::default();
    let mut document = Vec::new();
    encode(&json, &typed, &mut document)?;
    let from_document: DerivedLabel<'_> = decode(
        &json,
        &document,
        InputLimits {
            max_bytes: document.len(),
        },
    )?;
    assert_eq!(from_document, typed);
    let mut restored = Vec::new();
    encode(&codec, &from_document, &mut restored)?;
    assert_eq!(&restored, input);

    let maximum = input.len() - 1;
    let limit = decode::<Label<'_>>(&codec, input, InputLimits { max_bytes: maximum })
        .expect_err("one byte over the ceiling");
    assert!(
        matches!(limit.kind(), ModelErrorKind::InputLimit { actual, maximum: limit_bytes }
        if *actual == input.len() && *limit_bytes == maximum)
    );
    let shorter = TinyRecords {
        text_limit: label.text.len() - 1,
    };
    let field_limit = decode::<Label<'_>>(&shorter, input, limits)
        .expect_err("text is one byte over the codec ceiling");
    assert_eq!(
        field_limit.path(),
        Ok([PathSegment::Field("text")].as_slice())
    );

    let mut failing = ShortWriter {
        bytes: Vec::new(),
        capacity: text_offset + 1,
    };
    let refused = encode(&codec, &label, &mut failing).expect_err("write fails inside text");
    assert_eq!(refused.path(), Ok([PathSegment::Field("text")].as_slice()));
    assert_eq!(
        refused
            .source()
            .and_then(|error| error.downcast_ref::<io::Error>())
            .map(io::Error::kind),
        Some(io::ErrorKind::QuotaExceeded)
    );
    assert_eq!(failing.bytes, input[..failing.capacity]);

    let truncated = decode::<Label<'_>>(&codec, &input[..maximum], limits)
        .expect_err("EOF does not close a record");
    assert_eq!(truncated.path(), Ok([].as_slice()));
    assert_eq!(
        truncated
            .source()
            .and_then(|error| error.downcast_ref::<io::Error>())
            .map(io::Error::kind),
        Some(io::ErrorKind::UnexpectedEof)
    );
    Ok(())
}

#[test]
fn downstream_codec_keeps_borrowing_bounds_and_output_prefixes() -> Result<(), ModelError> {
    main()
}

#[test]
fn indefinite_sequence_reads_owned_text_and_distinguishes_missing_option() -> Result<(), ModelError>
{
    let expected = vec![
        Some(String::from("first")),
        None,
        Some(String::from("last")),
    ];
    let codec = TinyRecords { text_limit: 5 };
    let mut bytes = Vec::new();
    encode(&codec, &expected, &mut bytes)?;
    let limits = InputLimits {
        max_bytes: bytes.len(),
    };
    assert_eq!(
        decode::<Vec<Option<String>>>(&codec, &bytes, limits)?,
        expected
    );
    let exact = bytes.len() - 1;
    let refused = decode::<Vec<Option<String>>>(&codec, &bytes[..exact], limits)
        .expect_err("the outer sequence has no end");
    assert_eq!(refused.path(), Ok([PathSegment::Index(3)].as_slice()));
    Ok(())
}

#[test]
fn counted_sequence_refuses_an_early_compound_end() -> Result<(), ModelError> {
    let codec = TinyRecords { text_limit: 5 };
    let valid = [COUNTED_SEQUENCE, 1, NONE, END];
    let limits = InputLimits {
        max_bytes: valid.len(),
    };
    assert_eq!(
        decode::<Vec<Option<String>>>(&codec, &valid, limits)?,
        [None]
    );
    let refused = decode::<Vec<Option<String>>>(&codec, &[COUNTED_SEQUENCE, 2, NONE, END], limits)
        .expect_err("a member is missing");
    assert_eq!(refused.path(), Ok([PathSegment::Index(1)].as_slice()));
    Ok(())
}
