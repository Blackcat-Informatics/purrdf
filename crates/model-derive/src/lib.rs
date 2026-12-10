// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Compiler-native derive for PurRDF application models.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/model-derive.html>

mod emit;
mod parse;

use proc_macro::{Delimiter, Group, Literal, Span, TokenStream, TokenTree};

#[derive(Debug)]
struct Diagnostic {
    span: Span,
    message: String,
}

impl Diagnostic {
    fn new(span: Span, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
        }
    }

    fn tokens(&self) -> TokenStream {
        let mut message = Literal::string(&self.message);
        message.set_span(self.span);
        let mut group = Group::new(
            Delimiter::Brace,
            TokenStream::from(TokenTree::Literal(message)),
        );
        group.set_span(self.span);
        "::core::compile_error!"
            .parse::<TokenStream>()
            .expect("literal Rust macro path")
            .into_iter()
            .map(|mut token| {
                token.set_span(self.span);
                token
            })
            .chain([TokenTree::Group(group)])
            .collect()
    }
}

/// Derive the PurRDF model's encode, decode, and description implementations.
#[proc_macro_derive(Model, attributes(model))]
pub fn model(input: TokenStream) -> TokenStream {
    match parse::parse(input).and_then(|item| emit::generate(&item)) {
        Ok(generated) => generated,
        Err(issue) => issue.tokens(),
    }
}
