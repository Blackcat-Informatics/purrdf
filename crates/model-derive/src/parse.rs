// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::BTreeSet;

use proc_macro::{Delimiter, Group, Spacing, Span, TokenStream, TokenTree};
use purrdf_hash::hex::nibble;

use crate::Diagnostic;

type Result<T> = std::result::Result<T, Diagnostic>;

pub(crate) struct Item {
    pub(crate) name: String,
    pub(crate) attributes: Attributes,
    pub(crate) generics: Generics,
    pub(crate) body: Body,
    pub(crate) identifiers: BTreeSet<String>,
}

pub(crate) enum Body {
    Struct(Fields),
    Enum(Vec<Variant>),
}

#[derive(Default)]
pub(crate) struct Generics {
    pub(crate) declarations: Vec<String>,
    pub(crate) arguments: Vec<String>,
    pub(crate) lifetime_names: Vec<String>,
    pub(crate) predicates: String,
}

pub(crate) struct Variant {
    pub(crate) name: String,
    pub(crate) attributes: Attributes,
    pub(crate) fields: Fields,
}

pub(crate) enum Fields {
    Unit,
    Tuple(Vec<Field>),
    Record(Vec<Field>),
}

pub(crate) struct Field {
    pub(crate) name: Option<String>,
    pub(crate) ty: String,
    pub(crate) attributes: Attributes,
}

#[derive(Default)]
pub(crate) struct Attributes {
    pub(crate) crate_path: Option<String>,
    pub(crate) resource: Option<String>,
    pub(crate) rename: Option<Name>,
    pub(crate) aliases: Vec<Name>,
    pub(crate) default: Option<DefaultValue>,
    pub(crate) flatten: Option<Span>,
    pub(crate) skip: Option<Span>,
    pub(crate) tag: Option<Name>,
    pub(crate) content: Option<Name>,
    pub(crate) untagged: Option<Span>,
    pub(crate) with: Option<String>,
}

pub(crate) struct Name {
    pub(crate) text: String,
    span: Span,
}

pub(crate) enum DefaultValue {
    Trait,
    Function(String),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Context {
    Struct,
    Enum,
    Variant,
    NamedField,
    TupleField,
}

struct Attribute {
    key: String,
    span: Span,
    value: Option<Vec<TokenTree>>,
}

pub(crate) fn parse(input: TokenStream) -> Result<Item> {
    let mut identifiers = BTreeSet::new();
    collect_identifiers(input.clone(), &mut identifiers);
    let tokens: Vec<_> = input.into_iter().collect();
    let (attrs, offset) = take_attributes(&tokens)?;
    let tokens = visibility(&tokens[offset..]);
    let [keyword, name, tail @ ..] = tokens else {
        return Err(Diagnostic::new(
            Span::call_site(),
            "Model requires a struct or enum declaration",
        ));
    };
    let context = match word(Some(keyword)).as_deref() {
        Some("struct") => Context::Struct,
        Some("enum") => Context::Enum,
        _ => {
            return Err(Diagnostic::new(
                keyword.span(),
                "Model supports structs and enums",
            ));
        }
    };
    let name = identifier(name)?;
    let attributes = attributes(&attrs, context)?;
    collect_path_identifiers(&attributes, &mut identifiers);
    let (mut generics, tail) = generics(tail)?;
    let body = match context {
        Context::Enum => {
            let (before, group) = final_body(tail, Delimiter::Brace)?;
            generics.predicates = where_clause(before)?;
            let variants = variants(group)?;
            if attributes.tag.is_some() && attributes.content.is_none() {
                for variant in &variants {
                    match &variant.fields {
                        Fields::Tuple(_) => {
                            return Err(Diagnostic::new(
                                attributes
                                    .tag
                                    .as_ref()
                                    .map_or_else(|| keyword.span(), |tag| tag.span),
                                "internally tagged enums require unit or record variants",
                            ));
                        }
                        Fields::Record(fields) => {
                            if let Some(tag) = &attributes.tag {
                                check_direct_tag(fields, tag)?;
                            }
                        }
                        Fields::Unit => {}
                    }
                }
            }
            Body::Enum(variants)
        }
        Context::Struct => {
            let fields = match tail {
                [TokenTree::Group(group), after @ ..]
                    if group.delimiter() == Delimiter::Parenthesis =>
                {
                    generics.predicates = where_clause(semicolon(after)?)?;
                    fields(group, Context::TupleField)?
                }
                _ if punct(tail.last(), ';') => {
                    generics.predicates = where_clause(semicolon(tail)?)?;
                    Fields::Unit
                }
                _ => {
                    let (before, group) = final_body(tail, Delimiter::Brace)?;
                    generics.predicates = where_clause(before)?;
                    fields(group, Context::NamedField)?
                }
            };
            Body::Struct(fields)
        }
        _ => return Err(Diagnostic::new(keyword.span(), "invalid Model declaration")),
    };
    if attributes.resource.is_some() && !matches!(body, Body::Struct(Fields::Record(_))) {
        return Err(Diagnostic::new(
            keyword.span(),
            "a resource mapping requires a named record",
        ));
    }
    match &body {
        Body::Struct(fields) => collect_field_path_identifiers(fields, &mut identifiers),
        Body::Enum(variants) => {
            for variant in variants {
                collect_field_path_identifiers(&variant.fields, &mut identifiers);
            }
        }
    }
    Ok(Item {
        name,
        attributes,
        generics,
        body,
        identifiers,
    })
}

fn collect_field_path_identifiers(fields: &Fields, names: &mut BTreeSet<String>) {
    if let Fields::Tuple(fields) | Fields::Record(fields) = fields {
        for field in fields {
            collect_path_identifiers(&field.attributes, names);
        }
    }
}

fn collect_path_identifiers(attrs: &Attributes, names: &mut BTreeSet<String>) {
    let default = match &attrs.default {
        Some(DefaultValue::Function(path)) => Some(path),
        _ => None,
    };
    for path in [&attrs.crate_path, &attrs.with, &attrs.resource]
        .into_iter()
        .filter_map(Option::as_ref)
        .chain(default)
    {
        // String-valued paths are checked by the attribute parser.
        collect_identifiers(path.parse().expect("validated Model path"), names);
    }
}

pub(crate) fn collect_identifiers(input: TokenStream, names: &mut BTreeSet<String>) {
    let mut pending = vec![input];
    while let Some(stream) = pending.pop() {
        for token in stream {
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
}

fn final_body(tokens: &[TokenTree], delimiter: Delimiter) -> Result<(&[TokenTree], &Group)> {
    match tokens.split_last() {
        Some((TokenTree::Group(group), before)) if group.delimiter() == delimiter => {
            Ok((before, group))
        }
        _ => Err(Diagnostic::new(
            location(tokens),
            "expected the Model declaration body",
        )),
    }
}

fn semicolon(tokens: &[TokenTree]) -> Result<&[TokenTree]> {
    if punct(tokens.last(), ';') {
        Ok(&tokens[..tokens.len() - 1])
    } else {
        Err(Diagnostic::new(
            location(tokens),
            "expected a semicolon after the Model declaration",
        ))
    }
}

fn where_clause(tokens: &[TokenTree]) -> Result<String> {
    if tokens.is_empty() {
        return Ok(String::new());
    }
    if word(tokens.first()).as_deref() != Some("where") {
        return Err(Diagnostic::new(
            location(tokens),
            "expected a Model where clause",
        ));
    }
    let mut body = &tokens[1..];
    if punct(body.last(), ',') {
        body = &body[..body.len() - 1];
    }
    Ok(spell(body))
}

fn generics(tokens: &[TokenTree]) -> Result<(Generics, &[TokenTree])> {
    let mut generics = Generics::default();
    if !punct(tokens.first(), '<') {
        return Ok((generics, tokens));
    }
    let depth = |index| angle(tokens, index);
    let mut level = 0_i32;
    let mut end = None;
    for i in 0..tokens.len() {
        level += depth(i);
        if level == 0 {
            end = Some(i);
            break;
        }
    }
    let end = end.ok_or_else(|| {
        Diagnostic::new(location(tokens), "unterminated Model generic parameters")
    })?;
    for param in separated(&tokens[1..end]) {
        let no_default = prefix_before(param, '=');
        let (_, offset) = take_attributes(no_default)?;
        let parameter = &no_default[offset..];
        let name = match parameter {
            [apostrophe, name, ..] if punct(Some(apostrophe), '\'') => {
                let name = format!("'{}", identifier(name)?);
                generics.lifetime_names.push(name.clone());
                name
            }
            [keyword, name, ..] if word(Some(keyword)).as_deref() == Some("const") => {
                identifier(name)?
            }
            [name, ..] => identifier(name)?,
            [] => {
                return Err(Diagnostic::new(
                    location(param),
                    "expected a generic parameter",
                ));
            }
        };
        generics.declarations.push(spell(no_default));
        generics.arguments.push(name);
    }
    Ok((generics, &tokens[end + 1..]))
}

fn fields(group: &Group, context: Context) -> Result<Fields> {
    let tokens: Vec<_> = group.stream().into_iter().collect();
    let mut fields = Vec::new();
    for segment in split(&tokens, false) {
        let (attrs, offset) = take_attributes(segment)?;
        let attrs = attributes(&attrs, context)?;
        let clean = visibility(&segment[offset..]);
        let (name, ty) = if context == Context::NamedField {
            match clean {
                [name, colon, ty @ ..] if punct(Some(colon), ':') => {
                    (Some(identifier(name)?), spell(ty))
                }
                _ => {
                    return Err(Diagnostic::new(
                        location(clean),
                        "expected a named Model field",
                    ));
                }
            }
        } else {
            (None, spell(clean))
        };
        if ty.is_empty() {
            return Err(Diagnostic::new(
                location(clean),
                "expected a Model field type",
            ));
        }
        fields.push(Field {
            name,
            ty,
            attributes: attrs,
        });
    }
    if context == Context::NamedField {
        check_names(fields.iter().filter_map(|field| {
            if field.attributes.skip.is_some() || field.attributes.flatten.is_some() {
                None
            } else {
                field
                    .name
                    .as_ref()
                    .map(|name| (name.as_str(), &field.attributes))
            }
        }))?;
        Ok(Fields::Record(fields))
    } else {
        if let [only] = fields.as_slice()
            && let Some(span) = only.attributes.skip
        {
            return Err(Diagnostic::new(
                span,
                "a newtype cannot skip its only payload",
            ));
        }
        Ok(Fields::Tuple(fields))
    }
}

fn variants(group: &Group) -> Result<Vec<Variant>> {
    let tokens: Vec<_> = group.stream().into_iter().collect();
    let mut variants = Vec::new();
    for segment in split(&tokens, true) {
        let (attrs, offset) = take_attributes(segment)?;
        let clean = &segment[offset..];
        let Some((name, tail)) = clean.split_first() else {
            return Err(Diagnostic::new(
                location(clean),
                "expected a Model enum variant",
            ));
        };
        let name = identifier(name)?;
        let fields = match tail.first() {
            Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Brace => {
                fields(group, Context::NamedField)?
            }
            Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis => {
                fields(group, Context::TupleField)?
            }
            _ => Fields::Unit,
        };
        variants.push(Variant {
            name,
            attributes: attributes(&attrs, Context::Variant)?,
            fields,
        });
    }
    check_names(
        variants
            .iter()
            .map(|variant| (variant.name.as_str(), &variant.attributes)),
    )?;
    Ok(variants)
}

fn check_names<'a>(entries: impl Iterator<Item = (&'a str, &'a Attributes)>) -> Result<()> {
    let mut names = BTreeSet::new();
    for (fallback, attrs) in entries {
        for (name, span) in std::iter::once((
            canonical(fallback, attrs),
            attrs
                .rename
                .as_ref()
                .map_or_else(Span::call_site, |name| name.span),
        ))
        .chain(
            attrs
                .aliases
                .iter()
                .map(|alias| (alias.text.as_str(), alias.span)),
        ) {
            if !names.insert(name) {
                return Err(Diagnostic::new(
                    span,
                    format!("duplicate Model name or alias {name:?}"),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn canonical<'a>(fallback: &'a str, attributes: &'a Attributes) -> &'a str {
    attributes.rename.as_ref().map_or_else(
        || fallback.strip_prefix("r#").unwrap_or(fallback),
        |name| name.text.as_str(),
    )
}

fn check_direct_tag(fields: &[Field], tag: &Name) -> Result<()> {
    for field in fields {
        if field.attributes.skip.is_some() || field.attributes.flatten.is_some() {
            continue;
        }
        let primary = canonical(field.name.as_deref().unwrap_or_default(), &field.attributes);
        if primary == tag.text
            || field
                .attributes
                .aliases
                .iter()
                .any(|alias| alias.text == tag.text)
        {
            return Err(Diagnostic::new(
                tag.span,
                format!("enum tag {:?} also names a payload field", tag.text),
            ));
        }
    }
    Ok(())
}

fn visibility(tokens: &[TokenTree]) -> &[TokenTree] {
    if word(tokens.first()).as_deref() != Some("pub") {
        return tokens;
    }
    match &tokens[1..] {
        [TokenTree::Group(group), rest @ ..]
            if group.delimiter() == Delimiter::Parenthesis && restricted_visibility(group) =>
        {
            rest
        }
        rest => rest,
    }
}

fn restricted_visibility(group: &Group) -> bool {
    let mut tokens = group.stream().into_iter();
    match word(tokens.next().as_ref()).as_deref() {
        Some("in") => true,
        Some("crate" | "self" | "super") => tokens.next().is_none(),
        _ => false,
    }
}

fn take_attributes(tokens: &[TokenTree]) -> Result<(Vec<Attribute>, usize)> {
    let mut index = 0;
    let mut attrs = Vec::new();
    while let [hash, TokenTree::Group(group), ..] = &tokens[index..] {
        if !punct(Some(hash), '#') || group.delimiter() != Delimiter::Bracket {
            break;
        }
        index += 2;
        let contents: Vec<_> = group.stream().into_iter().collect();
        if word(contents.first()).as_deref() != Some("model") {
            continue;
        }
        let [_, TokenTree::Group(arguments)] = contents.as_slice() else {
            return Err(Diagnostic::new(
                group.span(),
                "use #[model(...)] with mapping settings",
            ));
        };
        if arguments.delimiter() != Delimiter::Parenthesis {
            return Err(Diagnostic::new(
                arguments.span(),
                "Model mapping settings require parentheses",
            ));
        }
        let arguments: Vec<_> = arguments.stream().into_iter().collect();
        for argument in separated(&arguments) {
            let Some((key, rest)) = argument.split_first() else {
                continue;
            };
            let span = key.span();
            let key = identifier(key)?;
            let value = match rest {
                [] => None,
                [equal, value @ ..] if punct(Some(equal), '=') && !value.is_empty() => {
                    Some(value.to_vec())
                }
                _ => {
                    return Err(Diagnostic::new(
                        span,
                        format!("expected a flag or an assignment for {key:?}"),
                    ));
                }
            };
            attrs.push(Attribute { key, span, value });
        }
    }
    Ok((attrs, index))
}

fn attributes(attrs: &[Attribute], context: Context) -> Result<Attributes> {
    let mut parsed = Attributes::default();
    let mut seen = BTreeSet::new();
    for attr in attrs {
        let key = attr.key.as_str();
        if key != "alias" && !seen.insert(key) {
            return Err(Diagnostic::new(
                attr.span,
                format!("repeated Model setting {key:?}"),
            ));
        }
        match (context, key) {
            (Context::Struct, "resource") => parsed.resource = Some(path_value(attr)?),
            (Context::Struct | Context::Enum, "crate") => {
                parsed.crate_path = Some(path_value(attr)?);
            }
            (
                Context::Struct | Context::Enum | Context::Variant | Context::NamedField,
                "rename",
            ) => {
                parsed.rename = Some(name_value(attr)?);
            }
            (Context::Variant | Context::NamedField, "alias") => {
                parsed.aliases.push(name_value(attr)?);
            }
            (Context::NamedField | Context::TupleField, "default") => {
                parsed.default = Some(if attr.value.is_some() {
                    DefaultValue::Function(path_value(attr)?)
                } else {
                    DefaultValue::Trait
                });
            }
            (Context::NamedField | Context::TupleField, "skip") => parsed.skip = Some(flag(attr)?),
            (Context::NamedField, "flatten") => parsed.flatten = Some(flag(attr)?),
            (Context::NamedField | Context::TupleField, "with") => {
                parsed.with = Some(path_value(attr)?);
            }
            (Context::Enum, "tag") => parsed.tag = Some(name_value(attr)?),
            (Context::Enum, "content") => parsed.content = Some(name_value(attr)?),
            (Context::Enum, "untagged") => parsed.untagged = Some(flag(attr)?),
            _ => {
                return Err(Diagnostic::new(
                    attr.span,
                    format!("unsupported Model setting {key:?} here"),
                ));
            }
        }
    }
    if let Some(span) = parsed.flatten
        && (parsed.skip.is_some()
            || parsed.rename.is_some()
            || !parsed.aliases.is_empty()
            || parsed.with.is_some()
            || parsed.default.is_some())
    {
        return Err(Diagnostic::new(
            span,
            "flatten cannot be combined with skip, rename, alias, with or default",
        ));
    }
    if let Some(span) = parsed.skip
        && (parsed.rename.is_some() || !parsed.aliases.is_empty() || parsed.with.is_some())
    {
        return Err(Diagnostic::new(
            span,
            "skip cannot be combined with rename, alias or with",
        ));
    }
    if let Some(content) = &parsed.content {
        match &parsed.tag {
            None => {
                return Err(Diagnostic::new(
                    content.span,
                    "content requires an enum tag",
                ));
            }
            Some(tag) if tag.text == content.text => {
                return Err(Diagnostic::new(
                    content.span,
                    "the enum tag and content names must differ",
                ));
            }
            Some(_) => {}
        }
    }
    if let Some(span) = parsed.untagged
        && (parsed.tag.is_some() || parsed.content.is_some())
    {
        return Err(Diagnostic::new(
            span,
            "untagged cannot be combined with tag or content",
        ));
    }
    Ok(parsed)
}

fn flag(attr: &Attribute) -> Result<Span> {
    if attr.value.is_some() {
        Err(Diagnostic::new(
            attr.span,
            format!("{:?} is a flag, not an assignment", attr.key),
        ))
    } else {
        Ok(attr.span)
    }
}

fn name_value(attr: &Attribute) -> Result<Name> {
    let Some([TokenTree::Literal(value)]) = attr.value.as_deref() else {
        return Err(Diagnostic::new(
            attr.span,
            format!("{:?} requires a string", attr.key),
        ));
    };
    let text = string_literal(&value.to_string()).ok_or_else(|| {
        Diagnostic::new(
            value.span(),
            format!("{:?} requires a string literal", attr.key),
        )
    })?;
    if text.is_empty() {
        return Err(Diagnostic::new(
            value.span(),
            "Model names must not be empty",
        ));
    }
    Ok(Name {
        text,
        span: value.span(),
    })
}

fn path_value(attr: &Attribute) -> Result<String> {
    let Some(value) = attr.value.as_deref() else {
        return Err(Diagnostic::new(
            attr.span,
            format!("{:?} requires a Rust path", attr.key),
        ));
    };
    let source = match value {
        [TokenTree::Literal(literal)] => string_literal(&literal.to_string()),
        _ => Some(spell(value)),
    };
    let tokens = source
        .as_deref()
        .and_then(|path| path.parse::<TokenStream>().ok());
    if let Some(tokens) = tokens {
        let tokens: Vec<_> = tokens.into_iter().collect();
        let root = if punct(tokens.first(), ':') && punct(tokens.get(1), ':') {
            &tokens[2..]
        } else {
            &tokens
        };
        let mut cursor = root;
        loop {
            match cursor {
                [TokenTree::Ident(_)] => return Ok(spell(&tokens)),
                [TokenTree::Ident(_), left, right, tail @ ..]
                    if punct(Some(left), ':') && punct(Some(right), ':') =>
                {
                    cursor = tail;
                }
                _ => break,
            }
        }
    }
    Err(Diagnostic::new(
        attr.span,
        format!("{:?} requires a Rust module or item path", attr.key),
    ))
}

fn string_literal(text: &str) -> Option<String> {
    if let Some(raw) = text.strip_prefix('r') {
        let hashes = raw.bytes().take_while(|byte| *byte == b'#').count();
        let suffix = raw.get(..hashes)?;
        return Some(
            raw.get(hashes..)?
                .strip_prefix('"')?
                .strip_suffix(suffix)?
                .strip_suffix('"')?
                .to_owned(),
        );
    }
    let body = text.strip_prefix('"')?.strip_suffix('"')?;
    let mut value = String::with_capacity(body.len());
    let mut input = body.chars().peekable();
    let hex = |ch| nibble(u8::try_from(ch).ok()?);
    while let Some(ch) = input.next() {
        if ch != '\\' {
            value.push(ch);
            continue;
        }
        match input.next()? {
            'n' => value.push('\n'),
            'r' => value.push('\r'),
            't' => value.push('\t'),
            '0' => value.push('\0'),
            '\\' => value.push('\\'),
            '"' => value.push('"'),
            '\'' => value.push('\''),
            'x' => {
                let high = hex(input.next()?)?;
                let low = hex(input.next()?)?;
                value.push(char::from((high << 4) | low));
            }
            'u' if input.next()? == '{' => {
                let mut scalar = 0_u32;
                loop {
                    match input.next()? {
                        '}' => break,
                        '_' => {}
                        digit => {
                            scalar = scalar
                                .checked_mul(16)?
                                .checked_add(u32::from(hex(digit)?))?;
                        }
                    }
                }
                value.push(char::from_u32(scalar)?);
            }
            '\n' => {
                while input
                    .next_if(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n'))
                    .is_some()
                {}
            }
            _ => return None,
        }
    }
    Some(value)
}

fn separated(tokens: &[TokenTree]) -> Vec<&[TokenTree]> {
    split(tokens, false)
}

fn split(tokens: &[TokenTree], variants: bool) -> Vec<&[TokenTree]> {
    let joint = |token: Option<&TokenTree>, ch| {
        matches!(token, Some(TokenTree::Punct(punct))
            if punct.as_char() == ch && punct.spacing() == Spacing::Joint)
    };
    let mut chunks = Vec::new();
    let mut from = 0;
    let mut depth = 0_i32;
    let mut discriminant = false;
    let mut operand = false;
    let mut shift_tail = false;
    let mut cast_path = false;
    for (i, token) in tokens.iter().enumerate() {
        let step = angle(tokens, i);
        let next = tokens.get(i + 1);
        let generic_open = step > 0 && !(joint(Some(token), '<') && punct(next, '='));
        if !discriminant || depth > 0 {
            depth += step;
            operand = false;
            if depth == 0 && !punct(tokens.get(i + 1), ':') {
                cast_path = false;
            }
            discriminant |= variants && depth == 0 && punct(Some(token), '=');
            operand |= discriminant && punct(Some(token), '=');
        } else if shift_tail {
            shift_tail = false;
        } else if generic_open && (operand || cast_path || after_path_separator(tokens, i)) {
            // At an operand boundary, < begins a qualified path. After a
            // value, the same punctuation is a comparison or shift.
            depth = 1;
            operand = false;
        } else {
            shift_tail = joint(Some(token), '<') && punct(next, '<');
            operand = match token {
                TokenTree::Punct(punct) => {
                    let ch = punct.as_char();
                    cast_path &= ch == ':' || (operand && matches!(ch, '*' | '&'));
                    match ch {
                        ':' => false,
                        // Only the final dot of a range precedes an operand.
                        '.' => i
                            .checked_sub(1)
                            .is_some_and(|previous| joint(tokens.get(previous), '.')),
                        _ => true,
                    }
                }
                TokenTree::Ident(name) => match name.to_string().as_str() {
                    "as" => {
                        cast_path = true;
                        true
                    }
                    "if" | "match" => {
                        cast_path = false;
                        true
                    }
                    _ => false,
                },
                _ => {
                    cast_path = false;
                    false
                }
            };
        }
        if depth == 0 && punct(Some(token), ',') {
            chunks.push(&tokens[from..i]);
            from = i + 1;
            discriminant = false;
        }
    }
    if from != tokens.len() {
        chunks.push(&tokens[from..]);
    }
    chunks
}

fn after_path_separator(tokens: &[TokenTree], at: usize) -> bool {
    at.checked_sub(2)
        .is_some_and(|first| punct(tokens.get(first), ':') && punct(tokens.get(first + 1), ':'))
}

fn prefix_before(tokens: &[TokenTree], needle: char) -> &[TokenTree] {
    let mut depth = 0_i32;
    for (i, token) in tokens.iter().enumerate() {
        if depth == 0 && punct(Some(token), needle) {
            return &tokens[..i];
        }
        depth += angle(tokens, i);
    }
    tokens
}

fn angle(tokens: &[TokenTree], i: usize) -> i32 {
    let current = tokens.get(i);
    if punct(current, '<') {
        1
    } else if punct(current, '>')
        && !i
            .checked_sub(1)
            .is_some_and(|prior| punct(tokens.get(prior), '-'))
    {
        -1
    } else {
        0
    }
}

/// Inspect a compiler punctuation token without leaving its host representation.
///
/// The standalone helper census reads source through its own token type and
/// cannot consume compiler-backed tokens outside a derive expansion.
fn punct(token: Option<&TokenTree>, ch: char) -> bool {
    matches!(token, Some(TokenTree::Punct(punct)) if punct.as_char() == ch)
}

fn word(token: Option<&TokenTree>) -> Option<String> {
    match token {
        Some(TokenTree::Ident(name)) => Some(name.to_string()),
        _ => None,
    }
}

fn identifier(token: &TokenTree) -> Result<String> {
    word(Some(token)).ok_or_else(|| Diagnostic::new(token.span(), "expected a Rust identifier"))
}

fn location(tokens: &[TokenTree]) -> Span {
    tokens.first().map_or_else(Span::call_site, TokenTree::span)
}

fn spell(tokens: &[TokenTree]) -> String {
    tokens.iter().cloned().collect::<TokenStream>().to_string()
}
