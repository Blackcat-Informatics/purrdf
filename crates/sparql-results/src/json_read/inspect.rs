// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Borrow every surviving parser owner, including failures retained during cleanup.

use super::{
    BindingFields, BindingRow, BindingValue, Component, JsonRelease, Lexical, Member, Open,
    RowScratch, Shaped, TermValue, TripleParts,
};
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError, visit_list};

fn retained(record: Option<&impl StructuredError>) -> ErrorValue<'_> {
    record.map_or(ErrorValue::Absent, |record| ErrorValue::Record(record))
}

fn outcome(result: Option<&Shaped<TermValue>>) -> ErrorValue<'_> {
    match result {
        None => ErrorValue::Absent,
        Some(Ok(value)) => ErrorValue::Record(value),
        Some(Err(error)) => ErrorValue::Cause(error),
    }
}

fn visit_row<'a>(
    visitor: &mut dyn ErrorVisitor<'a>,
    name: Option<&'static str>,
    row: &'a BindingRow,
) {
    visit_list(
        visitor,
        name,
        row.iter().map(|value| {
            value
                .as_ref()
                .map_or(ErrorValue::Absent, |term| ErrorValue::Record(term))
        }),
    );
}

impl StructuredError for JsonRelease {
    fn visit<'a>(&'a self, visitor: &mut dyn ErrorVisitor<'a>) {
        let Self {
            strings,
            text,
            row,
            rows,
            frame,
            scratch,
            term,
            primary,
            superseded,
        } = self;
        visitor.variant("sparql-results-json-residuals");
        if let Some(strings) = strings {
            visit_list(
                visitor,
                Some("strings"),
                strings.iter().map(|text| ErrorValue::Text(text)),
            );
        } else {
            visitor.value(Some("strings"), ErrorValue::Absent);
        }
        visitor.value(
            Some("text"),
            text.as_deref().map_or(ErrorValue::Absent, ErrorValue::Text),
        );
        if let Some(row) = row {
            visit_row(visitor, Some("row"), row);
        } else {
            visitor.value(Some("row"), ErrorValue::Absent);
        }
        if let Some(rows) = rows {
            visitor.begin_list(Some("rows"), rows.len());
            for row in rows {
                visit_row(visitor, None, row);
            }
            visitor.end_list();
        } else {
            visitor.value(Some("rows"), ErrorValue::Absent);
        }
        visitor.value(Some("frame"), retained(frame.as_ref()));
        visitor.value(Some("scratch"), retained(scratch.as_ref()));
        visitor.value(
            Some("term"),
            term.as_ref()
                .map_or(ErrorValue::Absent, |term| ErrorValue::Record(term)),
        );
        visitor.value(
            Some("primary"),
            primary
                .as_ref()
                .map_or(ErrorValue::Absent, |cause| ErrorValue::Cause(cause)),
        );
        visitor.value(
            Some("superseded"),
            superseded
                .as_ref()
                .map_or(ErrorValue::Absent, |cause| ErrorValue::Cause(cause)),
        );
    }
}

impl StructuredError for RowScratch {
    thin_rust_error::error_visit! {
        @record self { open, bound } => "sparql-results-json-scratch" {
            "open"=>List(self.open.iter().map(|frame|ErrorValue::Record(frame))),
            "bound"=>List(self.bound.iter().copied().map(ErrorValue::Boolean)),
        }
    }
}

impl StructuredError for Open {
    thin_rust_error::error_visit! {
        Binding(fields) => "sparql-results-json-open-binding" { "fields"=>Record(fields.as_ref()) },
        Triple(parts) => "sparql-results-json-open-triple" { "parts"=>Record(parts.as_ref()) },
    }
}

impl StructuredError for BindingFields {
    thin_rust_error::error_visit! {
        @record self {kind,value,language,its_dir,dir,datatype,finished} => "sparql-results-json-binding-fields" {
            "kind"=>Value(retained(self.kind.as_ref())),
            "value"=>Value(retained(self.value.as_ref())),
            "language"=>Value(retained(self.language.as_ref())),
            "its_dir"=>Value(retained(self.its_dir.as_ref())),
            "dir"=>Value(retained(self.dir.as_ref())),
            "datatype"=>Value(retained(self.datatype.as_ref())),
            "finished"=>Value(outcome(self.finished.as_ref())),
        }
    }
}

impl StructuredError for Member {
    thin_rust_error::error_visit! {
        String(text) => "sparql-results-json-string-member" { "text"=>Record(text) },
        Other => "sparql-results-json-other-member" {},
    }
}

impl StructuredError for Lexical {
    thin_rust_error::error_visit! {
        Borrowed(span) => "sparql-results-json-lexical-span" {
            "start"=>ByteCount(span.start as u128), "end"=>ByteCount(span.end as u128),
        },
        Owned(text) => "sparql-results-json-lexical-text" { "text"=>Text(text) },
    }
}

impl StructuredError for BindingValue {
    thin_rust_error::error_visit! {
        String(text) => "sparql-results-json-string-value" { "text"=>Record(text) },
        Triple(parts) => "sparql-results-json-triple-value" { "parts"=>Record(parts.as_ref()) },
        Finished(result) => "sparql-results-json-finished-value" { "result"=>Value(outcome(Some(result))) },
        Other => "sparql-results-json-other-value" {},
    }
}

impl StructuredError for TripleParts {
    thin_rust_error::error_visit! {
        @record self {subject,predicate,object,reading,finished,boxed} => "sparql-results-json-triple-parts" {
            "subject"=>Value(outcome(self.subject.as_ref())),
            "predicate"=>Value(outcome(self.predicate.as_ref())),
            "object"=>Value(outcome(self.object.as_ref())),
            "finished"=>Value(outcome(self.finished.as_ref())),
            "reading"=>Value(self.reading.map_or(ErrorValue::Absent,|component|ErrorValue::Code(match component{
                Component::Subject=>"subject",Component::Predicate=>"predicate",Component::Object=>"object",
            }))),
            "boxed"=>List(self.boxed.iter().map(|term|term.as_deref().map_or(ErrorValue::Absent,|term|ErrorValue::Record(term)))),
        }
    }
}
