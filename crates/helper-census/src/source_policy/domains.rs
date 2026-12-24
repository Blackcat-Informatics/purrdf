// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Check that domain constants have a unique literal and that declared
//! exceptions still refer to the same digest construction.

use crate::{
    ledger::Ledger,
    rules::RuleHit,
    source::{self, Discovery, Tree},
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use syn::{
    Expr, Lit,
    visit::{self, Visit},
};

const README: &str = "crates/hash/README.md";
const BEGIN: &str = "<!-- hash-domain-registry:begin -->";
const END: &str = "<!-- hash-domain-registry:end -->";
pub(super) const SHARED: &str = "shared-hash-domain";
pub(super) const BARE: &str = "undomained-digest";

#[derive(Default)]
pub(super) struct Domains {
    files: BTreeMap<String, Facts>,
    tests: BTreeSet<String>,
    children: BTreeMap<String, Vec<String>>,
}

#[derive(Default)]
struct Facts {
    registered: Vec<(Vec<u8>, usize, String)>,
    literals: Vec<(Vec<u8>, usize, String, bool)>,
    shared: Vec<(String, usize, String)>,
    bare: BTreeSet<String>,
}

#[derive(Default)]
struct Function {
    name: String,
    digest: bool,
    names: BTreeSet<String>,
}

#[derive(Default)]
struct Collect<'a> {
    facts: Facts,
    constant: Option<String>,
    call: Option<(usize, String)>,
    functions: Vec<Function>,
    current: Option<Function>,
    uses: BTreeMap<String, (usize, BTreeSet<String>)>,
    children: Vec<(String, bool)>,
    file: &'a str,
    explicit_base: Option<&'a str>,
    directories: Vec<(String, source::ModuleScope)>,
    failure: Option<Discovery>,
}

fn literal(expr: &Expr) -> Option<Vec<u8>> {
    match expr {
        Expr::Lit(value) => match &value.lit {
            Lit::Str(v) => Some(v.value().into_bytes()),
            Lit::ByteStr(v) => Some(v.value()),
            _ => None,
        },
        Expr::Reference(value) => literal(&value.expr),
        Expr::MethodCall(call) if call.method == "as_bytes" && call.args.is_empty() => {
            literal(&call.receiver)
        }
        _ => None,
    }
}

impl Collect<'_> {
    fn module(&mut self, module: &syn::ItemMod) {
        let mut nested = Vec::new();
        for (directory, scope) in &self.directories {
            let base = self.explicit_base.unwrap_or(directory);
            let paths = match scope.module_paths(directory, base, module, self.file) {
                Ok(paths) => paths,
                Err(error) => {
                    self.failure = Some(error);
                    return;
                }
            };
            for source::ModulePath {
                directory: path,
                explicit,
                scope,
            } in paths
            {
                let test = scope.test_only();
                if module.content.is_some() {
                    nested.push((path, scope));
                } else if explicit {
                    self.children.push((path, test));
                } else {
                    self.children.push((format!("{path}.rs"), test));
                    self.children.push((format!("{path}/mod.rs"), test));
                }
            }
        }
        if let Some((_, items)) = &module.content
            && !nested.is_empty()
        {
            let outer = std::mem::replace(&mut self.directories, nested);
            let base = self.explicit_base.take();
            for item in items {
                self.visit_item(item);
            }
            self.explicit_base = base;
            self.directories = outer;
        }
    }

    fn function(&mut self, sig: &syn::Signature, body: &syn::Block) {
        let old = self.current.replace(Function {
            name: sig.ident.to_string(),
            ..Function::default()
        });
        self.visit_signature(sig);
        self.visit_block(body);
        if let Some(function) = self.current.take()
            && function.digest
        {
            self.functions.push(function);
        }
        self.current = old;
    }

    fn constant(&mut self, name: &syn::Ident, ty: &syn::Type, value: &Expr) {
        let line = name.span().start().line;
        let name = name.to_string();
        if matches!(ty, syn::Type::Reference(_))
            && (name.starts_with("D_")
                || ["DOMAIN", "DIGEST_TAG", "IDENTITY_TAG", "KEY_SALT"]
                    .iter()
                    .any(|part| name.contains(part)))
            && let Some(bytes) = literal(value)
        {
            self.facts.literals.push((bytes, line, name.clone(), true));
        }
        let old = self.constant.replace(name);
        self.visit_expr(value);
        self.constant = old;
    }

    fn finish(mut self) -> Facts {
        for (_, _, name) in &self.facts.registered {
            if let Some((line, functions)) = self.uses.get(name)
                && functions.len() > 1
            {
                let names = functions
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                self.facts.shared.push((
                    name.clone(),
                    *line,
                    format!("{name} opens hashers in {names}"),
                ));
            }
        }
        for function in self.functions {
            if !function.names.contains("Domain")
                && !self
                    .facts
                    .registered
                    .iter()
                    .any(|(_, _, name)| function.names.contains(name))
            {
                self.facts.bare.insert(function.name);
            }
        }
        self.facts
    }
}

impl Visit<'_> for Collect<'_> {
    fn visit_item(&mut self, item: &syn::Item) {
        if self.failure.is_some() {
            return;
        }
        if let syn::Item::Mod(module) = item {
            self.module(module);
            return;
        }
        let attrs = source::item_attrs(item);
        if attrs.is_empty() {
            if self.directories.iter().any(|(_, scope)| !scope.test_only()) {
                visit::visit_item(self, item);
            }
            return;
        }
        let mut active = Vec::new();
        for (directory, scope) in &self.directories {
            match scope.production_item(self.file, attrs) {
                Ok(Some(scope)) => active.push((directory.clone(), scope)),
                Ok(None) => {}
                Err(error) => {
                    self.failure = Some(error);
                    return;
                }
            }
        }
        if !active.is_empty() {
            let outer = std::mem::replace(&mut self.directories, active);
            visit::visit_item(self, item);
            self.directories = outer;
        }
    }
    fn visit_item_const(&mut self, node: &syn::ItemConst) {
        self.constant(&node.ident, &node.ty, &node.expr);
    }
    fn visit_item_static(&mut self, node: &syn::ItemStatic) {
        self.constant(&node.ident, &node.ty, &node.expr);
    }
    fn visit_impl_item(&mut self, item: &syn::ImplItem) {
        let attrs = match item {
            syn::ImplItem::Const(node) => &node.attrs,
            syn::ImplItem::Fn(node) => &node.attrs,
            syn::ImplItem::Type(node) => &node.attrs,
            syn::ImplItem::Macro(node) => &node.attrs,
            _ => return visit::visit_impl_item(self, item),
        };
        if self
            .directories
            .iter()
            .any(|(_, scope)| !scope.excludes(attrs))
        {
            visit::visit_impl_item(self, item);
        }
    }
    fn visit_trait_item(&mut self, item: &syn::TraitItem) {
        let attrs = match item {
            syn::TraitItem::Const(node) => &node.attrs,
            syn::TraitItem::Fn(node) => &node.attrs,
            syn::TraitItem::Type(node) => &node.attrs,
            syn::TraitItem::Macro(node) => &node.attrs,
            _ => return visit::visit_trait_item(self, item),
        };
        if self
            .directories
            .iter()
            .any(|(_, scope)| !scope.excludes(attrs))
        {
            visit::visit_trait_item(self, item);
        }
    }
    fn visit_trait_item_const(&mut self, node: &syn::TraitItemConst) {
        if let Some((_, value)) = &node.default {
            self.constant(&node.ident, &node.ty, value);
        }
    }
    fn visit_impl_item_const(&mut self, node: &syn::ImplItemConst) {
        self.constant(&node.ident, &node.ty, &node.expr);
    }
    fn visit_item_fn(&mut self, node: &syn::ItemFn) {
        self.function(&node.sig, &node.block);
    }
    fn visit_impl_item_fn(&mut self, node: &syn::ImplItemFn) {
        self.function(&node.sig, &node.block);
    }
    fn visit_trait_item_fn(&mut self, node: &syn::TraitItemFn) {
        if let Some(body) = &node.default {
            self.function(&node.sig, body);
        }
    }
    fn visit_macro(&mut self, node: &syn::Macro) {
        super::macros::visit(self, node);
    }
    fn visit_expr_lit(&mut self, node: &syn::ExprLit) {
        if let Some((line, call)) = &self.call {
            let data = match &node.lit {
                Lit::Str(text) => text.value().into_bytes(),
                Lit::ByteStr(bytes) => bytes.value(),
                _ => return,
            };
            self.facts.literals.push((data, *line, call.clone(), false));
        }
    }
    fn visit_ident(&mut self, name: &syn::Ident) {
        if let Some(function) = &mut self.current
            && name
                .to_string()
                .starts_with(|c: char| c.is_ascii_uppercase())
        {
            let key = name.to_string();
            if let Some((line, _)) = &self.call {
                self.uses
                    .entry(key.clone())
                    .or_insert_with(|| (*line, BTreeSet::new()))
                    .1
                    .insert(function.name.clone());
            }
            function.names.insert(key);
        }
    }
    fn visit_expr_method_call(&mut self, node: &syn::ExprMethodCall) {
        self.visit_expr(&node.receiver);
        let old = self.call.take();
        self.call = if matches!(
            node.method.to_string().as_str(),
            "update" | "chain_update" | "field"
        ) {
            Some((node.method.span().start().line, node.method.to_string()))
        } else {
            old.clone()
        };
        for arg in &node.args {
            self.visit_expr(arg);
        }
        self.call = old;
    }
    fn visit_expr_call(&mut self, node: &syn::ExprCall) {
        let Expr::Path(path) = &*node.func else {
            return visit::visit_expr_call(self, node);
        };
        let mut parts = path.path.segments.iter().rev();
        let Some(last) = parts.next() else { return };
        let owner = parts
            .next()
            .map_or_else(String::new, |p| p.ident.to_string());
        let name = last.ident.to_string();
        let line = last.ident.span().start().line;
        self.visit_path(&path.path);
        let pair = (owner.as_str(), name.as_str());
        if pair == ("Domain", "new")
            && let Some(bytes) = node.args.first().and_then(literal)
        {
            self.facts.registered.push((
                bytes,
                line,
                // The published table names direct Domain::new assignments.
                // Qualified calls have the inline label.
                self.constant
                    .as_ref()
                    .filter(|_| path.path.segments.len() == 2)
                    .cloned()
                    .unwrap_or_else(|| "(inline)".to_owned()),
            ));
            return;
        }
        if let Some(function) = &mut self.current {
            function.digest |= matches!(
                pair,
                (
                    "Hasher"
                        | "RecordHasher"
                        | "Sha1"
                        | "Sha224"
                        | "Sha256"
                        | "Sha384"
                        | "Sha512"
                        | "Sha3_224"
                        | "Sha3_256"
                        | "Sha3_384"
                        | "Sha3_512"
                        | "Md5",
                    "new"
                ) | ("Digest", "bare")
                    | ("blake3", "hash")
                    | ("ContentDigest", "of")
                    | (_, "blake3_256")
            ) || name == "digest" && !owner.is_empty();
        }
        let hasher = matches!(
            pair,
            ("blake3", "hash")
                | ("fnv", "fold")
                | ("Digest", "new")
                | (
                    _,
                    "derive_key"
                        | "new_keyed"
                        | "fnv1a64"
                        | "push_part"
                        | "append_framed"
                        | "append_framed_part"
                        | "append_key_part"
                        | "hash_fold"
                )
        ) || name.starts_with("frame")
            || name == "digest" && !owner.is_empty()
            || name == "new" && owner.ends_with("Hasher");
        let old = self.call.take();
        self.call = if hasher {
            Some((line, name))
        } else {
            old.clone()
        };
        for arg in &node.args {
            self.visit_expr(arg);
        }
        self.call = old;
    }
}

fn render(data: &[u8]) -> String {
    let mut out = String::new();
    for &byte in data {
        match byte {
            0 => out.push_str("\\0"),
            b'"' | b'\\' => {
                out.push('\\');
                out.push(char::from(byte));
            }
            32..=126 => out.push(char::from(byte)),
            _ => {
                out.push_str("\\x");
                purrdf_hash::hex::encode_into(&[byte], &mut out);
            }
        }
    }
    out
}

fn domain_shaped(data: &[u8], registered: &BTreeSet<&[u8]>) -> bool {
    let delimiters = b"-./:_ ";
    data.contains(&0)
        || data.windows(3).enumerate().any(|(index, window)| {
            if !delimiters.contains(&window[0]) || window[1] != b'v' || !window[2].is_ascii_digit()
            {
                return false;
            }
            data[index + 3..]
                .iter()
                .find(|b| !b.is_ascii_digit())
                .is_none_or(|b| delimiters.contains(b) || *b == 31)
        })
        || registered.iter().any(|prefix| data.starts_with(prefix))
}

fn iri(data: &[u8]) -> bool {
    let Some(colon) = data.iter().position(|b| *b == b':') else {
        return false;
    };
    let tail = &data[colon + 1..];
    colon > 0
        && data[0].is_ascii_alphabetic()
        && data[..colon]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(b))
        && !tail.is_empty()
        && (!tail.starts_with(b"/") || tail.starts_with(b"//"))
}

impl Domains {
    pub(super) fn scan(
        &mut self,
        path: &str,
        syntax: &syn::File,
        scopes: source::FileScopes,
    ) -> Result<(), Discovery> {
        if !path.contains("/src/") {
            return Ok(());
        }
        let Some((dir, _)) = path.rsplit_once('/') else {
            return Ok(());
        };
        let mut collect = Collect {
            file: path,
            explicit_base: Some(dir),
            directories: scopes.into_iter().collect(),
            ..Collect::default()
        };
        collect.visit_file(syntax);
        if let Some(error) = collect.failure {
            return Err(error);
        }
        for (file, test) in collect.children.drain(..) {
            if test {
                self.tests.insert(file);
            } else {
                self.children.entry(path.into()).or_default().push(file);
            }
        }
        self.files.insert(path.into(), collect.finish());
        Ok(())
    }

    pub(super) fn matched(&self, path: &str, detector: &str, item: &str) -> bool {
        self.files.get(path).is_some_and(|facts| match detector {
            SHARED => facts.shared.iter().any(|(name, _, _)| name == item),
            BARE => facts.bare.contains(item),
            _ => false,
        })
    }

    pub(super) fn collect_hits(
        &mut self,
        verify: bool,
        list: bool,
        hits: &mut Vec<RuleHit>,
        findings: &mut Vec<String>,
    ) -> Result<String, String> {
        // A path may serve both a test module and a shipping module. Propagate
        // test scope through descendants, then retain every file reachable
        // through a non-test edge from outside that scope.
        let mut excluded = BTreeSet::new();
        while let Some(test) = self.tests.pop_first() {
            if excluded.insert(test.clone())
                && let Some(children) = self.children.get(&test)
            {
                self.tests.extend(children.iter().cloned());
            }
        }
        let mut live = self
            .children
            .keys()
            .filter(|path| !excluded.contains(*path))
            .collect::<Vec<_>>();
        while let Some(parent) = live.pop() {
            if let Some(children) = self.children.get(parent) {
                live.extend(children.iter().filter(|path| excluded.remove(*path)));
            }
        }
        self.files.retain(|path, _| !excluded.contains(path));
        let mut rows = Vec::new();
        for (path, file) in &self.files {
            for (data, line, name) in &file.registered {
                rows.push((data.as_slice(), path, *line, name));
            }
        }
        rows.sort();
        let mut prefixes = BTreeSet::new();
        let mut table =
            format!("{BEGIN}\n\n| Domain bytes | Constant | Defined in |\n|---|---|---|\n");
        for &(data, path, line, name) in &rows {
            let bytes = render(data);
            if list {
                println!("{path}:{line}\t{name}\tb\"{bytes}\"");
            }
            writeln!(&mut table, "| `b\"{bytes}\"` | `{name}` | `{path}` |")
                .map_err(|e| e.to_string())?;
            if verify {
                if data.is_empty() {
                    findings.push(format!("{path}:{line}: {name} is an empty domain"));
                }
                for &(other, site, at, id) in &rows {
                    if !other.is_empty() && data.len() > other.len() && data.starts_with(other) {
                        findings.push(format!(
                            "{site}:{at}: {id} is a prefix of {path}:{line} {name}"
                        ));
                    }
                }
                if prefixes.contains(data) {
                    findings.push(format!(
                        "{path}:{line}: duplicate domain {name} b\"{bytes}\""
                    ));
                }
            }
            if !data.is_empty() {
                prefixes.insert(data);
            }
        }
        for (path, file) in &self.files {
            let mut hit = |rule, item: &str, line, detail: String| {
                hits.push(RuleHit {
                    rule,
                    package: String::new(),
                    file: path.clone(),
                    line,
                    symbol: if item.is_empty() {
                        path.clone()
                    } else {
                        format!("{path}::{item}")
                    },
                    detail,
                    home_exempt: false,
                });
            };
            for (data, line, call, constant) in &file.literals {
                if domain_shaped(data, &prefixes) || *constant && !data.is_empty() && !iri(data) {
                    hit(
                        "rule:raw-hash-domain",
                        "",
                        *line,
                        format!("{call} receives raw b\"{}\"", render(data)),
                    );
                }
            }
            for (name, line, detail) in &file.shared {
                hit("rule:shared-hash-domain", name, *line, detail.clone());
            }
        }
        Ok(table)
    }

    pub(super) fn finish(
        &mut self,
        ledger: &Ledger,
        tree: &source::Disk,
        verify: bool,
        action: Option<&str>,
        hits: &mut Vec<RuleHit>,
        findings: &mut Vec<String>,
    ) -> Result<(), String> {
        let mut table = self.collect_hits(verify, action == Some("--list"), hits, findings)?;
        if verify && action != Some("--list") {
            let job = ledger.job("hash-domain").ok_or("missing hash-domain job")?;
            for row in &job.variants {
                if matches!(row.detector.as_str(), BARE | SHARED)
                    && !self.matched(&row.file, &row.detector, super::item(&row.symbol))
                {
                    findings.push(format!(
                        "helpers-ledger.toml: stale {} in {} for {}",
                        row.detector, row.file, row.symbol
                    ));
                }
            }
            for hit in hits.iter() {
                if !job.variants.iter().any(|row| {
                    hit.rule.strip_prefix("rule:") == Some(&row.detector)
                        && row.file == hit.file
                        && super::item(&row.symbol) == super::item(&hit.symbol)
                }) {
                    findings.push(format!(
                        "{}:{}: {}: {}",
                        hit.file, hit.line, hit.rule, hit.detail
                    ));
                }
            }
            table.push('\n');
            let readme = tree.read(README).map_err(|e| e.to_string())?;
            let (head, body) = readme.split_once(BEGIN).ok_or("missing registry start")?;
            let (_, tail) = body.split_once(END).ok_or("missing registry end")?;
            let updated = format!("{head}{table}{END}{tail}");
            if action == Some("--write-readme") && findings.is_empty() {
                std::fs::write(tree.root.join(Path::new(README)), updated)
                    .map_err(|e| format!("{README}: {e}"))?;
            } else if updated != readme {
                findings.push(format!("{README}: stale domain registry. Use --source-policy hash-domains --write-readme"));
            }
        }
        Ok(())
    }
}
