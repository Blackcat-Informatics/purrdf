// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::BTreeSet;
use std::fmt::{self, Write};

use proc_macro::{Delimiter, Group, Punct, Spacing, Span, TokenStream, TokenTree};

use crate::Diagnostic;
use crate::parse::{self, Attributes, Body, DefaultValue, Field, Fields, Item, Variant};

const SOME: &str = "::core::option::Option::Some";
const NONE: &str = "::core::option::Option::None";
const OK: &str = "::core::result::Result::Ok";
const ERR: &str = "::core::result::Result::Err";

pub(crate) fn generate(item: &Item) -> Result<TokenStream, Diagnostic> {
    let emitter = Emitter::new(item);
    let items = emitter.generate().parse::<TokenStream>().map_err(|_| {
        Diagnostic::new(
            Span::call_site(),
            "Model could not generate a mapping for this Rust declaration",
        )
    })?;
    let mut scope = binding_shield(&items, &emitter.local);
    scope.extend(items);
    let mut output = "const _: () ="
        .parse::<TokenStream>()
        .expect("literal Model scope header");
    output.extend([
        TokenTree::Group(Group::new(Delimiter::Brace, scope)),
        TokenTree::Punct(Punct::new(';', Spacing::Alone)),
    ]);
    Ok(output)
}

fn binding_shield(items: &TokenStream, prefix: &str) -> TokenStream {
    // The prefix is absent from authored identifiers, including attribute
    // paths. A function import shadows an ambient constant without resolving
    // as a constant pattern where the generated name binds a value.
    let mut names = BTreeSet::new();
    parse::collect_identifiers(items.clone(), &mut names);
    let mut imports = String::new();
    for name in names.iter().filter(|name| name.starts_with(prefix)) {
        append(&mut imports, format_args!("drop as {name},"));
    }
    if imports.is_empty() {
        return TokenStream::new();
    }
    format!(
        "#[allow(unused_imports, reason = \"keep generated bindings out of constant patterns\")]
         use ::core::mem::{{{imports}}};"
    )
    .parse()
    .expect("literal import path and compiler-accepted identifiers")
}

fn append(buffer: &mut String, text: fmt::Arguments<'_>) {
    // The destination is String and the emitter formats only strings and
    // integers, whose formatting cannot return an error on that destination.
    buffer
        .write_fmt(text)
        .expect("infallible generated Rust formatting");
}

#[derive(Clone, Copy)]
enum Mode {
    Encode,
    Decode,
    Describe,
    Names,
    Resource,
}

struct FieldBounds<'a> {
    field: &'a Field,
    uses_generic: bool,
    recursive: bool,
}

struct Emitter<'a> {
    fields: Vec<FieldBounds<'a>>,
    borrowed: BTreeSet<&'a str>,
    item: &'a Item,
    de: String,
    target: String,
    base: String,
    state_name: String,
    local: String,
}

impl<'a> Emitter<'a> {
    fn new(item: &'a Item) -> Self {
        let de = format!("'{}", unused_name("__purrdf_de", &item.identifiers));
        let target = format!("{}{}", item.name, brackets(&item.generics.arguments));
        let base = unused_name("__purrdf_model", &item.identifiers);
        let state_name = unused_name("PurrdfRecordState", &item.identifiers);
        // A single fresh namespace covers all emitted bindings, including the
        // indexed names used for enum and positional fields.
        let mut local = "__model_".to_owned();
        while item.identifiers.iter().any(|name| name.starts_with(&local)) {
            local.push('_');
        }
        // The same declaration contributes bounds to every generated impl.
        // Concrete declarations without parameters need no type tokenization.
        let generics = &item.generics;
        let mut borrowed = BTreeSet::new();
        let mut analyze = |field: &'a Field| {
            let (uses_generic, recursive) =
                if field.attributes.skip.is_none() && !generics.arguments.is_empty() {
                    let words = token_words(&field.ty);
                    let uses_generic = generics
                        .arguments
                        .iter()
                        .filter(|name| !name.starts_with('\''))
                        .any(|name| words.contains(name.trim_start_matches("r#")));
                    if !uses_generic || field.attributes.with.is_some() {
                        borrowed.extend(
                            generics
                                .lifetime_names
                                .iter()
                                .filter(|name| words.contains(name.trim_start_matches('\'')))
                                .map(String::as_str),
                        );
                    }
                    (
                        uses_generic,
                        uses_generic && refers_to_model(&field.ty, &item.name),
                    )
                } else {
                    (false, false)
                };
            FieldBounds {
                field,
                uses_generic,
                recursive,
            }
        };
        let fields = match &item.body {
            Body::Struct(fields) => field_list(fields).iter().map(&mut analyze).collect(),
            Body::Enum(variants) => variants
                .iter()
                .flat_map(|variant| field_list(&variant.fields))
                .map(&mut analyze)
                .collect(),
        };
        Self {
            fields,
            borrowed,
            item,
            de,
            target,
            base,
            state_name,
            local,
        }
    }

    fn generate(&self) -> String {
        let base = &self.base;
        let alias = self
            .item
            .attributes
            .crate_path
            .as_deref()
            .unwrap_or("::purrdf_model");
        let mut out = format!("use {alias} as {base};");
        let shape = match &self.item.body {
            Body::Struct(fields) => struct_shape(base, fields),
            Body::Enum(variants) => enum_shape(base, variants, &self.item.attributes),
        };
        let name = parse::canonical(&self.item.name, &self.item.attributes);
        let describe = format!(
            "fn describe() -> {base}::Description {{
                {base}::Description {{ name: {SOME}({name:?}), shape: {shape} }}
            }}"
        );
        out.push_str(&self.implementation("Describe", Mode::Describe, &describe));
        match &self.item.body {
            Body::Struct(Fields::Record(fields)) => {
                out.push_str(&self.record(fields));
                if let Some(resource) = &self.item.attributes.resource {
                    out.push_str(&self.resource(fields, resource));
                }
            }
            Body::Struct(fields) => out.push_str(&self.positional_struct(fields)),
            Body::Enum(variants) => out.push_str(&self.enumeration(variants)),
        }
        out
    }

    fn signature(&self, mode: Mode) -> (String, String) {
        let base = &self.base;
        let generics = &self.item.generics;
        let mut params = generics.declarations.clone();
        let mut bounds = BTreeSet::new();
        if matches!(mode, Mode::Decode) {
            params.insert(0, self.de.clone());
            for lifetime in &self.borrowed {
                bounds.insert(format!("{}: {lifetime}", self.de));
            }
        }
        for &FieldBounds {
            field,
            uses_generic,
            recursive,
        } in &self.fields
        {
            if (matches!(mode, Mode::Decode)
                || (matches!(mode, Mode::Resource) && field.attributes.skip.is_some()))
                && takes_default(&field.attributes)
            {
                bounds.insert(format!("{}: ::core::default::Default", field.ty));
            }
            if field.attributes.skip.is_some() {
                continue;
            }
            if matches!(mode, Mode::Resource) {
                let resource = self
                    .item
                    .attributes
                    .resource
                    .as_deref()
                    .expect("resource derive");
                let contract = if field.attributes.flatten.is_some() {
                    "ResourceModel"
                } else {
                    "ResourceField"
                };
                if uses_generic && !recursive {
                    bounds.insert(format!("{}: {resource}::{contract}", field.ty));
                }
                continue;
            }
            if field.attributes.with.is_some() {
                continue;
            }
            if field.attributes.flatten.is_some() {
                let trait_ = match mode {
                    Mode::Encode => format!("{base}::EncodeRecord"),
                    Mode::Decode => format!("{base}::DecodeRecord<{}> + {base}::Describe", self.de),
                    Mode::Describe => format!("{base}::Describe"),
                    Mode::Names => format!("{base}::RecordNames"),
                    Mode::Resource => unreachable!(),
                };
                bounds.insert(format!("{}: {trait_}", field.ty));
                continue;
            }
            if uses_generic && !recursive {
                let trait_ = match mode {
                    Mode::Encode => format!("{base}::Encode"),
                    Mode::Decode => format!("{base}::Decode<{}> + {base}::Describe", self.de),
                    Mode::Describe => format!("{base}::Describe"),
                    Mode::Names | Mode::Resource => continue,
                };
                bounds.insert(format!("{}: {trait_}", field.ty));
            }
        }
        let mut predicates = Vec::new();
        if !generics.predicates.is_empty() {
            predicates.push(generics.predicates.clone());
        }
        predicates.extend(bounds);
        let where_clause = if predicates.is_empty() {
            String::new()
        } else {
            format!("where {}", predicates.join(", "))
        };
        (brackets(&params), where_clause)
    }

    fn implementation(&self, trait_: &str, mode: Mode, body: &str) -> String {
        let base = &self.base;
        self.trait_impl(&format!("{base}::{trait_}"), mode, body)
    }

    fn trait_impl(&self, trait_: &str, mode: Mode, body: &str) -> String {
        let (params, predicates) = self.signature(mode);
        format!(
            "impl{params} {trait_} for {} {predicates} {{ {body} }}",
            self.target
        )
    }

    fn encode_impl(&self, body: &str) -> String {
        let local = &self.local;
        let base = &self.base;
        self.implementation(
            "Encode",
            Mode::Encode,
            &format!(
            "fn encode(&self, {local}path: &{base}::ModelPath<'_>, {local}writer: &mut dyn {base}::ValueWriter)
             -> ::core::result::Result<(), {base}::ModelError> {{
                {body}
             }}"
        ),
        )
    }

    fn decode_impl(&self, body: &str) -> String {
        let local = &self.local;
        let base = &self.base;
        let de = &self.de;
        self.implementation(
            &format!("Decode<{de}>"),
            Mode::Decode,
            &format!(
            "fn decode({local}path: &{base}::ModelPath<'_>, {local}reader: &mut dyn {base}::ValueReader<{de}>)
             -> ::core::result::Result<Self, {base}::ModelError> {{
                {body}
             }}"
        ),
        )
    }

    fn positional_struct(&self, fields: &Fields) -> String {
        let local = &self.local;
        let base = &self.base;
        let (encode, decode) = match fields {
            Fields::Unit => (
                format!("{local}writer.write({local}path, {base}::Event::Scalar({base}::Scalar::Unit))"),
                format!(
                    "match {local}reader.read({local}path, {base}::ReadHint::Value({base}::Shape::Unit))? {{
                        {SOME}({base}::Event::Scalar({base}::Scalar::Unit)) => {OK}(Self),
                        _ => {ERR}({base}::ModelError::mismatch({local}path, \"unit model\")),
                    }}"
                ),
            ),
            Fields::Tuple(fields) => {
                let kind = if fields.len() == 1 {
                    "Newtype"
                } else {
                    "Tuple"
                };
                let count = count(fields);
                let member_code = tuple_write(base, local, fields, |index| format!("&self.{index}"));
                let read = self.tuple_read(fields, "Self");
                (
                    format!(
                        "{local}writer.write({local}path, {base}::Event::Begin {{ kind: {base}::Compound::{kind}, members: {SOME}({count}) }})?;
                         {member_code}
                         {local}writer.write({local}path, {base}::Event::End)"
                    ),
                    format!(
                        "let {SOME}({base}::Event::Begin {{ kind: {base}::Compound::{kind}, members: {local}members }}) =
                            {local}reader.read({local}path, {base}::ReadHint::Value(<Self as {base}::Describe>::describe().shape))?
                         else {{ return {ERR}({base}::ModelError::mismatch({local}path, \"positional model\")); }};
                         {read}"
                    ),
                )
            }
            Fields::Record(_) => unreachable!("record generation uses field dispatch"),
        };
        self.encode_impl(&encode) + &self.decode_impl(&decode)
    }

    fn resource(&self, fields: &[Field], rdf: &str) -> String {
        let local = &self.local;
        let dataset = unused_name("PurrdfDataset", &self.item.identifiers);
        let mut read = String::new();
        let mut write = String::new();
        for field in fields {
            let member = field.name.as_deref().expect("named resource field");
            let key = field_name(field);
            if field.attributes.skip.is_some() {
                let default = default_fn(&field.attributes)
                    .unwrap_or_else(|| "::core::default::Default::default".to_owned());
                append(&mut read, format_args!("{member}: {default}(),"));
            } else if field.attributes.flatten.is_some() {
                append(
                    &mut read,
                    format_args!("{member}: {rdf}::ResourceModel::read({local}reader)?,"),
                );
                append(
                    &mut write,
                    format_args!("{rdf}::ResourceModel::write(&self.{member}, {local}writer)?;"),
                );
            } else {
                append(
                    &mut read,
                    format_args!(
                        "{member}: {rdf}::ResourceField::read_field({local}reader, {key:?})?,"
                    ),
                );
                append(
                    &mut write,
                    format_args!(
                        "{rdf}::ResourceField::write_field(&self.{member}, {local}writer, {key:?})?;"
                    ),
                );
            }
        }
        self.trait_impl(&format!("{rdf}::ResourceModel"), Mode::Resource, &format!(
            "fn read<{dataset}: {rdf}::DatasetView>({local}reader: &mut {rdf}::ResourceReader<'_, {dataset}>)
             -> ::core::result::Result<Self, {rdf}::ReadError<{dataset}::ReadError>> {{
                {OK}(Self {{ {read} }})
             }}
             fn write(&self, {local}writer: &mut {rdf}::ResourceWriter<'_>)
             -> ::core::result::Result<(), {rdf}::Fault> {{
                {write} {OK}(())
             }}"
        ))
    }

    fn record(&self, fields: &[Field]) -> String {
        let local = &self.local;
        let base = &self.base;
        let (claim, visits) = names(base, local, fields);
        let names = self.implementation("RecordNames", Mode::Names, &format!(
            "fn claim({local}name: &str) -> {base}::FieldClaim {{ {claim} }}
             fn visit_names({local}visit: &mut dyn FnMut(&'static str) ->
                ::core::result::Result<(), {base}::ModelError>) -> ::core::result::Result<(), {base}::ModelError>
             {{ {visits} {OK}(()) }}"
        ));
        let flattened = has_flatten(fields);
        let encode = self.record_encoding(fields, flattened);
        let (params, predicates) = self.signature(Mode::Decode);
        let params = original_self(&params, &self.target);
        let predicates = original_self(&predicates, &self.target);
        let de = &self.de;
        let state_name = &self.state_name;
        let mut state_params = self.item.generics.arguments.clone();
        state_params.insert(0, de.clone());
        let state_target = format!("{state_name}{}", brackets(&state_params));
        let state_types = original_self(&self.record_state_types(fields), &self.target);
        // Public associated types may not reveal private field types. The named
        // wrapper stays inside the expansion's anonymous const and owns its slots.
        let state = format!(
            "pub struct {state_name}{params} {predicates} {{
                slots: {state_types},
                marker: ::core::marker::PhantomData<fn(&{de} ()) -> {}>,
            }}",
            self.target
        );
        let start = self.record_start(fields);
        let dispatch = self.record_dispatch(fields);
        let finish = self.record_finish(fields, "Self");
        let decode_record = self.implementation(&format!("DecodeRecord<{de}>"), Mode::Decode, &format!(
            "type Fields = {state_target};
             fn start_fields() -> Self::Fields {{
                 {state_name} {{ slots: {start}, marker: ::core::marker::PhantomData }}
             }}
             fn decode_field({local}state: &mut Self::Fields, {local}name: &str, {local}path: &{base}::ModelPath<'_>,
                {local}reader: &mut dyn {base}::ValueReader<{de}>) -> ::core::result::Result<(), {base}::ModelError> {{
                let {local}values = &mut {local}state.slots;
                if <Self as {base}::RecordNames>::claim({local}name) != {base}::FieldClaim::One {{
                    return {ERR}({base}::ModelError::mismatch(&{local}path.key({local}name), \"unique known model field\"));
                }}
                {dispatch}
             }}
             fn finish_fields({local}state: Self::Fields, {local}path: &{base}::ModelPath<'_>)
                -> ::core::result::Result<Self, {base}::ModelError> {{
                let {local}values = {local}state.slots;
                let _ = (&{local}values, {local}path);
                {finish}
             }}"
        ));
        let decode = self.decode_impl(&format!(
            "{base}::decode_record({local}path, {local}reader, <Self as {base}::Describe>::describe().shape, {flattened})"
        ));
        names + &encode + &state + &decode_record + &decode
    }

    fn record_encoding(&self, fields: &[Field], flattened: bool) -> String {
        let local = &self.local;
        let base = &self.base;
        let encode_fields = record_write(base, local, fields, |field, _| {
            format!("&self.{}", field.name.as_deref().unwrap_or_default())
        });
        let fields_method = format!(
            "fn encode_fields(&self, {local}path: &{base}::ModelPath<'_>, {local}writer: &mut dyn {base}::ValueWriter)
             -> ::core::result::Result<(), {base}::ModelError>"
        );
        let write_fields = format!(
            "{fields_method} {{
                let _ = ({local}path, &mut *{local}writer);
                {encode_fields}
                {OK}(())
             }}"
        );
        let (check, write, encode_record) = if flattened {
            let field_writer = unused_name("PurrdfWriteFields", &self.item.identifiers);
            let check = format!("{base}::check_record_names::<Self>({local}path, {NONE})?;");
            let write = format!(
                "<Self as {field_writer}>::encode_fields(self, {local}path, {local}writer)"
            );
            // The record and field-only entry points share the emitter, but
            // each checks the combined names before its first write.
            let field_only = self.implementation(
                "EncodeRecord",
                Mode::Encode,
                &format!("{fields_method} {{ {check} {write} }}"),
            );
            let helper = self.trait_impl(&field_writer, Mode::Encode, &write_fields);
            (
                check,
                write,
                format!("trait {field_writer} {{ {fields_method}; }} {helper} {field_only}"),
            )
        } else {
            (
                String::new(),
                format!(
                    "<Self as {base}::EncodeRecord>::encode_fields(self, {local}path, {local}writer)"
                ),
                self.implementation("EncodeRecord", Mode::Encode, &write_fields),
            )
        };
        let count = count_hint(fields);
        let encode = self.encode_impl(&format!(
            "{check}
             {local}writer.write({local}path, {base}::Event::Begin {{ kind: {base}::Compound::Record, members: {count} }})?;
             {write}?;
             {local}writer.write({local}path, {base}::Event::End)"
        ));
        encode_record + &encode
    }

    fn record_state_types(&self, fields: &[Field]) -> String {
        let base = &self.base;
        let de = &self.de;
        tuple_list(fields.iter().map(|field| {
            let ty = &field.ty;
            if field.attributes.skip.is_some() {
                "()".to_owned()
            } else if field.attributes.flatten.is_some() {
                format!("<{ty} as {base}::DecodeRecord<{de}>>::Fields")
            } else {
                format!("::core::option::Option<{ty}>")
            }
        }))
    }

    fn record_start(&self, fields: &[Field]) -> String {
        let base = &self.base;
        let de = &self.de;
        tuple_list(fields.iter().map(|field| {
            let ty = &field.ty;
            if field.attributes.skip.is_some() {
                "()".to_owned()
            } else if field.attributes.flatten.is_some() {
                format!("<{ty} as {base}::DecodeRecord<{de}>>::start_fields()")
            } else {
                NONE.to_owned()
            }
        }))
    }

    fn record_dispatch(&self, fields: &[Field]) -> String {
        let local = &self.local;
        let base = &self.base;
        let de = &self.de;
        let mut direct = String::new();
        let mut flat = String::new();
        for (index, field) in fields.iter().enumerate() {
            if field.attributes.skip.is_some() {
                continue;
            }
            let ty = &field.ty;
            if field.attributes.flatten.is_some() {
                append(&mut flat, format_args!(
                    "if <{ty} as {base}::RecordNames>::claim({local}name) == {base}::FieldClaim::One {{
                        return <{ty} as {base}::DecodeRecord<{de}>>::decode_field(&mut {local}values.{index}, {local}name, {local}path, {local}reader);
                     }}"
                ));
            } else {
                let primary = field_name(field);
                let patterns = name_patterns(primary, &field.attributes);
                let decode = field_operation(field, &format!("{base}::Decode<{de}>"), "decode");
                append(
                    &mut direct,
                    format_args!(
                        "{patterns} => return {base}::read_field(&mut {local}values.{index}, &{local}path.field({primary:?}), {local}reader, {decode}),"
                    ),
                );
            }
        }
        format!(
            "let _ = (&mut *{local}values, &mut *{local}reader);
             match {local}name {{ {direct} _ => {{}} }}
             {flat}
             {ERR}({base}::ModelError::mismatch(&{local}path.key({local}name), \"known model field\"))"
        )
    }

    fn record_finish(&self, fields: &[Field], constructor: &str) -> String {
        let local = &self.local;
        let base = &self.base;
        let de = &self.de;
        let mut values = String::new();
        for (index, field) in fields.iter().enumerate() {
            let name = field.name.as_deref().unwrap_or_default();
            let primary = field_name(field);
            let ty = &field.ty;
            let slot = format!("{local}values.{index}");
            let expr = if field.attributes.skip.is_some() {
                default_fn(&field.attributes).map_or_else(
                    || "::core::default::Default::default()".to_owned(),
                    |f| format!("{f}()"),
                )
            } else if field.attributes.flatten.is_some() {
                format!("<{ty} as {base}::DecodeRecord<{de}>>::finish_fields({slot}, {local}path)?")
            } else {
                default_fn(&field.attributes).map_or_else(
                    || format!("{slot}.ok_or_else(|| {base}::ModelError::mismatch(&{local}path.field({primary:?}), \"required model field\"))?"),
                    |f| format!("{slot}.unwrap_or_else({f})"),
                )
            };
            append(&mut values, format_args!("{name}: {expr},"));
        }
        format!("{OK}({constructor} {{ {values} }})")
    }

    fn tuple_read(&self, fields: &[Field], constructor: &str) -> String {
        let local = &self.local;
        let base = &self.base;
        let de = &self.de;
        let mut steps = String::new();
        let mut values = String::new();
        let mut position = 0;
        for (index, field) in fields.iter().enumerate() {
            let variable = format!("{local}member_{index}");
            append(&mut values, format_args!("{variable},"));
            if field.attributes.skip.is_some() {
                let default = default_fn(&field.attributes)
                    .unwrap_or_else(|| "::core::default::Default::default".to_owned());
                append(&mut steps, format_args!("let {variable} = {default}();"));
                continue;
            }
            let describe = field_operation(field, &format!("{base}::Describe"), "describe");
            let decode = field_operation(field, &format!("{base}::Decode<{de}>"), "decode");
            let value = default_fn(&field.attributes).map_or_else(
                || format!("return {ERR}({base}::ModelError::mismatch(&{local}at, \"required positional model field\"))"),
                |f| format!("{f}()"),
            );
            append(&mut steps, format_args!(
                "let {local}at = {local}path.index({position});
                 let {variable} = match {base}::read_position(&mut {local}ended, &{local}at, {local}reader, {describe}().shape, {decode})? {{
                    {SOME}({local}value) => {{ {local}seen += 1; {local}value }}
                    {NONE} => {{ {value} }}
                 }};"
            ));
            position += 1;
        }
        format!(
            "let mut {local}seen = 0;
             let mut {local}ended = false;
             {steps}
             if !{local}ended {{ {base}::read_model_end({local}path, {local}reader)?; }}
             if {local}members.is_some_and(|{local}count| {local}count != {local}seen) {{
                 return {ERR}({base}::ModelError::mismatch({local}path, \"declared positional member count\"));
             }}
             {OK}({constructor}({values}))"
        )
    }

    fn enumeration(&self, variants: &[Variant]) -> String {
        let local = &self.local;
        let base = &self.base;
        if variants.is_empty() {
            return self.encode_impl("match *self {}")
                + &self.decode_impl(&format!(
                    "{ERR}({base}::ModelError::mismatch({local}path, \"inhabited model variant\"))"
                ));
        }
        let attrs = &self.item.attributes;
        let tag = tag_style(base, attrs);
        let variant_event = if tag.is_some() {
            "TaggedVariant"
        } else {
            "Variant"
        };
        let mut encoders = String::new();
        let mut decoders = String::new();
        for (ordinal, variant) in variants.iter().enumerate() {
            let name = parse::canonical(&variant.name, &variant.attributes);
            let cases = name_patterns(name, &variant.attributes);
            let constructor = format!("Self::{}", variant.name);
            let fields = field_list(&variant.fields);
            let shape = variant_shape(&variant.fields);
            let count = count_hint(fields);
            let mut pattern = constructor.clone();
            let binder = |index| format!("{local}member_{index}");
            let (check, encode, decode) = match &variant.fields {
                Fields::Unit => (String::new(), String::new(), format!(
                    "if {local}members.is_some_and(|{local}count| {local}count != 0) {{
                        return {ERR}({base}::ModelError::mismatch({local}path, \"unit variant member count\"));
                     }}
                     {base}::read_model_end({local}path, {local}reader)?;
                     {OK}({constructor})"
                )),
                Fields::Tuple(fields) => {
                    let values = fields.iter().enumerate().map(|(index, field)| {
                        if field.attributes.skip.is_some() { "_, ".to_owned() } else { format!("{},", binder(index)) }
                    }).collect::<String>();
                    append(&mut pattern, format_args!("({values})"));
                    (String::new(), tuple_write(base, local, fields, binder), self.tuple_read(fields, &constructor))
                }
                Fields::Record(fields) => {
                    let mut values = String::new();
                    for (index, field) in fields.iter().enumerate().filter(|(_, field)| field.attributes.skip.is_none()) {
                        append(&mut values, format_args!("{}: {},", field.name.as_deref().unwrap_or_default(), binder(index)));
                    }
                    append(&mut pattern, format_args!("{{ {values} .. }}"));
                    let check = variant_record_names(base, local, fields, attrs);
                    let encode = record_write(base, local, fields, |_, index| binder(index));
                    let start = self.record_start(fields);
                    let dispatch = self.record_dispatch(fields);
                    let finish = self.record_finish(fields, &constructor);
                    let decode = format!(
                        "{check}
                         let mut {local}slots = {start};
                         {base}::read_record_fields({local}path, {local}reader, {local}members, |{local}name, {local}reader| {{
                            let {local}values = &mut {local}slots;
                            {dispatch}
                         }})?;
                         let {local}values = {local}slots;
                         let _ = (&{local}values, {local}path);
                         {finish}"
                    );
                    (check, encode, decode)
                }
            };
            let tag_member = tag
                .as_ref()
                .map_or_else(String::new, |tag| format!("tag: {tag},"));
            append(
                &mut encoders,
                format_args!(
                    "{pattern} => {{
                    {check}
                    {local}writer.write({local}path, {base}::Event::Begin {{
                        kind: {base}::Compound::{variant_event} {{
                            name: ::std::borrow::Cow::Borrowed({name:?}),
                            ordinal: {SOME}({ordinal}),
                            shape: {base}::VariantShape::{shape},
                            {tag_member}
                        }},
                        members: {count},
                    }})?;
                    {encode}
                    {local}writer.write({local}path, {base}::Event::End)
                 }},"
                ),
            );
            append(
                &mut decoders,
                format_args!(
                    "{cases} if {local}ordinal.is_none_or(|{local}ordinal| {local}ordinal == {ordinal})
                    && {local}shape == {base}::VariantShape::{shape} => {{
                    {decode}
                }},"
                ),
            );
        }
        let tag_pattern = if tag.is_some() {
            format!("tag: {local}observed_tag,")
        } else {
            String::new()
        };
        let check_tag = tag.as_ref().map_or_else(String::new, |tag| format!(
            "if {local}observed_tag != ({tag}) {{ return {ERR}({base}::ModelError::mismatch({local}path, \"requested enum tag representation\")); }}"
        ));
        self.encode_impl(&format!("match self {{ {encoders} }}"))
            + &self.decode_impl(&format!(
                "let {SOME}({base}::Event::Begin {{
                    kind: {base}::Compound::{variant_event} {{
                        name: {local}variant,
                        ordinal: {local}ordinal,
                        shape: {local}shape,
                        {tag_pattern}
                    }},
                    members: {local}members,
                 }}) = {local}reader.read({local}path, {base}::ReadHint::Value(<Self as {base}::Describe>::describe().shape))?
                 else {{ return {ERR}({base}::ModelError::mismatch({local}path, \"model variant\")); }};
                 {check_tag}
                 match {local}variant.as_ref() {{
                    {decoders}
                    _ => {ERR}({base}::ModelError::mismatch(&{local}path.key(&{local}variant), \"known variant with the expected payload\")),
                 }}"
            ))
    }
}

fn unused_name(stem: &str, authored: &BTreeSet<String>) -> String {
    let mut candidate = stem.to_owned();
    while authored.contains(&candidate) {
        candidate.push_str("Generated");
    }
    candidate
}

fn brackets(params: &[String]) -> String {
    if params.is_empty() {
        String::new()
    } else {
        format!("<{}>", params.join(", "))
    }
}

fn tuple_list(values: impl Iterator<Item = String>) -> String {
    let mut out = String::from("(");
    for value in values {
        out.push_str(&value);
        out.push(',');
    }
    out.push(')');
    out
}

fn field_list(fields: &Fields) -> &[Field] {
    match fields {
        Fields::Tuple(fields) | Fields::Record(fields) => fields,
        Fields::Unit => &[],
    }
}

fn field_name(field: &Field) -> &str {
    parse::canonical(field.name.as_deref().unwrap_or_default(), &field.attributes)
}

fn takes_default(attrs: &Attributes) -> bool {
    matches!(attrs.default, Some(DefaultValue::Trait))
        || (attrs.skip.is_some() && attrs.default.is_none())
}

fn default_fn(attrs: &Attributes) -> Option<String> {
    match &attrs.default {
        Some(DefaultValue::Function(path)) => Some(path.clone()),
        Some(DefaultValue::Trait) => Some("::core::default::Default::default".to_owned()),
        None => None,
    }
}

fn token_words(source: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    // Field types come from compiler tokens accepted by the declaration parser.
    parse::collect_identifiers(
        source.parse().expect("valid Model field tokens"),
        &mut names,
    );
    names
}

fn refers_to_model(source: &str, model: &str) -> bool {
    let model = model.trim_start_matches("r#");
    let mut pending: Vec<_> = source.parse::<TokenStream>().into_iter().collect();
    while let Some(group) = pending.pop() {
        let mut colon_count = 0;
        let mut lifetime = false;
        let mut current_module = false;
        for token in group {
            match token {
                TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    if !lifetime
                        && (colon_count < 2 || current_module)
                        && (name == "Self" || name.trim_start_matches("r#") == model)
                    {
                        return true;
                    }
                    current_module = !lifetime && colon_count < 2 && name == "self";
                    colon_count = 0;
                    lifetime = false;
                    continue;
                }
                TokenTree::Group(group) => pending.push(group.stream()),
                TokenTree::Punct(punct) if punct.as_char() == ':' => {
                    colon_count += 1;
                    continue;
                }
                TokenTree::Punct(punct) if punct.as_char() == '\'' => {
                    lifetime = true;
                    colon_count = 0;
                    continue;
                }
                _ => {}
            }
            colon_count = 0;
            lifetime = false;
            current_module = false;
        }
    }
    false
}

fn original_self(source: &str, target: &str) -> String {
    // Both inputs are sequences of original compiler tokens or fragments
    // assembled from those tokens. Their lexical form was already checked.
    let source = source
        .parse::<TokenStream>()
        .expect("valid model helper tokens");
    let target = target
        .parse::<TokenStream>()
        .expect("valid model type tokens");
    replace_self(source, &target).to_string()
}

fn replace_self(source: TokenStream, target: &TokenStream) -> TokenStream {
    let mut out = TokenStream::new();
    let mut lifetime = false;
    for token in source {
        let apostrophe = matches!(&token, TokenTree::Punct(punct) if punct.as_char() == '\'');
        match token {
            TokenTree::Ident(ident) if !lifetime && ident.to_string() == "Self" => {
                out.extend(target.clone());
            }
            TokenTree::Group(group) => {
                let mut new = Group::new(group.delimiter(), replace_self(group.stream(), target));
                new.set_span(group.span());
                out.extend([TokenTree::Group(new)]);
            }
            other => out.extend([other]),
        }
        lifetime = apostrophe;
    }
    out
}

fn field_operation(field: &Field, trait_path: &str, operation: &str) -> String {
    field.attributes.with.as_ref().map_or_else(
        || format!("<{} as {trait_path}>::{operation}", field.ty),
        |module| format!("{module}::{operation}"),
    )
}

fn encode_field(base: &str, local: &str, field: &Field, value: &str, at: &str) -> String {
    let encode = field_operation(field, &format!("{base}::Encode"), "encode");
    format!("{encode}({value}, {at}, {local}writer)?;")
}

fn count(fields: &[Field]) -> usize {
    fields
        .iter()
        .filter(|field| field.attributes.skip.is_none())
        .count()
}

fn count_hint(fields: &[Field]) -> String {
    if has_flatten(fields) {
        NONE.to_owned()
    } else {
        format!("{SOME}({})", count(fields))
    }
}

fn has_flatten(fields: &[Field]) -> bool {
    fields
        .iter()
        .any(|field| field.attributes.flatten.is_some())
}

fn name_patterns(primary: &str, attrs: &Attributes) -> String {
    std::iter::once(primary)
        .chain(attrs.aliases.iter().map(|alias| alias.text.as_str()))
        .map(|name| format!("{name:?}"))
        .collect::<Vec<_>>()
        .join(" | ")
}

fn names(base: &str, local: &str, fields: &[Field]) -> (String, String) {
    let mut arms = String::new();
    let mut children = String::new();
    let mut visits = String::new();
    for field in fields {
        if field.attributes.skip.is_some() {
            continue;
        }
        let ty = &field.ty;
        if field.attributes.flatten.is_some() {
            append(
                &mut children,
                format_args!(".combine(<{ty} as {base}::RecordNames>::claim({local}name))"),
            );
            append(
                &mut visits,
                format_args!("<{ty} as {base}::RecordNames>::visit_names({local}visit)?;"),
            );
        } else {
            let primary = field_name(field);
            let patterns = name_patterns(primary, &field.attributes);
            append(
                &mut arms,
                format_args!("{patterns} => {base}::FieldClaim::One,"),
            );
            for name in std::iter::once(primary).chain(
                field
                    .attributes
                    .aliases
                    .iter()
                    .map(|alias| alias.text.as_str()),
            ) {
                append(&mut visits, format_args!("{local}visit({name:?})?;"));
            }
        }
    }
    let claim = format!("(match {local}name {{ {arms} _ => {base}::FieldClaim::None }}){children}");
    (claim, visits)
}

fn tuple_write(
    base: &str,
    local: &str,
    fields: &[Field],
    access: impl Fn(usize) -> String,
) -> String {
    fields
        .iter()
        .enumerate()
        .filter(|(_, field)| field.attributes.skip.is_none())
        .enumerate()
        .map(|(position, (index, field))| {
            encode_field(
                base,
                local,
                field,
                &access(index),
                &format!("&{local}path.index({position})"),
            )
        })
        .collect()
}

fn record_write(
    base: &str,
    local: &str,
    fields: &[Field],
    access: impl Fn(&Field, usize) -> String,
) -> String {
    fields.iter().enumerate().filter(|(_, field)| field.attributes.skip.is_none())
        .map(|(index, field)| {
            let value = access(field, index);
            if field.attributes.flatten.is_some() {
                let ty = &field.ty;
                format!("<{ty} as {base}::EncodeRecord>::encode_fields({value}, {local}path, {local}writer)?;")
            } else {
                let name = field_name(field);
                let encode = encode_field(base, local, field, &value, &format!("&{local}at"));
                format!(
                    "let {local}at = {local}path.field({name:?});
                     {local}writer.write(&{local}at, {base}::Event::Field(::std::borrow::Cow::Borrowed({name:?})))?;
                     {encode}"
                )
            }
        }).collect()
}

fn record_shape(base: &str, fields: &[Field]) -> (&'static str, String) {
    let mapped = fields.iter().any(|field| {
        field.attributes.skip.is_none()
            && (field.attributes.flatten.is_some()
                || field.attributes.default.is_some()
                || !field.attributes.aliases.is_empty())
    });
    let mut desc = String::new();
    for field in fields
        .iter()
        .filter(|field| field.attributes.skip.is_none())
    {
        let describe = field_operation(field, &format!("{base}::Describe"), "describe");
        if field.attributes.flatten.is_some() {
            append(
                &mut desc,
                format_args!("{base}::RecordMember::Flatten({describe}),"),
            );
            continue;
        }
        let name = field_name(field);
        let item = format!("{base}::FieldDescription {{ name: {name:?}, value: {describe} }}");
        if mapped {
            let aliases = field
                .attributes
                .aliases
                .iter()
                .map(|alias| format!("{:?}", alias.text))
                .collect::<Vec<_>>()
                .join(", ");
            let required = field.attributes.default.is_none();
            append(
                &mut desc,
                format_args!(
                    "{base}::RecordMember::Field {{ description: {item}, aliases: &[{aliases}], required: {required} }},"
                ),
            );
        } else {
            append(&mut desc, format_args!("{item},"));
        }
    }
    (
        if mapped { "MappedRecord" } else { "Record" },
        format!("&[{desc}]"),
    )
}

fn positional_shape(base: &str, fields: &[Field]) -> (&'static str, String) {
    let active = || {
        fields
            .iter()
            .filter(|field| field.attributes.skip.is_none())
    };
    let mapped = active().any(|field| field.attributes.default.is_some());
    let mut out = String::new();
    for field in active() {
        let value = field_operation(field, &format!("{base}::Describe"), "describe");
        if mapped {
            let required = field.attributes.default.is_none();
            append(
                &mut out,
                format_args!(
                    "{base}::PositionDescription {{ value: {value}, required: {required} }}"
                ),
            );
        } else {
            out.push_str(&value);
        }
        if fields.len() != 1 {
            out.push(',');
        }
    }
    match (fields.len() == 1, mapped) {
        (true, true) => ("MappedNewtype", out),
        (true, false) => ("Newtype", out),
        (false, true) => ("MappedTuple", format!("&[{out}]")),
        (false, false) => ("Tuple", format!("&[{out}]")),
    }
}

fn struct_shape(base: &str, fields: &Fields) -> String {
    match fields {
        Fields::Unit => format!("{base}::Shape::Unit"),
        Fields::Tuple(fields) => {
            let (shape, members) = positional_shape(base, fields);
            format!("{base}::Shape::{shape}({members})")
        }
        Fields::Record(fields) => {
            let (shape, members) = record_shape(base, fields);
            format!("{base}::Shape::{shape}({members})")
        }
    }
}

fn variant_shape(fields: &Fields) -> &'static str {
    match fields {
        Fields::Unit => "Unit",
        Fields::Tuple(fields) if fields.len() == 1 => "Newtype",
        Fields::Tuple(_) => "Tuple",
        Fields::Record(_) => "Record",
    }
}

fn tag_style(base: &str, attrs: &Attributes) -> Option<String> {
    if attrs.untagged.is_some() {
        return Some(format!("{base}::EnumTag::Untagged"));
    }
    let tag = &attrs.tag.as_ref()?.text;
    Some(attrs.content.as_ref().map_or_else(
        || format!("{base}::EnumTag::Internal {{ tag: {tag:?} }}"),
        |content| {
            format!(
                "{base}::EnumTag::Adjacent {{ tag: {tag:?}, content: {:?} }}",
                content.text
            )
        },
    ))
}

fn enum_shape(base: &str, variants: &[Variant], attrs: &Attributes) -> String {
    let mut alternatives = String::new();
    let mut aliases = String::new();
    for (ordinal, variant) in variants.iter().enumerate() {
        let name = parse::canonical(&variant.name, &variant.attributes);
        let payload = match &variant.fields {
            Fields::Unit => format!("{base}::VariantPayload::Unit"),
            Fields::Tuple(fields) => {
                let (shape, members) = positional_shape(base, fields);
                format!("{base}::VariantPayload::{shape}({members})")
            }
            Fields::Record(fields) => {
                let (shape, members) = record_shape(base, fields);
                format!("{base}::VariantPayload::{shape}({members})")
            }
        };
        append(
            &mut alternatives,
            format_args!("{base}::VariantDescription {{ name: {name:?}, payload: {payload} }},"),
        );
        for alias in &variant.attributes.aliases {
            append(
                &mut aliases,
                format_args!(
                    "{base}::VariantAlias {{ name: {:?}, ordinal: {ordinal} }},",
                    alias.text
                ),
            );
        }
    }
    match (tag_style(base, attrs), aliases.is_empty()) {
        (None, true) => format!("{base}::Shape::Enum(&[{alternatives}])"),
        (tag, _) => {
            let tag = tag.unwrap_or_else(|| format!("{base}::EnumTag::External"));
            format!(
                "{base}::Shape::TaggedEnum {{ variants: &[{alternatives}], aliases: &[{aliases}], tag: {tag} }}"
            )
        }
    }
}

fn variant_record_names(
    base: &str,
    local: &str,
    fields: &[Field],
    attributes: &Attributes,
) -> String {
    if !has_flatten(fields) {
        return String::new();
    }
    let reserved = match (&attributes.tag, &attributes.content) {
        (Some(tag), None) => format!("{SOME}({:?})", tag.text),
        _ => NONE.to_owned(),
    };
    let (claim, visit) = names(base, local, fields);
    format!(
        "let mut {local}check = |{local}name: &'static str| {{
            {base}::check_record_name({local}path, {local}name, {reserved}, {claim})
         }};
         let {local}visit: &mut dyn FnMut(&'static str) -> ::core::result::Result<(), {base}::ModelError> = &mut {local}check;
         {visit}"
    )
}
