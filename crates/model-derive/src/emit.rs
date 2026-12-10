// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::BTreeSet;
use std::fmt::{self, Write};

use proc_macro::{Group, Span, TokenStream, TokenTree};

use crate::Diagnostic;
use crate::parse::{self, Attributes, Body, DefaultValue, Field, Fields, Item, Variant};

const BASE: &str = "__purrdf_model";
const PATH: &str = "__model_path";
const READ: &str = "__model_reader";
const WRITE: &str = "__model_writer";
const NAME: &str = "__model_name";
const VALUES: &str = "__model_values";

pub(crate) fn generate(item: &Item) -> Result<TokenStream, Diagnostic> {
    let code = Emitter::new(item).generate();
    code.parse().map_err(|_| {
        Diagnostic::new(
            Span::call_site(),
            "Model could not generate a mapping for this Rust declaration",
        )
    })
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
}

struct Emitter<'a> {
    item: &'a Item,
    de: String,
    target: String,
}

impl<'a> Emitter<'a> {
    fn new(item: &'a Item) -> Self {
        let mut de = String::from("'__purrdf_de");
        while item.generics.lifetime_names.contains(&de) {
            de.push('_');
        }
        let target = format!("{}{}", item.name, brackets(&item.generics.arguments));
        Self { item, de, target }
    }

    fn generate(&self) -> String {
        let alias = self
            .item
            .attributes
            .crate_path
            .as_deref()
            .unwrap_or("::purrdf_model");
        let mut out = format!(
            "const _: () = {{
                use {alias} as {BASE};
                use ::core::option::Option::{{None, Some}};
                use ::core::result::Result::{{Err, Ok}};"
        );
        let shape = match &self.item.body {
            Body::Struct(fields) => struct_shape(fields),
            Body::Enum(variants) => enum_shape(variants, &self.item.attributes),
        };
        let name = parse::canonical(&self.item.name, &self.item.attributes);
        let describe = format!(
            "fn describe() -> {BASE}::Description {{
                {BASE}::Description {{ name: Some({name:?}), shape: {shape} }}
            }}"
        );
        out.push_str(&self.implementation("Describe", Mode::Describe, &describe));
        match &self.item.body {
            Body::Struct(Fields::Record(fields)) => out.push_str(&self.record(fields)),
            Body::Struct(fields) => out.push_str(&self.positional_struct(fields)),
            Body::Enum(variants) => out.push_str(&self.enumeration(variants)),
        }
        out.push_str("};");
        out
    }

    fn all_fields(&self) -> Vec<&Field> {
        match &self.item.body {
            Body::Struct(fields) => field_list(fields).iter().collect(),
            Body::Enum(variants) => variants
                .iter()
                .flat_map(|variant| field_list(&variant.fields))
                .collect(),
        }
    }

    fn signature(&self, mode: Mode) -> (String, String) {
        let generics = &self.item.generics;
        let mut params = generics.declarations.clone();
        let mut bounds = BTreeSet::new();
        if matches!(mode, Mode::Decode) {
            params.insert(0, self.de.clone());
        }
        for field in self.all_fields() {
            if matches!(mode, Mode::Decode) && takes_default(&field.attributes) {
                bounds.insert(format!("{}: ::core::default::Default", field.ty));
            }
            if field.attributes.skip.is_some() {
                continue;
            }
            let words = token_words(&field.ty);
            let uses_generic = generics
                .arguments
                .iter()
                .filter(|name| !name.starts_with('\''))
                .any(|name| words.contains(name.trim_start_matches("r#")));
            if matches!(mode, Mode::Decode) && (!uses_generic || field.attributes.with.is_some()) {
                // Concrete borrowed mappings resolve through their native
                // impls. Adding explicit Decode predicates for two borrows
                // of the same type at different lifetimes is ambiguous.
                for lifetime in &generics.lifetime_names {
                    if words.contains(lifetime.trim_start_matches('\'')) {
                        bounds.insert(format!("{}: {lifetime}", self.de));
                    }
                }
            }
            if field.attributes.with.is_some() {
                continue;
            }
            if field.attributes.flatten.is_some() {
                let trait_ = match mode {
                    Mode::Encode => format!("{BASE}::EncodeRecord"),
                    Mode::Decode => format!("{BASE}::DecodeRecord<{}> + {BASE}::Describe", self.de),
                    Mode::Describe => format!("{BASE}::Describe"),
                    Mode::Names => format!("{BASE}::RecordNames"),
                };
                bounds.insert(format!("{}: {trait_}", field.ty));
                continue;
            }
            let recursive = words.contains("Self")
                || words.contains(self.item.name.strip_prefix("r#").unwrap_or(&self.item.name));
            if uses_generic && !recursive {
                let trait_ = match mode {
                    Mode::Encode => format!("{BASE}::Encode"),
                    Mode::Decode => format!("{BASE}::Decode<{}> + {BASE}::Describe", self.de),
                    Mode::Describe => format!("{BASE}::Describe"),
                    Mode::Names => continue,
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
        let (params, predicates) = self.signature(mode);
        format!(
            "impl{params} {BASE}::{trait_} for {} {predicates} {{ {body} }}",
            self.target
        )
    }

    fn encode_impl(&self, body: &str) -> String {
        self.implementation(
            "Encode",
            Mode::Encode,
            &format!(
            "fn encode(&self, {PATH}: &{BASE}::ModelPath<'_>, {WRITE}: &mut dyn {BASE}::ValueWriter)
             -> ::core::result::Result<(), {BASE}::ModelError> {{
                {body}
             }}"
        ),
        )
    }

    fn decode_impl(&self, body: &str) -> String {
        let de = &self.de;
        self.implementation(
            &format!("Decode<{de}>"),
            Mode::Decode,
            &format!(
            "fn decode({PATH}: &{BASE}::ModelPath<'_>, {READ}: &mut dyn {BASE}::ValueReader<{de}>)
             -> ::core::result::Result<Self, {BASE}::ModelError> {{
                {body}
             }}"
        ),
        )
    }

    fn positional_struct(&self, fields: &Fields) -> String {
        let (encode, decode) = match fields {
            Fields::Unit => (
                format!("{WRITE}.write({PATH}, {BASE}::Event::Scalar({BASE}::Scalar::Unit))"),
                format!(
                    "match {READ}.read({PATH}, {BASE}::ReadHint::Value({BASE}::Shape::Unit))? {{
                        Some({BASE}::Event::Scalar({BASE}::Scalar::Unit)) => Ok(Self),
                        _ => Err({BASE}::ModelError::mismatch({PATH}, \"unit model\")),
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
                let member_code = tuple_write(fields, |index| format!("&self.{index}"));
                let read = self.tuple_read(fields, "Self");
                (
                    format!(
                        "{WRITE}.write({PATH}, {BASE}::Event::Begin {{ kind: {BASE}::Compound::{kind}, members: Some({count}) }})?;
                         {member_code}
                         {WRITE}.write({PATH}, {BASE}::Event::End)"
                    ),
                    format!(
                        "let Some({BASE}::Event::Begin {{ kind: {BASE}::Compound::{kind}, members: __model_members }}) =
                            {READ}.read({PATH}, {BASE}::ReadHint::Value(<Self as {BASE}::Describe>::describe().shape))?
                         else {{ return Err({BASE}::ModelError::mismatch({PATH}, \"positional model\")); }};
                         {read}"
                    ),
                )
            }
            Fields::Record(_) => unreachable!("record generation uses field dispatch"),
        };
        self.encode_impl(&encode) + &self.decode_impl(&decode)
    }

    fn record(&self, fields: &[Field]) -> String {
        let (claim, visits) = names(fields);
        let names = self.implementation("RecordNames", Mode::Names, &format!(
            "fn claim({NAME}: &str) -> {BASE}::FieldClaim {{ {claim} }}
             fn visit_names(__model_visit: &mut dyn FnMut(&'static str) ->
                ::core::result::Result<(), {BASE}::ModelError>) -> ::core::result::Result<(), {BASE}::ModelError>
             {{ {visits} Ok(()) }}"
        ));
        let encode_fields = record_write(fields, |field, _| {
            format!("&self.{}", field.name.as_deref().unwrap_or_default())
        });
        let encode_record = self.implementation("EncodeRecord", Mode::Encode, &format!(
            "fn encode_fields(&self, {PATH}: &{BASE}::ModelPath<'_>, {WRITE}: &mut dyn {BASE}::ValueWriter)
             -> ::core::result::Result<(), {BASE}::ModelError> {{
                let _ = ({PATH}, &mut *{WRITE});
                {encode_fields}
                Ok(())
             }}"
        ));
        let flattened = has_flatten(fields);
        let count = count_hint(fields);
        let check = if flattened {
            format!("{BASE}::check_record_names::<Self>({PATH}, None)?;")
        } else {
            String::new()
        };
        let encode = self.encode_impl(&format!(
            "{check}
             {WRITE}.write({PATH}, {BASE}::Event::Begin {{ kind: {BASE}::Compound::Record, members: {count} }})?;
             <Self as {BASE}::EncodeRecord>::encode_fields(self, {PATH}, {WRITE})?;
             {WRITE}.write({PATH}, {BASE}::Event::End)"
        ));
        let (params, predicates) = self.signature(Mode::Decode);
        let params = original_self(&params, &self.target);
        let predicates = original_self(&predicates, &self.target);
        let de = &self.de;
        let mut state_name = String::from("PurrdfRecordState");
        while self.item.name.strip_prefix("r#").unwrap_or(&self.item.name) == state_name
            || self
                .item
                .generics
                .arguments
                .iter()
                .any(|name| name.trim_start_matches("r#") == state_name)
        {
            state_name.push_str("State");
        }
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
             fn decode_field(__model_state: &mut Self::Fields, {NAME}: &str, {PATH}: &{BASE}::ModelPath<'_>,
                {READ}: &mut dyn {BASE}::ValueReader<{de}>) -> ::core::result::Result<(), {BASE}::ModelError> {{
                let {VALUES} = &mut __model_state.slots;
                if <Self as {BASE}::RecordNames>::claim({NAME}) != {BASE}::FieldClaim::One {{
                    return Err({BASE}::ModelError::mismatch(&{PATH}.key({NAME}), \"unique known model field\"));
                }}
                {dispatch}
             }}
             fn finish_fields(__model_state: Self::Fields, {PATH}: &{BASE}::ModelPath<'_>)
                -> ::core::result::Result<Self, {BASE}::ModelError> {{
                let {VALUES} = __model_state.slots;
                let _ = (&{VALUES}, {PATH});
                {finish}
             }}"
        ));
        let decode = self.decode_impl(&format!(
            "{BASE}::decode_record({PATH}, {READ}, <Self as {BASE}::Describe>::describe().shape, {flattened})"
        ));
        names + &encode_record + &encode + &state + &decode_record + &decode
    }

    fn record_state_types(&self, fields: &[Field]) -> String {
        let de = &self.de;
        tuple_list(fields.iter().map(|field| {
            let ty = &field.ty;
            if field.attributes.skip.is_some() {
                "()".to_owned()
            } else if field.attributes.flatten.is_some() {
                format!("<{ty} as {BASE}::DecodeRecord<{de}>>::Fields")
            } else {
                format!("::core::option::Option<{ty}>")
            }
        }))
    }

    fn record_start(&self, fields: &[Field]) -> String {
        let de = &self.de;
        tuple_list(fields.iter().map(|field| {
            let ty = &field.ty;
            if field.attributes.skip.is_some() {
                "()".to_owned()
            } else if field.attributes.flatten.is_some() {
                format!("<{ty} as {BASE}::DecodeRecord<{de}>>::start_fields()")
            } else {
                "None".to_owned()
            }
        }))
    }

    fn record_dispatch(&self, fields: &[Field]) -> String {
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
                    "if <{ty} as {BASE}::RecordNames>::claim({NAME}) == {BASE}::FieldClaim::One {{
                        return <{ty} as {BASE}::DecodeRecord<{de}>>::decode_field(&mut {VALUES}.{index}, {NAME}, {PATH}, {READ});
                     }}"
                ));
            } else {
                let primary = field_name(field);
                let patterns = name_patterns(primary, &field.attributes);
                let decode = decode_fn(field, de);
                append(
                    &mut direct,
                    format_args!(
                        "{patterns} => return {BASE}::read_field(&mut {VALUES}.{index}, &{PATH}.field({primary:?}), {READ}, {decode}),"
                    ),
                );
            }
        }
        format!(
            "let _ = (&mut *{VALUES}, &mut *{READ});
             match {NAME} {{ {direct} _ => {{}} }}
             {flat}
             Err({BASE}::ModelError::mismatch(&{PATH}.key({NAME}), \"known model field\"))"
        )
    }

    fn record_finish(&self, fields: &[Field], constructor: &str) -> String {
        let de = &self.de;
        let mut values = String::new();
        for (index, field) in fields.iter().enumerate() {
            let name = field.name.as_deref().unwrap_or_default();
            let primary = field_name(field);
            let ty = &field.ty;
            let slot = format!("{VALUES}.{index}");
            let expr = if field.attributes.skip.is_some() {
                default_fn(&field.attributes).map_or_else(
                    || "::core::default::Default::default()".to_owned(),
                    |f| format!("{f}()"),
                )
            } else if field.attributes.flatten.is_some() {
                format!("<{ty} as {BASE}::DecodeRecord<{de}>>::finish_fields({slot}, {PATH})?")
            } else {
                default_fn(&field.attributes).map_or_else(
                    || format!("{slot}.ok_or_else(|| {BASE}::ModelError::mismatch(&{PATH}.field({primary:?}), \"required model field\"))?"),
                    |f| format!("{slot}.unwrap_or_else({f})"),
                )
            };
            append(&mut values, format_args!("{name}: {expr},"));
        }
        format!("Ok({constructor} {{ {values} }})")
    }

    fn tuple_read(&self, fields: &[Field], constructor: &str) -> String {
        let de = &self.de;
        let mut steps = String::new();
        let mut values = String::new();
        let mut position = 0;
        for (index, field) in fields.iter().enumerate() {
            let variable = format!("__model_member_{index}");
            append(&mut values, format_args!("{variable},"));
            if field.attributes.skip.is_some() {
                let default = default_fn(&field.attributes)
                    .unwrap_or_else(|| "::core::default::Default::default".to_owned());
                append(&mut steps, format_args!("let {variable} = {default}();"));
                continue;
            }
            let describe = describe_fn(field);
            let decode = decode_fn(field, de);
            let value = default_fn(&field.attributes).map_or_else(
                || format!("return Err({BASE}::ModelError::mismatch(&__model_at, \"required positional model field\"))"),
                |f| format!("{f}()"),
            );
            append(&mut steps, format_args!(
                "let __model_at = {PATH}.index({position});
                 let {variable} = match {BASE}::read_position(&mut __model_ended, &__model_at, {READ}, {describe}().shape, {decode})? {{
                    Some(value) => {{ __model_seen += 1; value }}
                    None => {{ {value} }}
                 }};"
            ));
            position += 1;
        }
        format!(
            "let mut __model_seen = 0;
             let mut __model_ended = false;
             {steps}
             if !__model_ended {{ {BASE}::read_model_end({PATH}, {READ})?; }}
             if __model_members.is_some_and(|count| count != __model_seen) {{
                 return Err({BASE}::ModelError::mismatch({PATH}, \"declared positional member count\"));
             }}
             Ok({constructor}({values}))"
        )
    }

    fn enumeration(&self, variants: &[Variant]) -> String {
        if variants.is_empty() {
            return self.encode_impl("match *self {}")
                + &self.decode_impl(&format!(
                    "Err({BASE}::ModelError::mismatch({PATH}, \"inhabited model variant\"))"
                ));
        }
        let attrs = &self.item.attributes;
        let tag = tag_style(attrs);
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
            let binder = |index| format!("__model_member_{index}");
            let (check, encode, decode) = match &variant.fields {
                Fields::Unit => (String::new(), String::new(), format!(
                    "if __model_members.is_some_and(|count| count != 0) {{
                        return Err({BASE}::ModelError::mismatch({PATH}, \"unit variant member count\"));
                     }}
                     {BASE}::read_model_end({PATH}, {READ})?;
                     Ok({constructor})"
                )),
                Fields::Tuple(fields) => {
                    let values = fields.iter().enumerate().map(|(index, field)| {
                        if field.attributes.skip.is_some() { "_, ".to_owned() } else { format!("{},", binder(index)) }
                    }).collect::<String>();
                    append(&mut pattern, format_args!("({values})"));
                    (String::new(), tuple_write(fields, binder), self.tuple_read(fields, &constructor))
                }
                Fields::Record(fields) => {
                    let mut values = String::new();
                    for (index, field) in fields.iter().enumerate().filter(|(_, field)| field.attributes.skip.is_none()) {
                        append(&mut values, format_args!("{}: {},", field.name.as_deref().unwrap_or_default(), binder(index)));
                    }
                    append(&mut pattern, format_args!("{{ {values} .. }}"));
                    let check = variant_record_names(fields, attrs);
                    let encode = record_write(fields, |_, index| binder(index));
                    let start = self.record_start(fields);
                    let dispatch = self.record_dispatch(fields);
                    let finish = self.record_finish(fields, &constructor);
                    let decode = format!(
                        "{check}
                         let mut __model_slots = {start};
                         {BASE}::read_record_fields({PATH}, {READ}, __model_members, |{NAME}, {READ}| {{
                            let {VALUES} = &mut __model_slots;
                            {dispatch}
                         }})?;
                         let {VALUES} = __model_slots;
                         let _ = (&{VALUES}, {PATH});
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
                    {WRITE}.write({PATH}, {BASE}::Event::Begin {{
                        kind: {BASE}::Compound::{variant_event} {{
                            name: ::std::borrow::Cow::Borrowed({name:?}),
                            ordinal: Some({ordinal}),
                            shape: {BASE}::VariantShape::{shape},
                            {tag_member}
                        }},
                        members: {count},
                    }})?;
                    {encode}
                    {WRITE}.write({PATH}, {BASE}::Event::End)
                 }},"
                ),
            );
            append(
                &mut decoders,
                format_args!(
                    "{cases} if __model_ordinal.is_none_or(|ordinal| ordinal == {ordinal})
                    && __model_shape == {BASE}::VariantShape::{shape} => {{
                    {decode}
                }},"
                ),
            );
        }
        let tag_pattern = if tag.is_some() {
            "tag: __model_observed_tag,"
        } else {
            ""
        };
        let check_tag = tag.as_ref().map_or_else(String::new, |tag| format!(
            "if __model_observed_tag != ({tag}) {{ return Err({BASE}::ModelError::mismatch({PATH}, \"requested enum tag representation\")); }}"
        ));
        self.encode_impl(&format!("match self {{ {encoders} }}"))
            + &self.decode_impl(&format!(
                "let Some({BASE}::Event::Begin {{
                    kind: {BASE}::Compound::{variant_event} {{
                        name: __model_variant,
                        ordinal: __model_ordinal,
                        shape: __model_shape,
                        {tag_pattern}
                    }},
                    members: __model_members,
                 }}) = {READ}.read({PATH}, {BASE}::ReadHint::Value(<Self as {BASE}::Describe>::describe().shape))?
                 else {{ return Err({BASE}::ModelError::mismatch({PATH}, \"model variant\")); }};
                 {check_tag}
                 match __model_variant.as_ref() {{
                    {decoders}
                    _ => Err({BASE}::ModelError::mismatch(&{PATH}.key(&__model_variant), \"known variant with the expected payload\")),
                 }}"
            ))
    }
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
    let mut pending: Vec<_> = source.parse::<TokenStream>().into_iter().collect();
    while let Some(group) = pending.pop() {
        for token in group {
            match token {
                TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    names.insert(name.strip_prefix("r#").unwrap_or(&name).to_owned());
                }
                TokenTree::Group(group) => pending.push(group.stream()),
                _ => {}
            }
        }
    }
    names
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

fn describe_fn(field: &Field) -> String {
    let ty = &field.ty;
    field.attributes.with.as_ref().map_or_else(
        || format!("<{ty} as {BASE}::Describe>::describe"),
        |module| format!("{module}::describe"),
    )
}

fn decode_fn(field: &Field, de: &str) -> String {
    let ty = &field.ty;
    field.attributes.with.as_ref().map_or_else(
        || format!("<{ty} as {BASE}::Decode<{de}>>::decode"),
        |module| format!("{module}::decode"),
    )
}

fn encode_field(field: &Field, value: &str, at: &str) -> String {
    let ty = &field.ty;
    let encode = field.attributes.with.as_ref().map_or_else(
        || format!("<{ty} as {BASE}::Encode>::encode"),
        |module| format!("{module}::encode"),
    );
    format!("{encode}({value}, {at}, {WRITE})?;")
}

fn count(fields: &[Field]) -> usize {
    fields
        .iter()
        .filter(|field| field.attributes.skip.is_none())
        .count()
}

fn count_hint(fields: &[Field]) -> String {
    if has_flatten(fields) {
        "None".to_owned()
    } else {
        format!("Some({})", count(fields))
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

fn names(fields: &[Field]) -> (String, String) {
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
                format_args!(".combine(<{ty} as {BASE}::RecordNames>::claim({NAME}))"),
            );
            append(
                &mut visits,
                format_args!("<{ty} as {BASE}::RecordNames>::visit_names(__model_visit)?;"),
            );
        } else {
            let primary = field_name(field);
            let patterns = name_patterns(primary, &field.attributes);
            append(
                &mut arms,
                format_args!("{patterns} => {BASE}::FieldClaim::One,"),
            );
            for name in std::iter::once(primary).chain(
                field
                    .attributes
                    .aliases
                    .iter()
                    .map(|alias| alias.text.as_str()),
            ) {
                append(&mut visits, format_args!("__model_visit({name:?})?;"));
            }
        }
    }
    let claim = format!("(match {NAME} {{ {arms} _ => {BASE}::FieldClaim::None }}){children}");
    (claim, visits)
}

fn tuple_write(fields: &[Field], access: impl Fn(usize) -> String) -> String {
    fields
        .iter()
        .enumerate()
        .filter(|(_, field)| field.attributes.skip.is_none())
        .enumerate()
        .map(|(position, (index, field))| {
            encode_field(field, &access(index), &format!("&{PATH}.index({position})"))
        })
        .collect()
}

fn record_write(fields: &[Field], access: impl Fn(&Field, usize) -> String) -> String {
    fields.iter().enumerate().filter(|(_, field)| field.attributes.skip.is_none())
        .map(|(index, field)| {
            let value = access(field, index);
            if field.attributes.flatten.is_some() {
                let ty = &field.ty;
                format!("<{ty} as {BASE}::EncodeRecord>::encode_fields({value}, {PATH}, {WRITE})?;")
            } else {
                let name = field_name(field);
                let encode = encode_field(field, &value, "&__model_at");
                format!(
                    "let __model_at = {PATH}.field({name:?});
                     {WRITE}.write(&__model_at, {BASE}::Event::Field(::std::borrow::Cow::Borrowed({name:?})))?;
                     {encode}"
                )
            }
        }).collect()
}

fn record_shape(fields: &[Field]) -> (&'static str, String) {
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
        let describe = describe_fn(field);
        if field.attributes.flatten.is_some() {
            append(
                &mut desc,
                format_args!("{BASE}::RecordMember::Flatten({describe}),"),
            );
            continue;
        }
        let name = field_name(field);
        let item = format!("{BASE}::FieldDescription {{ name: {name:?}, value: {describe} }}");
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
                    "{BASE}::RecordMember::Field {{ description: {item}, aliases: &[{aliases}], required: {required} }},"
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

fn positional_shape(fields: &[Field]) -> (&'static str, String) {
    let active = || {
        fields
            .iter()
            .filter(|field| field.attributes.skip.is_none())
    };
    let mapped = active().any(|field| field.attributes.default.is_some());
    let mut out = String::new();
    for field in active() {
        let value = describe_fn(field);
        if mapped {
            let required = field.attributes.default.is_none();
            append(
                &mut out,
                format_args!(
                    "{BASE}::PositionDescription {{ value: {value}, required: {required} }}"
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

fn struct_shape(fields: &Fields) -> String {
    match fields {
        Fields::Unit => format!("{BASE}::Shape::Unit"),
        Fields::Tuple(fields) => {
            let (shape, members) = positional_shape(fields);
            format!("{BASE}::Shape::{shape}({members})")
        }
        Fields::Record(fields) => {
            let (shape, members) = record_shape(fields);
            format!("{BASE}::Shape::{shape}({members})")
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

fn tag_style(attrs: &Attributes) -> Option<String> {
    if attrs.untagged.is_some() {
        return Some(format!("{BASE}::EnumTag::Untagged"));
    }
    let tag = &attrs.tag.as_ref()?.text;
    Some(attrs.content.as_ref().map_or_else(
        || format!("{BASE}::EnumTag::Internal {{ tag: {tag:?} }}"),
        |content| {
            format!(
                "{BASE}::EnumTag::Adjacent {{ tag: {tag:?}, content: {:?} }}",
                content.text
            )
        },
    ))
}

fn enum_shape(variants: &[Variant], attrs: &Attributes) -> String {
    let mut alternatives = String::new();
    let mut aliases = String::new();
    for (ordinal, variant) in variants.iter().enumerate() {
        let name = parse::canonical(&variant.name, &variant.attributes);
        let payload = match &variant.fields {
            Fields::Unit => format!("{BASE}::VariantPayload::Unit"),
            Fields::Tuple(fields) => {
                let (shape, members) = positional_shape(fields);
                format!("{BASE}::VariantPayload::{shape}({members})")
            }
            Fields::Record(fields) => {
                let (shape, members) = record_shape(fields);
                format!("{BASE}::VariantPayload::{shape}({members})")
            }
        };
        append(
            &mut alternatives,
            format_args!("{BASE}::VariantDescription {{ name: {name:?}, payload: {payload} }},"),
        );
        for alias in &variant.attributes.aliases {
            append(
                &mut aliases,
                format_args!(
                    "{BASE}::VariantAlias {{ name: {:?}, ordinal: {ordinal} }},",
                    alias.text
                ),
            );
        }
    }
    match (tag_style(attrs), aliases.is_empty()) {
        (None, true) => format!("{BASE}::Shape::Enum(&[{alternatives}])"),
        (tag, _) => {
            let tag = tag.unwrap_or_else(|| format!("{BASE}::EnumTag::External"));
            format!(
                "{BASE}::Shape::TaggedEnum {{ variants: &[{alternatives}], aliases: &[{aliases}], tag: {tag} }}"
            )
        }
    }
}

fn variant_record_names(fields: &[Field], attributes: &Attributes) -> String {
    if !has_flatten(fields) {
        return String::new();
    }
    let reserved = match (&attributes.tag, &attributes.content) {
        (Some(tag), None) => format!("Some({:?})", tag.text),
        _ => "None".to_owned(),
    };
    let (claim, visit) = names(fields);
    format!(
        "let mut __model_check = |{NAME}: &'static str| {{
            {BASE}::check_record_name({PATH}, {NAME}, {reserved}, {claim})
         }};
         let __model_visit: &mut dyn FnMut(&'static str) -> ::core::result::Result<(), {BASE}::ModelError> = &mut __model_check;
         {visit}"
    )
}
