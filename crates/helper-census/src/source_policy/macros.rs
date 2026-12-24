// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Inspect emitted syntax without expanding macros or matching their input patterns.

use proc_macro2::{Group, Ident, Punct, Spacing, TokenStream, TokenTree};
use std::collections::BTreeSet;
use syn::{parse::Parser, visit::Visit};

pub(super) fn visit<V: for<'a> Visit<'a>>(visitor: &mut V, node: &syn::Macro) {
    // A matches! pattern may contain wildcards, guards and alternatives
    // which do not parse as an expression list. Visit each part once.
    if node
        .path
        .segments
        .last()
        .is_some_and(|name| name.ident == "matches")
        && let Ok((expr, pattern, guard)) =
            node.parse_body_with(|input: syn::parse::ParseStream<'_>| {
                let expression = input.parse::<syn::Expr>()?;
                input.parse::<syn::Token![,]>()?;
                let pattern = syn::Pat::parse_multi_with_leading_vert(input)?;
                let guard = if input.peek(syn::Token![if]) {
                    input.parse::<syn::Token![if]>()?;
                    Some(input.parse::<syn::Expr>()?)
                } else {
                    None
                };
                input.parse::<Option<syn::Token![,]>>()?;
                Ok((expression, pattern, guard))
            })
    {
        visitor.visit_expr(&expr);
        visitor.visit_pat(&pattern);
        if let Some(guard) = guard {
            visitor.visit_expr(&guard);
        }
        return;
    }
    if !node.path.is_ident("macro_rules") {
        crate::rules::visit_macro_arguments(visitor, node);
        return;
    }
    let mut tokens = node.tokens.clone().into_iter();
    let mut lifetimes = BTreeSet::new();
    while let Some(token) = tokens.next() {
        if let TokenTree::Group(matcher) = token {
            lifetimes.clear();
            lifetime_names(matcher.stream(), &mut lifetimes);
        } else if matches!(token,TokenTree::Punct(p) if p.as_char() == '>')
            && let Some(TokenTree::Group(body)) = tokens.next()
        {
            statements(visitor, representative(body.stream(), &lifetimes));
        }
    }
}

// A lifetime argument includes its apostrophe. The matcher supplies the
// fragment kind even when the declaration sits inside a repetition.
fn lifetime_names(stream: TokenStream, names: &mut BTreeSet<Ident>) {
    let mut tokens = stream.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Group(group) => lifetime_names(group.stream(), names),
            TokenTree::Punct(p) if p.as_char() == '$' => {
                if let Some(TokenTree::Ident(name)) =
                    tokens.next_if(|t| matches!(t, TokenTree::Ident(_)))
                    && tokens
                        .next_if(|t| matches!(t, TokenTree::Punct(colon) if colon.as_char() == ':'))
                        .is_some()
                    && matches!(tokens.next(), Some(TokenTree::Ident(kind)) if kind == "lifetime")
                {
                    names.insert(name);
                }
            }
            _ => {}
        }
    }
}

// Keep a metavariable's identifier and one copy of each repetition, retaining
// the source spans on the actual identifiers, literals and punctuation.
fn representative(stream: TokenStream, lifetimes: &BTreeSet<Ident>) -> TokenStream {
    let mut output = TokenStream::new();
    let mut tokens = stream.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Punct(p) if p.as_char() == '$' => {
                if let Some(TokenTree::Ident(name)) = tokens.peek()
                    && lifetimes.contains(name)
                {
                    let mut quote = Punct::new('\'', Spacing::Joint);
                    quote.set_span(p.span());
                    output.extend([TokenTree::Punct(quote)]);
                } else if let Some(TokenTree::Group(group)) = tokens.peek() {
                    output.extend(representative(group.stream(), lifetimes));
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
                let mut nested =
                    Group::new(group.delimiter(), representative(group.stream(), lifetimes));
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
