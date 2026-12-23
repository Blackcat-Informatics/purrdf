// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Scanner terminals and reference resolution. Match declarations and
//! calls on syntax, including the imports that name a shared parser.

use super::exceptions::{SCANNERS, TERMINALS};
use crate::{ledger::Ledger, source};
use std::collections::BTreeSet;
use syn::{
    Expr,
    spanned::Spanned,
    visit::{self, Visit},
};

pub(super) const IRI_RULES: [&str; 6] = [
    "remove-dot-segments",
    "scheme-grammar",
    "resolver-fn",
    "merge-path-fn",
    "scheme-fn",
    "dot-segment-loop",
];

#[derive(Default)]
pub(super) struct Grammar {
    scanners: BTreeSet<String>,
    pub(super) matched: BTreeSet<(String, String)>,
}

impl Grammar {
    pub(super) fn scan(
        &mut self,
        path: &str,
        file: &syn::File,
        selected: &BTreeSet<&str>,
        ledger: &Ledger,
        findings: &mut Vec<String>,
    ) {
        let iri = (selected.contains(super::IRI) || selected.contains(super::SHARED))
            && !path.starts_with("crates/iri/src/");
        let terminals = selected.contains(super::TERMINALS)
            && path != "crates/lex/src/terminals.rs"
            && !path
                .split('/')
                .any(|part| matches!(part, "tests" | "benches" | "examples"));
        if !(iri || terminals) {
            return;
        }
        let mut check = Check {
            imports: Imports::scope(&file.items),
            ..Check::default()
        };
        check.visit_file(file);
        if iri && check.split {
            for &line in &check.arms {
                if check.pops.iter().any(|pop| line.abs_diff(*pop) <= 4) {
                    check.hits.insert((line, "dot-segment-loop"));
                }
            }
        }
        let mut scanner = check.cursor.peek && check.cursor.position;
        if terminals && SCANNERS.iter().any(|(file, _)| *file == path) {
            self.scanners.insert(path.to_owned());
            if scanner {
                findings.push(format!(
                    "{path}: scanner now has a local cursor, remove the stale scanner entry"
                ));
            }
            scanner = true;
        }
        if scanner {
            check.hits.extend(check.properties);
        }
        for (line, rule) in check.hits {
            let exempt = if IRI_RULES.contains(&rule) {
                if !iri {
                    continue;
                }
                ledger.job("iri-reference-resolution").is_some_and(|job| {
                    job.variants
                        .iter()
                        .any(|v| v.detector == rule && v.file == path)
                })
            } else {
                if !terminals {
                    continue;
                }
                TERMINALS
                    .iter()
                    .any(|(file, kind, _)| *file == path && *kind == rule)
            };
            if exempt {
                self.matched.insert((path.into(), rule.into()));
            } else {
                let owner = if IRI_RULES.contains(&rule) {
                    "purrdf_iri::BaseScope"
                } else {
                    "purrdf_lex::terminals"
                };
                findings.push(format!(
                    "{path}:{line}: [{rule}] use {owner} for this production"
                ));
            }
        }
    }

    pub(super) fn finish(
        &self,
        iri: bool,
        terminals: bool,
        ledger: &Ledger,
        findings: &mut Vec<String>,
    ) {
        let mut require = |path: &str, rule: &str, reason: &str| {
            if !self.matched.contains(&(path.into(), rule.into())) {
                findings.push(format!("{path}: stale {rule} exception: {reason}"));
            }
        };
        if iri {
            let Some(job) = ledger.job("iri-reference-resolution") else {
                findings.push("missing iri-reference-resolution job in helpers ledger".into());
                return;
            };
            for row in &job.variants {
                if IRI_RULES.contains(&row.detector.as_str()) {
                    require(&row.file, &row.detector, &row.symbol);
                }
            }
        }
        if terminals {
            for &(path, rule, reason) in TERMINALS {
                require(path, rule, reason);
            }
            for &(path, reason) in SCANNERS {
                if !self.scanners.contains(path) {
                    findings.push(format!("{path}: missing scanner: {reason}"));
                }
            }
        }
    }
}

#[derive(Default, Clone)]
struct Imports {
    parse: BTreeSet<String>,
    terminal: BTreeSet<String>,
}

impl Imports {
    fn record(&mut self, tree: &syn::UseTree, shared: bool, terminals: bool) {
        use syn::UseTree;
        let (name, local) = match tree {
            UseTree::Path(path) => {
                let name = path.ident.to_string();
                self.record(
                    &path.tree,
                    shared || matches!(name.as_str(), "purrdf_core" | "purrdf_iri" | "purrdf_lex"),
                    terminals || name == "terminals",
                );
                return;
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.record(item, shared, terminals);
                }
                return;
            }
            UseTree::Name(name) => (&name.ident, &name.ident),
            UseTree::Rename(name) => (&name.ident, &name.rename),
            UseTree::Glob(_) => return,
        };
        if shared && matches!(name.to_string().as_str(), "parse" | "parse_iri") {
            self.parse.insert(local.to_string());
        }
        if shared && (terminals || name == "terminals") {
            self.terminal.insert(local.to_string());
        }
    }
}
impl Imports {
    fn scope(items: &[syn::Item]) -> Self {
        let mut imports = Self::default();
        for item in items {
            if let syn::Item::Use(binding) = item
                && !source::is_test_only(&binding.attrs)
            {
                imports.record(&binding.tree, false, false);
            }
        }
        imports
    }
}

fn terminal(name: &str) -> bool {
    name.strip_prefix("is_").is_some_and(|tail| {
        matches!(
            tail,
            "pn_chars"
                | "pn_chars_base"
                | "pn_chars_u"
                | "pn_local"
                | "pn_local_start"
                | "pn_local_esc"
                | "pn_prefix"
                | "ncname"
                | "ncname_start"
                | "ncname_char"
                | "blank_node_label_start"
                | "varname"
                | "varname_start"
                | "varname_continue"
                | "varname_char"
                | "xml_name"
                | "xml_name_start"
                | "xml_name_char"
                | "xml_name_start_char"
                | "ws"
                | "ws_char"
                | "iriref_forbidden"
                | "iriref_forbidden_byte"
                | "percent"
                | "plx"
                | "echar"
        )
    })
}

fn resolver(name: &str) -> Option<&'static str> {
    let suffix = |ends: &[&str]| ends.iter().any(|end| name.ends_with(end));
    if suffix(&[
        "resolve_relative",
        "resolve_reference",
        "resolve_iri_reference",
        "resolve_against_base",
        "resolve_ref",
    ]) {
        Some("resolver-fn")
    } else if suffix(&["merge_path", "merge_paths"]) {
        Some("merge-path-fn")
    } else if suffix(&[
        "has_iri_scheme",
        "iri_has_scheme",
        "is_absolute_iri",
        "is_iri_absolute",
    ]) {
        Some("scheme-fn")
    } else {
        None
    }
}

#[derive(Default)]
struct Delegate {
    iri: bool,
    terminal: bool,
    wider: bool,
    imports: Imports,
}

impl Visit<'_> for Delegate {
    fn visit_block(&mut self, block: &syn::Block) {
        let outer = self.imports.clone();
        for statement in &block.stmts {
            if let syn::Stmt::Item(syn::Item::Use(binding)) = statement
                && !source::is_test_only(&binding.attrs)
            {
                self.imports.record(&binding.tree, false, false);
            }
        }
        visit::visit_block(self, block);
        self.imports = outer;
    }
    fn visit_path(&mut self, path: &syn::Path) {
        for part in &path.segments {
            let name = part.ident.to_string();
            self.iri |= matches!(name.as_str(), "purrdf_iri" | "BaseScope" | "BaseIri");
            self.terminal |= name == "terminals" || self.imports.terminal.contains(&name);
        }
        self.iri |= path.segments.iter().any(|segment| segment.ident == "Iri")
            && path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "resolve");
        visit::visit_path(self, path);
    }
    fn visit_expr_call(&mut self, node: &syn::ExprCall) {
        if let Expr::Path(path) = &*node.func
            && let Some(name) = path.path.get_ident()
        {
            self.iri |= self.imports.parse.contains(&name.to_string());
        }
        visit::visit_expr_call(self, node);
    }
    fn visit_expr_binary(&mut self, node: &syn::ExprBinary) {
        self.wider |= matches!(node.op, syn::BinOp::Or(_));
        visit::visit_expr_binary(self, node);
    }
}

type Hit = (usize, &'static str);
#[derive(Default)]
struct Cursor {
    peek: bool,
    position: bool,
}

#[derive(Default)]
struct Check {
    imports: Imports,
    alphanumeric: Option<proc_macro2::LineColumn>,
    cursor: Cursor,
    split: bool,
    test: bool,
    hits: BTreeSet<Hit>,
    properties: BTreeSet<Hit>,
    arms: Vec<usize>,
    pops: Vec<usize>,
}

impl Check {
    fn function(&mut self, ident: &syn::Ident, body: Option<&syn::Block>) {
        let name = ident.to_string();
        self.cursor.peek |= !self.test && name.starts_with("peek");
        let terminal = !self.test && terminal(&name);
        let rule = resolver(&name);
        if !terminal && rule.is_none() {
            return;
        }
        let mut delegate = Delegate {
            imports: self.imports.clone(),
            ..Delegate::default()
        };
        if let Some(body) = body {
            delegate.visit_block(body);
        }
        let line = ident.span().start().line;
        if terminal && (delegate.wider || !delegate.terminal) {
            self.hits.insert((line, "forked-terminal"));
        }
        if let Some(rule) = rule
            && !delegate.iri
        {
            self.hits.insert((line, rule));
        }
    }
}

fn slash(expr: &Expr) -> bool {
    matches!(expr,Expr::Lit(syn::ExprLit{lit:syn::Lit::Char(value),..}) if value.value()=='/')
}
fn dots(expr: &Expr) -> bool {
    matches!(expr,Expr::Lit(syn::ExprLit{lit:syn::Lit::Str(value),..}) if value.value()=="..")
}

impl Visit<'_> for Check {
    fn visit_item(&mut self, item: &syn::Item) {
        let test = self.test;
        self.test |= source::is_test_only(source::item_attrs(item));
        visit::visit_item(self, item);
        self.test = test;
    }
    fn visit_item_mod(&mut self, module: &syn::ItemMod) {
        if let Some((_, items)) = &module.content {
            let outer = std::mem::replace(&mut self.imports, Imports::scope(items));
            visit::visit_item_mod(self, module);
            self.imports = outer;
        }
    }
    fn visit_impl_item(&mut self, item: &syn::ImplItem) {
        let old = self.test;
        self.test |=
            matches!(item, syn::ImplItem::Fn(method) if source::is_test_only(&method.attrs));
        visit::visit_impl_item(self, item);
        self.test = old;
    }
    fn visit_trait_item(&mut self, item: &syn::TraitItem) {
        let old = self.test;
        self.test |=
            matches!(item, syn::TraitItem::Fn(method) if source::is_test_only(&method.attrs));
        visit::visit_trait_item(self, item);
        self.test = old;
    }
    fn visit_ident(&mut self, name: &syn::Ident) {
        if name == "remove_dot_segments" {
            self.hits
                .insert((name.span().start().line, "remove-dot-segments"));
        }
    }
    fn visit_item_fn(&mut self, node: &syn::ItemFn) {
        self.function(&node.sig.ident, Some(&node.block));
        visit::visit_item_fn(self, node);
    }
    fn visit_impl_item_fn(&mut self, node: &syn::ImplItemFn) {
        self.function(&node.sig.ident, Some(&node.block));
        visit::visit_impl_item_fn(self, node);
    }
    fn visit_trait_item_fn(&mut self, node: &syn::TraitItemFn) {
        self.function(&node.sig.ident, node.default.as_ref());
        visit::visit_trait_item_fn(self, node);
    }
    fn visit_expr_field(&mut self, node: &syn::ExprField) {
        if !self.test
            && matches!(&*node.base,Expr::Path(p) if p.path.is_ident("self"))
            && matches!(&node.member,syn::Member::Named(n) if n=="pos"||n=="position"||n=="cursor")
        {
            self.cursor.position = true;
        }
        visit::visit_expr_field(self, node);
    }
    fn visit_pat_or(&mut self, node: &syn::PatOr) {
        if let Some(method) = self.alphanumeric
            && node.span().start().line == method.line
            && node.span().start().column >= method.column
            && node
                .cases
                .iter()
                .map(|case| match case {
                    syn::Pat::Lit(lit) => match &lit.lit {
                        syn::Lit::Byte(byte) => Some(char::from(byte.value())),
                        syn::Lit::Char(value) => Some(value.value()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
                .windows(3)
                .any(|triple| triple == [Some('+'), Some('-'), Some('.')])
        {
            self.hits.insert((method.line, "scheme-grammar"));
        }
        visit::visit_pat_or(self, node);
    }
    fn visit_arm(&mut self, arm: &syn::Arm) {
        if matches!(&arm.pat,syn::Pat::Lit(lit) if matches!(&lit.lit,syn::Lit::Str(v) if v.value()==".."))
        {
            self.arms.push(arm.span().start().line);
        }
        visit::visit_arm(self, arm);
    }
    fn visit_expr_binary(&mut self, node: &syn::ExprBinary) {
        if matches!(node.op, syn::BinOp::Eq(_)) && (dots(&node.left) || dots(&node.right)) {
            self.arms.push(node.span().start().line);
        }
        if !self.test && matches!(node.op, syn::BinOp::Gt(_) | syn::BinOp::Ge(_)) {
            let hit = match (&*node.left, &*node.right) {
                (Expr::Paren(lhs), Expr::Lit(rhs)) if matches!(&*lhs.expr,Expr::Cast(c) if matches!(&*c.ty,syn::Type::Path(path) if path.path.is_ident("u32"))) =>
                {
                    matches!(&rhs.lit,syn::Lit::Int(val) if matches!(val.to_string().as_str(),"0x7f"|"0x7F")&&matches!(node.op,syn::BinOp::Gt(_))||val.to_string()=="0x80"&&matches!(node.op,syn::BinOp::Ge(_)))
                }
                (Expr::Path(p), Expr::Lit(rhs)) if p.path.is_ident("c") => {
                    matches!(&rhs.lit,syn::Lit::Char(v) if v.value()=='\u{80}')
                }
                _ => false,
            };
            if hit {
                self.hits
                    .insert((node.span().start().line, "non-ascii-catchall"));
            }
        }
        visit::visit_expr_binary(self, node);
    }
    fn visit_expr_method_call(&mut self, node: &syn::ExprMethodCall) {
        let line = node.method.span().start().line;
        let method = node.method.to_string();
        let slash = node.args.first().is_some_and(slash);
        match method.as_str() {
            "split" | "rsplit" | "split_terminator" | "rsplit_terminator" if slash => {
                self.split = true;
            }
            "pop" | "truncate" => self.pops.push(line),
            "rfind" if slash => self.pops.push(line),
            "is_ascii_alphanumeric" if node.args.is_empty() => {
                self.alphanumeric = Some(node.method.span().end());
            }
            _ => {}
        }
        if !self.test && node.args.is_empty() {
            let property = match method.as_str() {
                "is_whitespace" | "trim" | "trim_start" | "trim_end" => Some("unicode-whitespace"),
                "is_ascii_whitespace" => Some("ascii-whitespace"),
                "is_alphanumeric" | "is_alphabetic" => Some("unicode-name-class"),
                "is_control" => Some("unicode-control-class"),
                _ => None,
            };
            if let Some(rule) = property {
                self.properties.insert((line, rule));
            }
        }
        visit::visit_expr_method_call(self, node);
    }
    fn visit_macro(&mut self, node: &syn::Macro) {
        if let Some(method) = self.alphanumeric
            && node.span().start().line == method.line
            && node.span().start().column >= method.column
            && node
                .tokens
                .clone()
                .into_iter()
                .collect::<Vec<_>>()
                .windows(5)
                .any(|tokens| {
                    let spelling = tokens
                        .iter()
                        .cloned()
                        .collect::<proc_macro2::TokenStream>()
                        .to_string();
                    matches!(spelling.as_str(), "'+' | '-' | '.'" | "b'+' | b'-' | b'.'")
                })
        {
            self.hits.insert((method.line, "scheme-grammar"));
        }
        super::macros::visit(self, node);
    }
}
