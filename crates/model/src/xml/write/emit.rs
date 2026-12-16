// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::fmt::{self, Write as _};
use std::io;

use purrdf_lex::xml::{
    XML_NAMESPACE,
    escape::{self, Context},
};

use super::{Field, Id, Value};
use crate::xml::{Account, Attribute, Child, Content, Element, Item, Name, Segment, Xml};
use crate::{ModelError, ModelPath, Sink};

enum Task<'values> {
    Open(Id, &'static Element, usize),
    Close(Name),
    Text(&'values str),
    Enter(Segment),
    Leave,
}

struct Output<'out, S: ?Sized> {
    sink: &'out mut S,
    failure: Option<io::Error>,
}

impl<S: Sink + ?Sized> fmt::Write for Output<'_, S> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if self.failure.is_some() {
            return Err(fmt::Error);
        }
        self.sink.write_all_bytes(text.as_bytes()).map_err(|error| {
            self.failure = Some(error);
            fmt::Error
        })
    }
}

struct Emitter<'a, 'path, 'out, S: ?Sized> {
    codec: Xml,
    base: &'a ModelPath<'path>,
    at: Vec<Segment>,
    values: &'a [Value],
    pending: Vec<Task<'a>>,
    account: &'a mut Account,
    output: Output<'out, S>,
}

pub(super) fn emit<S: Sink + ?Sized>(
    codec: Xml,
    sink: &mut S,
    values: &[Value],
    account: &mut Account,
    path: &ModelPath<'_>,
    root: Id,
) -> Result<(), ModelError> {
    let mut emitter = Emitter {
        codec,
        base: path,
        at: Vec::new(),
        values,
        pending: Vec::new(),
        account,
        output: Output {
            sink,
            failure: None,
        },
    };
    emitter
        .run(root)
        .map_err(|error| crate::xml::locate(error, &emitter.at))
}

impl<'a, S: Sink + ?Sized> Emitter<'a, '_, '_, S> {
    fn mismatch(&self, expected: &'static str) -> ModelError {
        ModelError::mismatch(self.base, expected)
    }

    fn task(&mut self, task: Task<'a>) -> Result<(), ModelError> {
        self.account
            .admit(self.base, |mem| mem.push(&mut self.pending, task))
    }

    fn enter(&mut self, segment: Segment) -> Result<(), ModelError> {
        self.account
            .admit(self.base, |mem| mem.push(&mut self.at, segment))
    }

    fn run(&mut self, root: Id) -> Result<(), ModelError> {
        self.task(Task::Open(root, self.codec.root, 1))?;
        while let Some(task) = self.pending.pop() {
            match task {
                Task::Open(value, element, depth) => self.open(value, element, depth)?,
                Task::Close(name) => {
                    self.write("</")?;
                    self.element_name(name)?;
                    self.write(">")?;
                }
                Task::Text(text) => self.escaped(text, Context::Text)?,
                Task::Enter(segment) => self.enter(segment)?,
                Task::Leave => {
                    self.at.pop();
                }
            }
        }
        Ok(())
    }

    fn value(&self, mut id: Id) -> &'a Value {
        // A value is inserted after its children, so wrapper ids decrease.
        while let Value::Wrapper(child) = self.values[id] {
            id = child;
        }
        &self.values[id]
    }

    fn lexical(&self, id: Id) -> Result<&'a str, ModelError> {
        let Value::Text(text) = self.value(id) else {
            return Err(self.mismatch("one lexical scalar for the XML attribute or text"));
        };
        Ok(text)
    }

    fn open(&mut self, id: Id, layout: &'static Element, depth: usize) -> Result<(), ModelError> {
        if depth > self.codec.limits.max_depth {
            return Err(ModelError::detailed(
                self.base,
                "an XML element within the depth limit",
                crate::Detail::Depth {
                    limit: self.codec.limits.max_depth,
                    attempted: depth as u128,
                },
            ));
        }
        if !layout.valid() {
            return Err(self.mismatch("an unambiguous and valid XML layout"));
        }
        let name = layout.name();
        self.task(Task::Close(name))?;
        let start = self.pending.len();
        match *layout {
            Element::Scalar(_) => {
                let text = self.lexical(id)?;
                self.start_tag(name)?;
                self.task(Task::Text(text))?;
            }
            Element::Record {
                attributes,
                content,
                ..
            } => {
                let Value::Record(fields) = self.value(id) else {
                    return Err(self.mismatch("an XML record value"));
                };
                if fields
                    .iter()
                    .any(|field| !mapped(&field.name, attributes, content))
                {
                    return Err(self.mismatch("XML layout entries for all model fields"));
                }
                self.schedule(fields, content, depth)?;
                self.record_start(name, attributes, fields)?;
            }
        }
        self.pending[start..].reverse();
        Ok(())
    }

    fn schedule(
        &mut self,
        fields: &'a [Field],
        content: Content,
        depth: usize,
    ) -> Result<(), ModelError> {
        match content {
            Content::Text { field } => {
                self.enter(Segment::Field(field))?;
                let id = record_field(fields, field)
                    .ok_or_else(|| self.mismatch("a value for the XML text field"))?;
                let text = self.lexical(id)?;
                self.at.pop();
                self.task(Task::Enter(Segment::Field(field)))?;
                self.task(Task::Text(text))?;
                self.task(Task::Leave)
            }
            Content::Children(groups) => self.groups(fields, groups, depth),
            Content::Ordered { field, items } => self.ordered_field(fields, field, items, depth),
        }
    }

    fn groups(
        &mut self,
        fields: &'a [Field],
        groups: &'static [Child],
        depth: usize,
    ) -> Result<(), ModelError> {
        for group in groups {
            self.enter(Segment::Field(group.field))?;
            let value = record_field(fields, group.field);
            if group.repeated {
                let Some(Value::Sequence(items)) = value.map(|id| self.value(id)) else {
                    return Err(self.mismatch("a sequence for the repeated XML child field"));
                };
                self.task(Task::Enter(Segment::Field(group.field)))?;
                for (index, &id) in items.iter().enumerate() {
                    self.task(Task::Enter(Segment::Index(index)))?;
                    self.task(Task::Open(id, group.element, depth + 1))?;
                    self.task(Task::Leave)?;
                }
                self.task(Task::Leave)?;
            } else if let Some(id) = value.filter(|id| !matches!(self.values[*id], Value::Absent)) {
                self.task(Task::Enter(Segment::Field(group.field)))?;
                self.task(Task::Open(id, group.element, depth + 1))?;
                self.task(Task::Leave)?;
            }
            self.at.pop();
        }
        Ok(())
    }

    fn ordered_field(
        &mut self,
        fields: &'a [Field],
        field: &'static str,
        items: &'static [Item],
        depth: usize,
    ) -> Result<(), ModelError> {
        self.enter(Segment::Field(field))?;
        let Some(Value::Sequence(values)) = record_field(fields, field).map(|id| self.value(id))
        else {
            return Err(self.mismatch("one sequence for XML ordered content"));
        };
        self.task(Task::Enter(Segment::Field(field)))?;
        let mut follows_text = false;
        for (index, &id) in values.iter().enumerate() {
            self.enter(Segment::Index(index))?;
            self.task(Task::Enter(Segment::Index(index)))?;
            follows_text = self.ordered_item(id, items, follows_text, depth)?;
            self.task(Task::Leave)?;
            self.at.pop();
        }
        self.at.pop();
        self.task(Task::Leave)
    }

    fn ordered_item(
        &mut self,
        id: Id,
        items: &'static [Item],
        follows_text: bool,
        depth: usize,
    ) -> Result<bool, ModelError> {
        let Value::Variant { name, value } = self.value(id) else {
            return Err(self.mismatch("a newtype variant in XML ordered content"));
        };
        let item = items
            .iter()
            .find(|item| item.variant() == name)
            .ok_or_else(|| self.mismatch("an XML ordered-content variant in the layout"))?;
        if let Some(layout) = item.child() {
            self.task(Task::Open(*value, layout, depth + 1))?;
            Ok(false)
        } else {
            let text = self.lexical(*value)?;
            if follows_text || text.is_empty() {
                return Err(self.mismatch("one nonempty XML text run between elements"));
            }
            self.task(Task::Text(text))?;
            Ok(true)
        }
    }

    fn sink_result(&mut self, result: fmt::Result) -> Result<(), ModelError> {
        if let Some(error) = self.output.failure.take() {
            return Err(ModelError::sink(self.base, error));
        }
        result.map_err(|cause| {
            ModelError::sink(
                self.base,
                purrdf_hash::error::io_error(io::ErrorKind::Other, cause),
            )
        })
    }

    fn write(&mut self, text: &str) -> Result<(), ModelError> {
        let result = self.output.write_str(text);
        self.sink_result(result)
    }

    fn escaped(&mut self, text: &str, context: Context) -> Result<(), ModelError> {
        escape::push_into(text, context, &mut self.output)
            .map_err(|cause| ModelError::malformed(self.base, "an XML character value", cause))?;
        self.sink_result(Ok(()))
    }

    fn element_name(&mut self, name: Name) -> Result<(), ModelError> {
        if let Some(namespace) = name.namespace {
            self.write(if namespace == XML_NAMESPACE {
                "xml:"
            } else {
                "e:"
            })?;
        }
        self.write(name.local)
    }

    fn start_name(&mut self, name: Name) -> Result<(), ModelError> {
        self.write("<")?;
        self.element_name(name)?;
        if let Some(namespace) = name
            .namespace
            .filter(|&namespace| namespace != XML_NAMESPACE)
        {
            self.write(" xmlns:e=\"")?;
            self.escaped(namespace, Context::Attribute)?;
            self.write("\"")?;
        }
        Ok(())
    }

    fn start_tag(&mut self, name: Name) -> Result<(), ModelError> {
        self.start_name(name)?;
        self.write(">")
    }

    fn record_start(
        &mut self,
        name: Name,
        attributes: &'static [Attribute],
        fields: &'a [Field],
    ) -> Result<(), ModelError> {
        self.start_name(name)?;
        for (index, attribute) in attributes.iter().enumerate() {
            if let Some(id) = record_field(fields, attribute.field)
                .filter(|id| !matches!(self.values[*id], Value::Absent))
            {
                self.enter(Segment::Field(attribute.field))?;
                let value = self.lexical(id)?;
                self.attribute(attribute.name, index, value)?;
                self.at.pop();
            }
        }
        self.write(">")
    }

    fn attribute(&mut self, name: Name, index: usize, value: &str) -> Result<(), ModelError> {
        match name.namespace {
            Some(XML_NAMESPACE) => self.write(" xml:")?,
            Some(namespace) => {
                let result = write!(self.output, " xmlns:a{index}=\"");
                self.sink_result(result)?;
                self.escaped(namespace, Context::Attribute)?;
                let result = write!(self.output, "\" a{index}:");
                self.sink_result(result)?;
            }
            None => self.write(" ")?,
        }
        self.write(name.local)?;
        self.write("=\"")?;
        self.escaped(value, Context::Attribute)?;
        self.write("\"")
    }
}

fn record_field(fields: &[Field], name: &str) -> Option<Id> {
    fields
        .iter()
        .find(|field| field.name == name)
        .map(|field| field.value)
}

fn mapped(field: &str, attributes: &[Attribute], content: Content) -> bool {
    attributes.iter().any(|attribute| attribute.field == field)
        || match content {
            Content::Text { field: name } | Content::Ordered { field: name, .. } => field == name,
            Content::Children(children) => children.iter().any(|child| field == child.field),
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    static ROOT: Element = Element::Scalar(Name {
        namespace: None,
        local: "r",
    });

    /// Accepts bytes until it is asked to take the escaped fragment.
    struct FailsOnEscape;

    impl Sink for FailsOnEscape {
        fn write_some(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes == b"&amp;" {
                return Err(io::Error::other("closed on the escaped fragment"));
            }
            Ok(bytes.len())
        }
    }

    /// A sink failure raised while escaped text is written is returned by
    /// `escaped` itself, so the failing write is reported at the call that
    /// caused it and not at a later write.
    #[test]
    fn escaped_returns_the_sink_failure_of_its_own_write() {
        let codec = Xml::new(&ROOT, crate::xml::Limits::default());
        let path = ModelPath::root();
        let mut account = Account::new(1 << 20);
        let mut sink = FailsOnEscape;
        let mut emitter = Emitter {
            codec,
            base: &path,
            at: Vec::new(),
            values: &[],
            pending: Vec::new(),
            account: &mut account,
            output: Output {
                sink: &mut sink,
                failure: None,
            },
        };
        emitter.escaped("ok", Context::Text).unwrap();
        let error = emitter.escaped("&", Context::Text).unwrap_err();
        assert!(
            matches!(
                &error.kind,
                crate::ModelErrorKind::Sink(cause) if cause.to_string() == "closed on the escaped fragment"
            ),
            "{error:?}"
        );
    }
}
