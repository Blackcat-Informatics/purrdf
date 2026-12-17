// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native YAML stream boundaries, typed keys, aliases and output accounting.

use std::{borrow::Cow, io};

use purrdf_model::{
    Compound, Decode, Describe, Description, Encode, Event, ModelError, ModelErrorKind, ModelPath,
    PathSegment, ReadHint, Scalar, Shape, Sink, TemporalKind, ValueReader, ValueWriter,
    yaml::{ErrorKind, WriteProgress, Yaml},
};

#[derive(Debug, PartialEq, purrdf_model::Model)]
struct Label(#[model(default)] String);

#[derive(Debug, PartialEq, purrdf_model::Model)]
struct LabeledCount(Label, #[model(default)] u16);

#[test]
fn native_yaml_round_trips_derived_positional_models() {
    let yaml = Yaml::default();
    let names: [Cow<'_, str>; 3] = yaml.decode(r#"["a", 'b', "c\n"]"#).unwrap();
    assert!(matches!(
        names,
        [Cow::Borrowed("a"), Cow::Borrowed("b"), Cow::Owned(_)]
    ));
    assert_eq!(names[2], "c\n");
    let expected = LabeledCount(Label("example".to_owned()), 17);
    assert_eq!(
        yaml.decode::<LabeledCount>("[example, 17]\n").unwrap(),
        expected
    );
    assert_eq!(
        yaml.decode::<LabeledCount>("[example]\n").unwrap(),
        LabeledCount(Label("example".to_owned()), 0)
    );
    let mut output = Vec::new();
    yaml.encode(&expected, &mut output).unwrap();
    assert_eq!(
        yaml.decode::<LabeledCount>(std::str::from_utf8(&output).unwrap())
            .unwrap(),
        expected
    );
}

#[test]
fn unsupported_tagged_enum_does_not_emit_a_document() {
    #[derive(purrdf_model::Model)]
    #[model(tag = "kind", content = "payload")]
    enum Setting {
        Count(u16),
    }

    let mut output = Vec::new();
    let failure = Yaml::default()
        .encode(&Setting::Count(17), &mut output)
        .unwrap_err();
    assert!(matches!(
        failure.kind(),
        ErrorKind::Model(error)
            if matches!(error.kind(), ModelErrorKind::Mismatch { expected: "external enum representation" })
    ));
    assert_eq!(failure.document(), Some(1));
    assert_eq!(output, b"");
}

#[test]
fn absent_and_explicitly_empty_documents_are_distinct() {
    let yaml = Yaml::default();
    assert_eq!(
        yaml.decode_stream::<Option<i32>>("# no documents\n")
            .unwrap(),
        [] as [Option<i32>; 0],
    );
    assert_eq!(yaml.decode::<Option<i32>>("---\n").unwrap(), None);
    let mut bounded = yaml;
    bounded.read.core.max_nodes = 0;
    let refused = bounded.decode::<Option<i32>>("---\n").unwrap_err();
    assert_eq!(refused.document(), Some(1));
    assert_eq!(refused.position().unwrap().offset, 4);
    bounded.read.core.max_nodes = 1;
    assert_eq!(bounded.decode::<Option<i32>>("---\n").unwrap(), None);

    assert!(matches!(
        yaml.decode::<Option<i32>>("").unwrap_err().kind(),
        ErrorKind::MissingDocument
    ));
    let stream = "---\n---\n0x1f\n";
    let values = yaml.decode_stream::<Option<i32>>(stream).unwrap();
    assert_eq!(values, [None, Some(31)]);
    let second = yaml.decode::<Option<i32>>(stream).unwrap_err();
    assert_eq!(second.document(), Some(2));
    assert_eq!(second.position().unwrap().line, 2);
    assert!(matches!(second.kind(), ErrorKind::MultipleDocuments));

    let mut output = Vec::new();
    assert_eq!(
        yaml.encode_stream(std::iter::empty::<&i32>(), &mut output)
            .unwrap(),
        WriteProgress::default()
    );
    assert_eq!(output, b"");
    let progress = yaml.encode_stream(&values, &mut output).unwrap();
    assert_eq!(
        progress,
        WriteProgress {
            documents: 2,
            bytes: output.len()
        }
    );
    assert_eq!(output, b"---\nnull\n---\n31\n");
    assert_eq!(
        yaml.decode_stream::<Option<i32>>(std::str::from_utf8(&output).unwrap())
            .unwrap(),
        values
    );
}

#[derive(Debug, PartialEq)]
struct Pairs<K = i8>(Vec<(K, String)>);

impl<'de, K: Decode<'de> + Describe> Decode<'de> for Pairs<K> {
    fn decode(path: &ModelPath<'_>, input: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        let hint = ReadHint::Value(Shape::Map {
            key: K::describe,
            value: String::describe,
        });
        let Some(Event::Begin {
            kind: Compound::Map,
            members: Some(count),
        }) = input.read(path, hint)?
        else {
            return Err(ModelError::mismatch(path, "YAML map"));
        };
        let mut output = Vec::new();
        for index in 0..count {
            let at = path.index(index);
            let key = K::decode(&at, input)?;
            let value = String::decode(&at, input)?;
            output.push((key, value));
        }
        if !matches!(input.read(path, ReadHint::End)?, Some(Event::End)) {
            return Err(ModelError::mismatch(path, "YAML map end"));
        }
        Ok(Self(output))
    }
}

impl<K: Encode> Encode for Pairs<K> {
    fn encode(&self, path: &ModelPath<'_>, out: &mut dyn ValueWriter) -> Result<(), ModelError> {
        out.write(
            path,
            Event::Begin {
                kind: Compound::Map,
                members: Some(self.0.len()),
            },
        )?;
        for (index, (key, value)) in self.0.iter().enumerate() {
            let at = path.index(index);
            key.encode(&at, out)?;
            value.encode(&at, out)?;
        }
        out.write(path, Event::End)
    }
}

#[test]
fn typed_keys_use_core_numbers_and_report_native_and_model_locations() {
    let yaml = Yaml::default();
    let input = "0x7f: visible\n-2: last\n";
    let values = yaml.decode::<Pairs>(input).unwrap();
    assert_eq!(
        values,
        Pairs(vec![(127, "visible".into()), (-2, "last".into())])
    );
    let mut output = Vec::new();
    yaml.encode(&values, &mut output).unwrap();
    assert_eq!(
        output,
        br#"---
{? 127 : "visible", ? -2 : "last"}
"#
    );
    assert_eq!(
        yaml.decode::<Pairs>(std::str::from_utf8(&output).unwrap())
            .unwrap(),
        values
    );

    let refusal = yaml
        .decode_stream::<Pairs>("---\n127: valid\n---\n128: too large\n")
        .unwrap_err();
    assert_eq!(refusal.document(), Some(2));
    assert_eq!(
        refusal.position().unwrap(),
        purrdf_lex::yaml::Position {
            offset: 19,
            line: 4,
            column: 1,
        }
    );
    let ErrorKind::Model(error) = refusal.kind() else {
        panic!("typed key refusal")
    };
    assert_eq!(error.path().unwrap(), &[PathSegment::Index(0)]);

    let repeated = yaml.decode::<Pairs>("1: a\n0x1: b\n").unwrap_err();
    assert_eq!(repeated.position().unwrap().line, 2);
    let ErrorKind::Model(error) = repeated.kind() else {
        panic!("resolved duplicate key")
    };
    assert_eq!(error.path().unwrap(), &[PathSegment::Index(1)]);
    assert!(yaml.decode::<Pairs>("1: a\n2: b\n").is_ok());
    assert!(yaml.decode::<Pairs>("? [1, 2]\n: value\n").is_err());
    assert!(yaml.decode::<Pairs>("? 1\n: value\n").is_ok());
}

#[derive(Debug)]
struct LocalDate(String);

impl Describe for LocalDate {
    fn describe() -> Description {
        Description {
            name: None,
            shape: Shape::Temporal(TemporalKind::LocalDate),
        }
    }
}

impl<'de> Decode<'de> for LocalDate {
    fn decode(path: &ModelPath<'_>, input: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        match input.read(path, ReadHint::Value(Self::describe().shape))? {
            Some(Event::Scalar(Scalar::Temporal {
                kind: TemporalKind::LocalDate,
                text,
            })) => Ok(Self(text.into_owned())),
            _ => Err(ModelError::mismatch(path, "local date")),
        }
    }
}

impl Encode for LocalDate {
    fn encode(&self, path: &ModelPath<'_>, out: &mut dyn ValueWriter) -> Result<(), ModelError> {
        out.write(
            path,
            Event::Scalar(Scalar::Temporal {
                kind: TemporalKind::LocalDate,
                text: Cow::Borrowed(&self.0),
            }),
        )
    }
}

#[test]
fn core_keeps_date_like_text_but_refuses_native_temporal_values_and_keys() {
    let yaml = Yaml::default();
    let text = "2026-12-10";
    let mapping = "2026-12-10: visible";
    let date = LocalDate(text.to_owned());
    let mut output = Vec::new();

    let read_value = yaml.decode::<LocalDate>(text).unwrap_err();
    let read_key = yaml.decode::<Pairs<LocalDate>>(mapping).unwrap_err();
    let write_value = yaml.encode(&date, &mut output).unwrap_err();
    let write_key = yaml
        .encode(&Pairs(vec![(date, "visible".into())]), &mut output)
        .unwrap_err();
    for (error, expected, path) in [
        (read_value, "non-temporal YAML Core scalar", &[][..]),
        (
            read_key,
            "non-temporal YAML Core scalar",
            &[PathSegment::Index(0)][..],
        ),
        (write_value, "non-temporal YAML Core scalar", &[][..]),
        (
            write_key,
            "non-temporal YAML Core key",
            &[PathSegment::Index(0)][..],
        ),
    ] {
        let ErrorKind::Model(error) = error.kind() else {
            panic!("temporal model refusal")
        };
        assert!(matches!(
            error.kind(),
            ModelErrorKind::Mismatch { expected: actual } if *actual == expected
        ));
        assert_eq!(error.path().unwrap(), path);
    }
    assert_eq!(output, b"");

    assert_eq!(yaml.decode::<String>(text).unwrap(), text);
    yaml.encode(&text, &mut output).unwrap();
    assert_eq!(output, b"---\n\"2026-12-10\"\n");
    output.clear();
    let values = yaml.decode::<Pairs<String>>(mapping).unwrap();
    assert_eq!(values, Pairs(vec![(text.to_owned(), "visible".into())]));
    yaml.encode(&values, &mut output).unwrap();
    assert_eq!(
        yaml.decode::<Pairs<String>>(std::str::from_utf8(&output).unwrap())
            .unwrap(),
        values
    );
}

struct MixedFloatKeys(f64);

impl Encode for MixedFloatKeys {
    fn encode(&self, path: &ModelPath<'_>, out: &mut dyn ValueWriter) -> Result<(), ModelError> {
        out.write(
            path,
            Event::Begin {
                kind: Compound::Map,
                members: Some(2),
            },
        )?;
        out.write(&path.index(0), Event::Scalar(Scalar::Float32(0.1_f32)))?;
        "single".encode(&path.index(0), out)?;
        out.write(&path.index(1), Event::Scalar(Scalar::Float64(self.0)))?;
        "double".encode(&path.index(1), out)?;
        out.write(path, Event::End)
    }
}

#[test]
fn floating_key_identity_agrees_with_the_emitted_core_number() {
    let yaml = Yaml::default();
    let widened = f64::from(0.1_f32);
    let mut output = Vec::new();
    let duplicate = yaml
        .encode(&MixedFloatKeys(widened), &mut output)
        .unwrap_err();
    let ErrorKind::Model(error) = duplicate.kind() else {
        panic!("resolved duplicate key")
    };
    assert_eq!(error.path().unwrap(), &[PathSegment::Index(1)]);
    assert_eq!(output, b"");

    yaml.encode(&MixedFloatKeys(0.1_f64), &mut output).unwrap();
    let text = std::str::from_utf8(&output).unwrap();
    let decoded = yaml.decode::<Pairs<f64>>(text).unwrap();
    assert_eq!(
        decoded,
        Pairs(vec![(widened, "single".into()), (0.1_f64, "double".into())])
    );
}

#[test]
fn alias_expansion_and_numeric_work_share_stream_limits() {
    let mut yaml = Yaml::default();
    yaml.read.core.max_nodes = 11;
    yaml.read.core.max_numeric_work = 6;
    yaml.read.core.max_numeric_bytes = 2;
    let input = "---\n- &numbers [1, 2]\n- *numbers\n- *numbers\n---\n[]\n";
    assert_eq!(
        yaml.decode_stream::<Vec<Vec<i8>>>(input).unwrap(),
        [vec![vec![1, 2]; 3], vec![]],
    );
    yaml.read.core.max_nodes = 10;
    let refusal = yaml.decode_stream::<Vec<Vec<i8>>>(input).unwrap_err();
    assert_eq!(refusal.document(), Some(2));
    assert!(matches!(refusal.kind(), ErrorKind::Syntax(native)
        if matches!(native.kind(), purrdf_lex::yaml::ErrorKind::Nodes { limit: 10 })));
    yaml.read.core.max_nodes = 20;
    let refusal = yaml
        .decode_stream::<Vec<Vec<i8>>>(
            "---\n- &numbers [1, 2]\n- *numbers\n- *numbers\n---\n[[3]]\n",
        )
        .unwrap_err();
    assert_eq!(refusal.document(), Some(2));
    assert_eq!(refusal.position().unwrap().line, 6);
}

#[test]
fn tag_and_syntax_refusals_retain_their_native_document() {
    let yaml = Yaml::default();
    assert_eq!(yaml.decode::<String>("!!str 07").unwrap(), "07");
    assert_eq!(yaml.decode::<u128>("!!int '0x1f'").unwrap(), 31);
    assert_eq!(yaml.decode::<f64>("1.0").unwrap(), 1.0);
    assert!(yaml.decode::<f64>(".inf").is_err());
    assert!(yaml.decode::<i8>("!!int 1.0").is_err());
    let semantic = yaml
        .decode_stream::<String>("---\nknown\n---\n!custom value\n")
        .unwrap_err();
    assert_eq!(semantic.document(), Some(2));
    assert_eq!(semantic.position().unwrap().line, 4);
    let syntax = yaml
        .decode_stream::<String>("---\nknown\n---\n*unknown\n")
        .unwrap_err();
    assert_eq!(syntax.document(), Some(2));
    assert!(matches!(syntax.kind(), ErrorKind::Syntax(error)
        if matches!(error.kind(), purrdf_lex::yaml::ErrorKind::UnknownAlias { .. })));
}

struct PrefixSink {
    bytes: Vec<u8>,
    limit: usize,
}

impl Sink for PrefixSink {
    fn write_some(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = bytes.len().min(2).min(self.limit - self.bytes.len());
        if count == 0 {
            return Err(io::Error::other("destination closed"));
        }
        self.bytes.extend_from_slice(&bytes[..count]);
        Ok(count)
    }
}

#[test]
fn failure_progress_counts_confirmed_bytes_and_complete_documents() {
    let yaml = Yaml::default();
    let mut sink = PrefixSink {
        bytes: Vec::new(),
        limit: 9,
    };
    let error = yaml.encode_stream(&[7, 8], &mut sink).unwrap_err();
    assert_eq!(error.document(), Some(2));
    assert_eq!(
        error.progress(),
        WriteProgress {
            documents: 1,
            bytes: 9
        }
    );
    assert_eq!(sink.bytes, b"---\n7\n---");
    assert!(
        matches!(error.kind(), ErrorKind::Model(error) if matches!(error.kind(), ModelErrorKind::Sink(_)))
    );

    let mut sink = PrefixSink {
        bytes: Vec::new(),
        limit: 12,
    };
    assert_eq!(
        yaml.encode_stream(&[7, 8], &mut sink).unwrap(),
        WriteProgress {
            documents: 2,
            bytes: 12
        }
    );

    let mut output = Vec::new();
    let error = yaml
        .encode_stream(&[Some(Some(7)), Some(None)], &mut output)
        .unwrap_err();
    assert_eq!(
        error.progress(),
        WriteProgress {
            documents: 1,
            bytes: 6
        }
    );
    assert_eq!(output, b"---\n7\n");
}

struct Wrapped(usize);

impl Encode for Wrapped {
    fn encode(&self, path: &ModelPath<'_>, out: &mut dyn ValueWriter) -> Result<(), ModelError> {
        for _ in 0..self.0 {
            out.write(
                path,
                Event::Begin {
                    kind: Compound::Some,
                    members: Some(1),
                },
            )?;
        }
        7_i8.encode(path, out)?;
        for _ in 0..self.0 {
            out.write(path, Event::End)?;
        }
        Ok(())
    }
}

#[test]
fn adapter_scratch_cannot_escape_native_allocation_admission() {
    let mut yaml = Yaml::default();
    let input = "1: value\n2: next\n";
    let syntax = purrdf_lex::yaml::read_syntax_stream_with(
        input,
        yaml.read.syntax,
        purrdf_lex::yaml::SyntaxKeyPolicy::Deferred,
    )
    .unwrap();
    let occupied = syntax
        .core_scalars(yaml.read.core)
        .unwrap()
        .with_memory(|memory| Ok::<_, std::convert::Infallible>(memory.admitted_bytes()))
        .unwrap();
    // Admit the lexical arena and resolved-scalar slots but leave no space for
    // the model's live map frame. A larger allowance admits that same input.
    yaml.read.core.max_allocation_bytes = occupied;
    let refused = yaml.decode::<Pairs>(input).unwrap_err();
    assert!(matches!(refused.kind(), ErrorKind::Model(error)
        if matches!(error.kind(), ModelErrorKind::Storage(purrdf_model::StorageError::AdmissionFailed))));
    yaml.read.core.max_allocation_bytes = occupied + 4096;
    assert_eq!(yaml.decode::<Pairs>(input).unwrap().0.len(), 2);

    // Transparent wrappers do not add wire depth or bytes. They still own
    // scratch, and cannot accumulate outside the writer's native ceiling.
    yaml.write.max_depth = 0;
    yaml.write.max_allocation_bytes = 1024;
    let mut output = Vec::new();
    let refused = yaml.encode(&Wrapped(64), &mut output).unwrap_err();
    assert!(matches!(refused.kind(), ErrorKind::Model(error)
        if matches!(error.kind(), ModelErrorKind::Storage(purrdf_model::StorageError::AdmissionFailed))));
    assert_eq!(output, b"");
    assert_eq!(yaml.encode(&Wrapped(1), &mut output).unwrap().documents, 1);
    assert_eq!(output, b"---\n7\n");
}

/// A quoted scalar that fits the document budget must fit including its delimiters.
#[test]
fn verbatim_strings_fit_the_complete_spelling_budget() {
    let mut yaml = Yaml::default();
    yaml.write.max_allocation_bytes = 110_000;
    let values = ["a".repeat(10_000), "b".repeat(30_015)];
    let mut output = Vec::new();
    yaml.encode(&values, &mut output).unwrap();
    let restored: [String; 2] = yaml.decode(std::str::from_utf8(&output).unwrap()).unwrap();
    assert_eq!(restored, values);
}
