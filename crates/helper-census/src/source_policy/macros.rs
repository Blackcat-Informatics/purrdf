// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Inspect emitted syntax without expanding macros or matching their input patterns.

use proc_macro2::{Group, TokenStream, TokenTree};
use syn::{parse::Parser, visit::Visit};

pub(super) fn visit<V: for<'a> Visit<'a>>(visitor: &mut V, node: &syn::Macro) {
    if !node.path.is_ident("macro_rules") {
        crate::rules::visit_macro_arguments(visitor, node);
        return;
    }
    let mut tokens = node.tokens.clone().into_iter();
    while let Some(token) = tokens.next() {
        if matches!(token,TokenTree::Punct(p) if p.as_char() == '>')
            && let Some(TokenTree::Group(body)) = tokens.next()
        {
            statements(visitor, representative(body.stream()));
        }
    }
}

// Keep a metavariable's identifier and one copy of each repetition, retaining
// the source spans on the actual identifiers, literals and punctuation.
fn representative(stream: TokenStream) -> TokenStream {
    let mut output = TokenStream::new();
    let mut tokens = stream.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Punct(p) if p.as_char() == '$' => {
                if let Some(TokenTree::Group(group)) = tokens.peek() {
                    output.extend(representative(group.stream()));
                    tokens.next();
                    for _ in 0..2 {
                        if matches!(tokens.next(), Some(TokenTree::Punct(p)) if matches!(p.as_char(), '*' | '+' | '?'))
                        {
                            break;
                        }
                    }
                }
            }
            TokenTree::Group(group) => {
                let mut nested = Group::new(group.delimiter(), representative(group.stream()));
                nested.set_span(group.span());
                output.extend([TokenTree::Group(nested)]);
            }
            other => output.extend([other]),
        }
    }
    output
}

fn statements<V: for<'a> Visit<'a>>(visitor: &mut V, tokens: TokenStream) {
    if let Ok(body) = syn::Block::parse_within.parse2(tokens.clone()) {
        for stmt in &body {
            visitor.visit_stmt(stmt);
        }
    } else {
        // A fragment such as a match arm is not a statement. Its nested
        // blocks can still contain complete declarations and expressions.
        for token in tokens {
            if let TokenTree::Group(group) = token {
                statements(visitor, group.stream());
            }
        }
    }
}
