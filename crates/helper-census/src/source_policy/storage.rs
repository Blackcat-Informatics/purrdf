// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Storage controls for resumable serialization and host interleaving.

use std::collections::BTreeSet;

use super::exceptions::REWINDS;
use syn::{
    Expr,
    spanned::Spanned,
    visit::{self, Visit},
};

const LEDGER: &str = "crates/rdf-wasm/src/interleaving.rs";
type Static = (String, String);

#[derive(Default)]
pub(super) struct Storage {
    declared: BTreeSet<Static>,
    listed: BTreeSet<Static>,
    used: BTreeSet<usize>,
}

pub(super) fn rewind_source(path: &str) -> bool {
    path == "crates/lex/src/xml/escape.rs"
        || ((path.starts_with("crates/rdf/src/native_codecs/")
            || path.starts_with("crates/sparql-results/src/"))
            && !path.ends_with("tests.rs"))
}

impl Storage {
    pub(super) fn scan(
        &mut self,
        path: &str,
        source: &syn::File,
        threads: bool,
        rewinds: bool,
        findings: &mut Vec<String>,
    ) {
        let threads = threads && path.starts_with("crates/") && !super::under_target(path);
        let rewinds = rewinds && rewind_source(path);
        if threads || rewinds {
            Check {
                state: self,
                path,
                findings,
                threads,
                rewinds,
            }
            .visit_file(source);
        }
    }

    pub(super) fn finish(&self, threads: bool, rewinds: bool, findings: &mut Vec<String>) {
        if threads {
            if self.listed.is_empty() {
                findings.push(format!("{LEDGER} lists no ThreadLocal entries"));
            }
            for (path, name) in self.declared.difference(&self.listed) {
                findings.push(format!("{path} declares thread_local! static {name} missing from {LEDGER}. Record its interleaving safety."));
            }
            for (path, name) in self.listed.difference(&self.declared) {
                findings.push(format!(
                    "{LEDGER} lists stale thread_local! static {path}::{name}"
                ));
            }
        }
        if rewinds {
            for (index, (path, receiver, reason)) in REWINDS.iter().enumerate() {
                if !self.used.contains(&index) {
                    findings.push(format!(
                        "{path}: stale rewind allowance for {receiver}: {reason}"
                    ));
                }
            }
        }
    }
}

struct Check<'a> {
    state: &'a mut Storage,
    path: &'a str,
    findings: &'a mut Vec<String>,
    threads: bool,
    rewinds: bool,
}

fn receiver(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Path(path) => path.path.get_ident().map(ToString::to_string),
        Expr::Field(field) => match &field.member {
            syn::Member::Named(name) => Some(format!("{}.{}", receiver(&field.base)?, name)),
            syn::Member::Unnamed(_) => None,
        },
        _ => None,
    }
}

fn field(node: &syn::ExprStruct, key: &str) -> Option<String> {
    node.fields.iter().find_map(|f| {
        if matches!(&f.member,syn::Member::Named(name) if name==key)
            && let Expr::Lit(literal) = &f.expr
            && let syn::Lit::Str(value) = &literal.lit
        {
            Some(value.value())
        } else {
            None
        }
    })
}

impl Visit<'_> for Check<'_> {
    fn visit_macro(&mut self, node: &syn::Macro) {
        // The ledger governs braced blocks, including test probes. A
        // parenthesized declaration inside a local test is outside its scope.
        if node
            .path
            .segments
            .last()
            .is_none_or(|segment| segment.ident != "thread_local")
        {
            super::macros::visit(self, node);
            return;
        }
        let inventory = self.threads && matches!(node.delimiter, syn::MacroDelimiter::Brace(_));
        if !inventory && !self.rewinds {
            return;
        }
        // The macro permits an omitted semicolon on the final static.
        let mut tokens = node.tokens.clone();
        if !tokens.is_empty()
            && !matches!(tokens.clone().into_iter().last(), Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ';')
        {
            tokens.extend([proc_macro2::TokenTree::Punct(proc_macro2::Punct::new(
                ';',
                proc_macro2::Spacing::Alone,
            ))]);
        }
        let declarations = |input: syn::parse::ParseStream<'_>| {
            while !input.is_empty() {
                let item = input.parse::<syn::ItemStatic>()?;
                if inventory {
                    self.state
                        .declared
                        .insert((self.path.into(), item.ident.to_string()));
                }
                self.visit_expr(&item.expr);
            }
            Ok(())
        };
        if let Err(error) = syn::parse::Parser::parse2(declarations, tokens) {
            self.findings.push(format!(
                "{}:{}: invalid thread_local! declaration: {error}",
                self.path,
                node.span().start().line
            ));
        }
    }
    fn visit_expr_struct(&mut self, node: &syn::ExprStruct) {
        if self.threads
            && self.path == LEDGER
            && node
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "ThreadLocal")
            && let (Some(path), Some(name)) = (field(node, "file"), field(node, "name"))
            && !self.state.listed.insert((path.clone(), name.clone()))
        {
            self.findings.push(format!(
                "{LEDGER}:{} lists {path}::{name} twice",
                node.span().start().line
            ));
        }
        visit::visit_expr_struct(self, node);
    }
    fn visit_expr_method_call(&mut self, node: &syn::ExprMethodCall) {
        if self.rewinds
            && match node.method.to_string().as_str() {
                "truncate" => true,
                "clear" | "pop" => node.args.is_empty(),
                "insert" | "remove" => node
                    .args
                    .first()
                    .is_some_and(|arg| crate::rules::is_int_literal(arg, "0")),
                _ => false,
            }
        {
            let name =
                receiver(&node.receiver).unwrap_or_else(|| "<unreadable receiver>".to_owned());
            if let Some(index) = REWINDS
                .iter()
                .position(|(path, receiver, _)| *path == self.path && *receiver == name)
            {
                self.state.used.insert(index);
            } else {
                self.findings.push(format!(
                    "{}:{}: rewind on {name} via {} can rewrite drained bytes",
                    self.path,
                    node.method.span().start().line,
                    node.method
                ));
            }
        }
        visit::visit_expr_method_call(self, node);
    }
}
