// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The walk over first-party Rust source, and the symbol index it builds.
//!
//! Packages are the directories under `crates/` and `bindings/` that hold a
//! `Cargo.toml`. Each package's library and binary roots (and its `build.rs`) are
//! parsed and their `mod` declarations followed, exactly as rustc would reach them,
//! so the module path of every item is the one callers write. So are its test,
//! bench and example targets — `tests/*.rs`, `tests/*/main.rs`, the same under
//! `benches/` and `examples/`, and every `[[test]]`, `[[bench]]` and `[[example]]`
//! path — each a crate of its own, named `<package>::test_crate::<target>` (or
//! `bench_crate`, `example_crate`): test-support code copied between two test
//! files is as much a second implementation as a helper copied between two
//! libraries. Their units are marked as not [`Unit::shipping`]. What the walk
//! never enters:
//!
//! * an item or module whose configuration requires `test` and every
//!   `#[test]` function — a test case is not a helper;
//! * from a library, binary or build script, a file under a `tests/`, `benches/`
//!   or `examples/` directory of its package, and from any root a file under
//!   `generated/` or outside its package, however it is reached.
//!
//! A file reached twice — a `tests/support/mod.rs` every test target declares, or
//! a library file a build script includes through `#[path]` — is one source: its
//! items are indexed under every path that reaches them, and fingerprinted once,
//! under the first.
//!
//! Every function, constant and static that survives becomes a [`Unit`] with its
//! fingerprints. Every named item becomes an index entry, and every `use` an alias,
//! so a ledger path such as `purrdf_iri::Iri::resolve` resolves through the
//! re-export to the item that defines it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};
use std::str::FromStr;

use proc_macro2::TokenStream;
use syn::spanned::Spanned;
use syn::visit::Visit;

use crate::normalize::{self, BodyPrint};

/// Directory names whose contents are never shipping source.
const EXCLUDED_DIRS: [&str; 4] = ["tests", "benches", "examples", "generated"];

/// The target directories whose crates the walk reads as test code, with the
/// path segment their crates are named under.
const TEST_TARGETS: [(&str, &str); 3] = [
    ("tests", "test_crate"),
    ("benches", "bench_crate"),
    ("examples", "example_crate"),
];

mod inventory;
mod manifest;
use inventory::Inventory;
pub(crate) use inventory::{Discovery, Disk, Memory, Tree};
use manifest::Manifest;

/// Each directory through which the file is loaded, and the configurations
/// that reach it. An explicit path can change the directory of child modules.
pub(crate) type FileScopes = BTreeMap<String, ModuleScope>;
type InspectSource<'a> =
    dyn FnMut(&str, &syn::File, Option<FileScopes>) -> Result<(), Discovery> + 'a;

/// What kind of unit a fingerprinted item is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnitKind {
    /// A function or method with a body.
    Function,
    /// A `const` or `static` item.
    Constant,
}

/// One fingerprinted item: of shipping source, or of a test, bench or example.
#[derive(Clone, Debug)]
pub(crate) struct Unit {
    /// Its resolved symbol path.
    pub(crate) symbol: String,
    /// Its own name (the last path segment).
    pub(crate) name: String,
    /// The package that defines it.
    pub(crate) package: String,
    /// The repo-relative file.
    pub(crate) file: String,
    /// The 1-based line of its name.
    pub(crate) line: usize,
    /// Function or constant.
    pub(crate) kind: UnitKind,
    /// A function body's fingerprints.
    pub(crate) print: Option<BodyPrint>,
    /// Every integer literal it holds, by value.
    pub(crate) constants: BTreeSet<u128>,
    /// The hex-digit tables it holds.
    pub(crate) tables: BTreeSet<&'static str>,
    /// Every string literal it holds, decoded, with its 1-based line.
    pub(crate) strings: Vec<(String, usize)>,
    /// Whether it is shipping source: reached from a library, binary or build
    /// script root rather than from a test, bench or example target.
    pub(crate) shipping: bool,
}

/// One named item in the index.
#[derive(Clone, Debug)]
pub(crate) struct Definition {
    /// The repo-relative file.
    pub(crate) file: String,
    /// The 1-based line of its name.
    pub(crate) line: usize,
    /// The package that defines it.
    pub(crate) package: String,
    /// The module it lives in (a method's module is its type's).
    pub(crate) module: String,
    /// Whether it carries documentation.
    pub(crate) documented: bool,
}

/// A `use` as written, resolved lazily once every module is known.
#[derive(Clone, Debug)]
struct Import {
    /// The module that holds the `use`.
    module: String,
    /// The imported path as written.
    target: Vec<String>,
}

/// An impl-block item whose symbol depends on where its self type is defined.
#[derive(Clone, Debug)]
struct Pending {
    module: String,
    self_type: Vec<String>,
    name: String,
    definition: Definition,
    unit: Option<usize>,
}

/// The walk's result.
#[derive(Debug, Default)]
pub(crate) struct Workspace {
    pub(crate) counts: inventory::Counts,
    /// Every fingerprinted unit, in walk order.
    pub(crate) units: Vec<Unit>,
    /// Every named item by symbol path.
    pub(crate) definitions: BTreeMap<String, Definition>,
    /// `module::name` introduced by a `use`, to what it names.
    imports: BTreeMap<String, Import>,
    /// Glob imports per module.
    globs: BTreeMap<String, Vec<Import>>,
    /// Plain type aliases whose targets need resolution during error inspection.
    error_type_aliases: BTreeMap<String, Import>,
    /// Every crate root ident the walk entered.
    pub(crate) crates: BTreeSet<String>,
    /// Files the walk could not parse (a hard failure for the caller).
    pub(crate) errors: Vec<String>,
    /// Every census rule hit over every first-party `.rs` file, tests,
    /// benches and examples included.
    pub(crate) rule_hits: Vec<crate::rules::RuleHit>,
    /// Literal-preserving identities of shipping source for capacity proofs.
    pub(crate) capacity_sources: BTreeMap<String, String>,
    /// Shipping constructor references and the frozen lexical owner's visibility domain.
    pub(crate) capacity_constructors: BTreeSet<String>,
    /// The error and inspection facts of shipping source.
    pub(crate) errors_seen: crate::error_inspection::Facts,
    pending: Vec<Pending>,
    /// Shipping files already examined for logical capacity panics.
    capacity_files: BTreeSet<String>,
    /// `(file, byte offset)` of every `impl` block and macro item already recorded as
    /// an error fact, so a module file reached from two roots counts once.
    error_items: BTreeSet<(String, usize)>,
    /// `(file, byte offset)` of every item already fingerprinted, so a file
    /// reached twice yields its units once.
    fingerprinted: BTreeSet<(String, usize)>,
}

impl Workspace {
    /// Walk every package under `crates/` and `bindings/` of `tree`.
    pub(crate) fn walk(tree: &dyn Tree) -> Result<Self, Discovery> {
        Self::inspect(tree, true, &mut |_, _, _| Ok(()))
    }

    pub(crate) fn inspect(
        tree: &dyn Tree,
        structural: bool,
        inspect: &mut InspectSource<'_>,
    ) -> Result<Self, Discovery> {
        let mut workspace = Self::default();
        for parent in ["crates", "bindings"] {
            let packages = if parent == "bindings" {
                tree.optional_directory(parent)?
            } else {
                tree.list(parent)?
            };
            for (name, is_dir) in packages {
                if !is_dir {
                    continue;
                }
                let dir = format!("{parent}/{name}");
                let entries = tree.list(&dir)?;
                if entries.iter().any(|(name, _)| name == "Cargo.toml") {
                    workspace.walk_package(tree, &dir, entries, structural, inspect)?;
                }
            }
        }
        workspace.settle();
        Ok(workspace)
    }

    fn walk_package(
        &mut self,
        tree: &dyn Tree,
        package_dir: &str,
        entries: Vec<(String, bool)>,
        structural: bool,
        inspect: &mut InspectSource<'_>,
    ) -> Result<(), Discovery> {
        let path = format!("{package_dir}/Cargo.toml");
        let Some(document) = manifest::read(&path, &tree.read_source(&path)?)? else {
            return Ok(());
        };
        let mut parsed = Inventory::default();
        parsed.collect(tree, package_dir, entries)?;
        let manifest = Manifest::roots(tree, package_dir, &path, &document, &parsed)?;
        let package = manifest.package;
        let mut origins = BTreeMap::new();
        for (roots, shipping) in [(manifest.shipping, true), (manifest.tests, false)] {
            for (ident, root) in roots {
                parsed.load(tree, &root)?;
                self.crates.insert(ident.clone());
                let mut context = Context {
                    tree,
                    package: &package,
                    package_dir,
                    shipping,
                    structural,
                    parsed: &mut parsed,
                    origins: &mut origins,
                    active: BTreeSet::new(),
                };
                let scope = ModuleScope::default();
                self.walk_file(&mut context, &root, &ident, &parent_dir(&root), &scope)?;
            }
        }
        self.counts.reads += parsed.counts.reads;
        self.counts.parses += parsed.counts.parses;
        for (path, source) in parsed.files() {
            inspect(path, &source.syntax, origins.remove(path))?;
            if !structural {
                continue;
            }
            let file = &source.syntax;
            self.rule_hits
                .extend(crate::rules::std_default_hasher(&package, path, file));
            self.rule_hits
                .extend(crate::rules::hex_rules(&package, path, file));
            self.rule_hits
                .extend(crate::rules::lex_rules(&package, path, file));
            self.rule_hits
                .extend(crate::structure::structure_rules(&package, path, file));
            if !is_excluded(package_dir, path) {
                self.rule_hits
                    .extend(crate::layout::layout_rules(&package, path, file));
            }
        }
        Ok(())
    }

    /// Keep `unit` unless its item was already fingerprinted through another path
    /// to the same file; its index in [`Self::units`] when kept.
    fn keep(&mut self, unit: Unit, offset: usize) -> Option<usize> {
        if self.fingerprinted.insert((unit.file.clone(), offset)) {
            self.units.push(unit);
            Some(self.units.len() - 1)
        } else {
            None
        }
    }

    fn walk_file(
        &mut self,
        context: &mut Context<'_>,
        file: &str,
        module: &str,
        directory: &str,
        enclosing: &ModuleScope,
    ) -> Result<(), Discovery> {
        let excluded = if context.shipping {
            is_excluded(context.package_dir, file)
        } else {
            is_outside_or_generated(context.package_dir, file)
        };
        if excluded {
            if context.shipping
                && !enclosing.test_only()
                && crate::capacity::frozen_owner_domain(context.package, module)
            {
                self.errors.push(format!(
                    "{file}: shipping frozen-owner module {module} is outside the audited source domain"
                ));
            }
            return Ok(());
        }
        // Only already inventoried test sources contribute paths to policy
        // checks. They supply no units, capacity checks or required roots.
        if enclosing.test_only() && !context.parsed.contains(file) {
            return Ok(());
        }
        if !context.active.insert(file.to_owned()) {
            return Err(Discovery::Invalid {
                path: file.into(),
                message: format!("cyclic module declaration at {module}"),
            });
        }
        let current = context.parsed.load(context.tree, file)?;
        let source = &current.text;
        let parsed = &current.syntax;
        // An empty set records a declared file whose inner attributes
        // contradict every incoming path. An unreferenced file has no entry.
        let origins = context.origins.entry(file.into()).or_default();
        let Some(scope) = enclosing.with_attrs(file, &parsed.attrs)? else {
            context.active.remove(file);
            return Ok(());
        };
        origins
            .entry(directory.into())
            .and_modify(|current| current.include(&scope))
            .or_insert_with(|| scope.clone());
        let place = Place {
            file,
            source,
            module,
            directory,
            explicit_base: &parent_dir(file),
            scope: &scope,
        };
        if context.structural
            && context.shipping
            && !scope.test_only()
            && self.capacity_files.insert(file.to_owned())
        {
            let tokens = TokenStream::from_str(source).map_err(|cause| Discovery::Lex {
                path: file.into(),
                cause,
            })?;
            self.capacity_sources
                .insert(file.to_owned(), normalize::literal_fingerprint(&tokens));
            if crate::capacity::references_constructor(tokens, parsed) {
                self.capacity_constructors.insert(file.to_owned());
            }
            self.rule_hits.extend(crate::capacity::check(
                context.package,
                file,
                source,
                parsed,
            ));
        }
        self.walk_items(context, &place, &parsed.items)?;
        context.active.remove(file);
        Ok(())
    }

    fn walk_items(
        &mut self,
        context: &mut Context<'_>,
        place: &Place<'_>,
        items: &[syn::Item],
    ) -> Result<(), Discovery> {
        // FrozenTerms' fields are visible to ir and its descendants. Pin that
        // entire shipping owner domain, including inline and #[path] modules,
        // so a new sibling writer cannot bypass the constructor-token closure.
        let test_only = place.scope.test_only();
        if !test_only
            && context.shipping
            && crate::capacity::frozen_owner_domain(context.package, place.module)
        {
            self.capacity_constructors.insert(place.file.to_owned());
        }
        for item in items {
            if let syn::Item::Mod(module) = item {
                self.walk_mod(context, place, module)?;
                continue;
            }
            if !context.structural || test_only {
                continue;
            }
            let Some(scope) = place.scope.production_item(place.file, item_attrs(item))? else {
                continue;
            };
            let place = &Place {
                scope: &scope,
                ..*place
            };
            match item {
                syn::Item::Fn(function) => {
                    let unit = self.function_unit(
                        context,
                        place,
                        &function.sig,
                        &function.block,
                        format!("{}::{}", place.module, function.sig.ident),
                    );
                    self.define(
                        context,
                        place,
                        &function.sig.ident,
                        &function.attrs,
                        place.module,
                    );
                    self.keep(
                        unit,
                        function.block.brace_token.span.join().byte_range().start,
                    );
                }
                syn::Item::Const(constant) => {
                    self.constant_unit(
                        context,
                        place,
                        &constant.ident,
                        &constant.expr,
                        &constant.attrs,
                    );
                }
                syn::Item::Static(item_static) => {
                    self.constant_unit(
                        context,
                        place,
                        &item_static.ident,
                        &item_static.expr,
                        &item_static.attrs,
                    );
                }
                syn::Item::Struct(item) => {
                    self.define(context, place, &item.ident, &item.attrs, place.module);
                }
                syn::Item::Enum(item) => {
                    self.define(context, place, &item.ident, &item.attrs, place.module);
                }
                syn::Item::Union(item) => {
                    self.define(context, place, &item.ident, &item.attrs, place.module);
                }
                syn::Item::Type(item) => {
                    self.define(context, place, &item.ident, &item.attrs, place.module);
                    if context.shipping
                        && item.generics.params.is_empty()
                        && let syn::Type::Path(owner) = item.ty.as_ref()
                        && owner.qself.is_none()
                        && owner
                            .path
                            .segments
                            .iter()
                            .all(|segment| segment.arguments.is_empty())
                    {
                        self.error_type_aliases
                            .entry(format!("{}::{}", place.module, item.ident))
                            .or_insert_with(|| Import {
                                module: place.module.to_owned(),
                                target: owner
                                    .path
                                    .segments
                                    .iter()
                                    .map(|s| s.ident.to_string())
                                    .collect(),
                            });
                    }
                }
                syn::Item::TraitAlias(item) => {
                    self.define(context, place, &item.ident, &item.attrs, place.module);
                }
                syn::Item::Trait(item) => self.walk_trait(context, place, item),
                syn::Item::Impl(item) => {
                    if context.shipping
                        && self.error_items.insert((
                            place.file.to_owned(),
                            item.impl_token.span.byte_range().start,
                        ))
                    {
                        self.errors_seen.impl_block(
                            context.package,
                            place.module,
                            place.file,
                            place.source,
                            item,
                        );
                    }
                    self.walk_impl(context, place, item);
                }
                syn::Item::Use(item) => self.record_use(place.module, &item.tree, &mut Vec::new()),
                syn::Item::Macro(item) => {
                    if context.shipping
                        && self.error_items.insert((
                            place.file.to_owned(),
                            item.mac.bang_token.span.byte_range().start,
                        ))
                    {
                        self.errors_seen.macro_item(
                            context.package,
                            place.module,
                            place.file,
                            place.source,
                            item,
                        );
                    }
                    if let Some(ident) = &item.ident {
                        let exported = item
                            .attrs
                            .iter()
                            .any(|attr| attr.path().is_ident("macro_export"));
                        let module = if exported {
                            place
                                .module
                                .split("::")
                                .next()
                                .unwrap_or(place.module)
                                .to_owned()
                        } else {
                            place.module.to_owned()
                        };
                        self.define(context, place, ident, &item.attrs, &module);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn walk_trait(&mut self, context: &Context<'_>, place: &Place<'_>, item: &syn::ItemTrait) {
        self.define(context, place, &item.ident, &item.attrs, place.module);
        let owner = format!("{}::{}", place.module, item.ident);
        for trait_item in &item.items {
            match trait_item {
                syn::TraitItem::Fn(method) if !place.scope.excludes(&method.attrs) => {
                    self.define(context, place, &method.sig.ident, &method.attrs, &owner);
                    if let Some(block) = &method.default {
                        let unit = self.function_unit(
                            context,
                            place,
                            &method.sig,
                            block,
                            format!("{owner}::{}", method.sig.ident),
                        );
                        self.keep(unit, block.brace_token.span.join().byte_range().start);
                    }
                }
                syn::TraitItem::Const(constant) if !place.scope.excludes(&constant.attrs) => {
                    self.define(context, place, &constant.ident, &constant.attrs, &owner);
                }
                _ => {}
            }
        }
    }

    fn walk_impl(&mut self, context: &Context<'_>, place: &Place<'_>, item: &syn::ItemImpl) {
        let self_type = match item.self_ty.as_ref() {
            syn::Type::Path(path) => path
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>(),
            _ => return,
        };
        for impl_item in &item.items {
            match impl_item {
                syn::ImplItem::Fn(method) if !place.scope.excludes(&method.attrs) => {
                    let unit = self.function_unit(
                        context,
                        place,
                        &method.sig,
                        &method.block,
                        String::new(),
                    );
                    let unit = self.keep(
                        unit,
                        method.block.brace_token.span.join().byte_range().start,
                    );
                    self.pending.push(Pending {
                        module: place.module.to_owned(),
                        self_type: self_type.clone(),
                        name: method.sig.ident.to_string(),
                        definition: self.definition(
                            context,
                            place,
                            &method.sig.ident,
                            &method.attrs,
                            "",
                        ),
                        unit,
                    });
                }
                syn::ImplItem::Const(constant) if !place.scope.excludes(&constant.attrs) => {
                    let mut unit = self.constant(context, place, &constant.ident, &constant.expr);
                    unit.symbol = String::new();
                    let unit = self.keep(unit, constant.ident.span().byte_range().start);
                    self.pending.push(Pending {
                        module: place.module.to_owned(),
                        self_type: self_type.clone(),
                        name: constant.ident.to_string(),
                        definition: self.definition(
                            context,
                            place,
                            &constant.ident,
                            &constant.attrs,
                            "",
                        ),
                        unit,
                    });
                }
                _ => {}
            }
        }
    }

    fn walk_mod(
        &mut self,
        context: &mut Context<'_>,
        place: &Place<'_>,
        item: &syn::ItemMod,
    ) -> Result<(), Discovery> {
        let paths =
            place
                .scope
                .module_paths(place.directory, place.explicit_base, item, place.file)?;
        if paths.iter().any(|path| !path.scope.test_only()) {
            self.define(context, place, &item.ident, &item.attrs, place.module);
        }
        let module = format!("{}::{}", place.module, item.ident);
        for ModulePath {
            directory: child_directory,
            explicit,
            scope,
        } in paths
        {
            if let Some((_, items)) = &item.content {
                let inner = Place {
                    file: place.file,
                    source: place.source,
                    module: &module,
                    directory: &child_directory,
                    explicit_base: &child_directory,
                    scope: &scope,
                };
                self.walk_items(context, &inner, items)?;
                continue;
            }
            let (file, directory) = if explicit {
                let file = child_directory;
                let directory = parent_dir(&file);
                (file, directory)
            } else {
                let flat = format!("{child_directory}.rs");
                let nested = format!("{child_directory}/mod.rs");
                if scope.test_only() {
                    if context.parsed.contains(&flat) {
                        (flat, child_directory)
                    } else {
                        (nested, child_directory)
                    }
                } else if context.parsed.available(context.tree, &flat)? {
                    if context.parsed.available(context.tree, &nested)? {
                        return Err(Discovery::Invalid {
                            path: place.file.into(),
                            message: format!(
                                "ambiguous module {module} has both {flat} and {nested}"
                            ),
                        });
                    }
                    (flat, child_directory)
                } else {
                    (nested, child_directory)
                }
            };
            self.walk_file(context, &file, &module, &directory, &scope)?;
        }
        Ok(())
    }

    fn record_use(&mut self, module: &str, tree: &syn::UseTree, prefix: &mut Vec<String>) {
        match tree {
            syn::UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                self.record_use(module, &path.tree, prefix);
                prefix.pop();
            }
            syn::UseTree::Name(name) => {
                let ident = name.ident.to_string();
                if ident == "self" {
                    if let Some(last) = prefix.last() {
                        self.import(module, last, prefix.clone());
                    }
                } else {
                    let mut target = prefix.clone();
                    target.push(ident.clone());
                    self.import(module, &ident, target);
                }
            }
            syn::UseTree::Rename(rename) => {
                let mut target = prefix.clone();
                let ident = rename.ident.to_string();
                if ident != "self" {
                    target.push(ident);
                }
                self.import(module, &rename.rename.to_string(), target);
            }
            syn::UseTree::Glob(_) => {
                self.globs
                    .entry(module.to_owned())
                    .or_default()
                    .push(Import {
                        module: module.to_owned(),
                        target: prefix.clone(),
                    });
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.record_use(module, item, prefix);
                }
            }
        }
    }

    fn import(&mut self, module: &str, name: &str, target: Vec<String>) {
        if name == "_" {
            return;
        }
        self.imports
            .entry(format!("{module}::{name}"))
            .or_insert_with(|| Import {
                module: module.to_owned(),
                target,
            });
    }

    fn definition(
        &self,
        context: &Context<'_>,
        place: &Place<'_>,
        ident: &syn::Ident,
        attrs: &[syn::Attribute],
        module: &str,
    ) -> Definition {
        Definition {
            file: place.file.to_owned(),
            line: ident.span().start().line,
            package: context.package.to_owned(),
            module: module.to_owned(),
            documented: attrs.iter().any(|attr| attr.path().is_ident("doc")),
        }
    }

    fn define(
        &mut self,
        context: &Context<'_>,
        place: &Place<'_>,
        ident: &syn::Ident,
        attrs: &[syn::Attribute],
        module: &str,
    ) {
        let definition = self.definition(context, place, ident, attrs, module);
        self.definitions
            .entry(format!("{module}::{ident}"))
            .or_insert(definition);
    }

    fn function_unit(
        &self,
        context: &Context<'_>,
        place: &Place<'_>,
        signature: &syn::Signature,
        block: &syn::Block,
        symbol: String,
    ) -> Unit {
        let body = relex(place.source, block.brace_token.span.join(), true);
        let mut params = ParamNames::default();
        for input in &signature.inputs {
            params.visit_fn_arg(input);
        }
        let mut constants = BTreeSet::new();
        let mut tables = BTreeSet::new();
        normalize::integer_constants(&body, &mut constants);
        normalize::hex_tables(&body, &mut tables);
        let strings = absolute_lines(&body, block.brace_token.span.join().start().line);
        Unit {
            symbol,
            name: signature.ident.to_string(),
            package: context.package.to_owned(),
            file: place.file.to_owned(),
            line: signature.ident.span().start().line,
            kind: UnitKind::Function,
            print: Some(normalize::body_print(&body, &params.0)),
            constants,
            tables,
            strings,
            shipping: context.shipping,
        }
    }

    fn constant(
        &self,
        context: &Context<'_>,
        place: &Place<'_>,
        ident: &syn::Ident,
        expr: &syn::Expr,
    ) -> Unit {
        let tokens = relex(place.source, expr.span(), false);
        let mut constants = BTreeSet::new();
        let mut tables = BTreeSet::new();
        normalize::integer_constants(&tokens, &mut constants);
        normalize::hex_tables(&tokens, &mut tables);
        let strings = absolute_lines(&tokens, expr.span().start().line);
        Unit {
            symbol: format!("{}::{ident}", place.module),
            name: ident.to_string(),
            package: context.package.to_owned(),
            file: place.file.to_owned(),
            line: ident.span().start().line,
            kind: UnitKind::Constant,
            print: None,
            constants,
            tables,
            strings,
            shipping: context.shipping,
        }
    }

    fn constant_unit(
        &mut self,
        context: &Context<'_>,
        place: &Place<'_>,
        ident: &syn::Ident,
        expr: &syn::Expr,
        attrs: &[syn::Attribute],
    ) {
        let unit = self.constant(context, place, ident, expr);
        self.define(context, place, ident, attrs, place.module);
        self.keep(unit, ident.span().byte_range().start);
    }

    /// Place every impl item under its self type's defining module.
    fn settle(&mut self) {
        for pending in std::mem::take(&mut self.pending) {
            let owner = self
                .resolve_written(&pending.module, &pending.self_type)
                .unwrap_or_else(|| {
                    format!(
                        "{}::{}",
                        pending.module,
                        pending.self_type.last().map_or("_", String::as_str)
                    )
                });
            let symbol = format!("{owner}::{}", pending.name);
            let mut definition = pending.definition;
            definition.module.clone_from(&owner);
            self.definitions.entry(symbol.clone()).or_insert(definition);
            if let Some(index) = pending.unit {
                self.units[index].symbol = symbol;
            }
        }
    }

    /// Resolve a path as written inside `module` to a defined symbol.
    fn resolve_written(&self, module: &str, written: &[String]) -> Option<String> {
        let absolute = self.absolutise(module, written)?;
        self.resolve(&absolute)
    }

    /// Whether some first-party `use` names the absolute `path` of another
    /// package. The compiler resolves that `use`, so the item exists.
    pub(crate) fn imports_external(&self, path: &str) -> bool {
        self.imports.values().any(|import| {
            self.absolutise(&import.module, &import.target)
                .is_some_and(|target| target == path)
        })
    }

    /// Resolve an error type or argument, following plain type aliases.
    pub(crate) fn resolve_error_path(&self, module: &str, written: &[String]) -> Option<String> {
        let mut resolved = self.error_path_binding(module, written)?;
        let mut visited = BTreeSet::new();
        while let Some(alias) = self.error_type_aliases.get(&resolved) {
            if !visited.insert(resolved) {
                return None;
            }
            resolved = self.error_path_binding(&alias.module, &alias.target)?;
        }
        Some(resolved)
    }

    fn error_path_binding(&self, module: &str, written: &[String]) -> Option<String> {
        let absolute = self.absolutise(module, written)?;
        self.resolve(&absolute)
            .or_else(|| self.resolve(&format!("{module}::{}", written.join("::"))))
            .or_else(|| {
                let known = if let Some((root, _)) = absolute.split_once("::") {
                    matches!(root, "std" | "core" | "alloc")
                } else {
                    matches!(
                        absolute.as_str(),
                        "bool"
                            | "char"
                            | "str"
                            | "u8"
                            | "u16"
                            | "u32"
                            | "u64"
                            | "u128"
                            | "usize"
                            | "i8"
                            | "i16"
                            | "i32"
                            | "i64"
                            | "i128"
                            | "isize"
                            | "f32"
                            | "f64"
                    )
                };
                known.then_some(absolute)
            })
    }

    /// Resolve an error type, retaining the written qualification for a type
    /// defined by an item macro whose generated declaration is absent.
    pub(crate) fn error_owner(&self, module: &str, written: &[String]) -> Option<String> {
        self.resolve_error_path(module, written)
            .or_else(|| match written.first()?.as_str() {
                "crate" | "self" | "super" => self.absolutise(module, written),
                first if self.crates.contains(first) => self.absolutise(module, written),
                _ => Some(format!("{module}::{}", written.join("::"))),
            })
    }

    /// The absolute form of a path written inside `module`.
    fn absolutise(&self, module: &str, written: &[String]) -> Option<String> {
        let (first, rest) = written.split_first()?;
        let crate_root = module.split("::").next().unwrap_or(module);
        let mut base: Vec<String> = match first.as_str() {
            "crate" => vec![crate_root.to_owned()],
            "self" => module.split("::").map(str::to_owned).collect(),
            "super" => {
                let mut parts: Vec<String> = module.split("::").map(str::to_owned).collect();
                parts.pop();
                parts
            }
            _ => {
                let local = format!("{module}::{first}");
                if self.definitions.contains_key(&local) || self.imports.contains_key(&local) {
                    module
                        .split("::")
                        .map(str::to_owned)
                        .chain([first.clone()])
                        .collect()
                } else {
                    vec![first.clone()]
                }
            }
        };
        for segment in rest {
            if segment == "super" {
                base.pop();
            } else {
                base.push(segment.clone());
            }
        }
        Some(base.join("::"))
    }

    /// Resolve `path` (absolute) to a defined symbol, following `use` aliases.
    ///
    /// A breadth-first walk over rewritten candidates with a visited set, so a
    /// glob cycle (`use super::*` both ways) costs one visit per distinct path.
    pub(crate) fn resolve(&self, path: &str) -> Option<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        queue.push_back(path.to_owned());
        while let Some(candidate) = queue.pop_front() {
            if self.definitions.contains_key(&candidate) {
                return Some(candidate);
            }
            if !seen.insert(candidate.clone()) || seen.len() > 4096 {
                continue;
            }
            let segments: Vec<&str> = candidate.split("::").collect();
            for split in (1..=segments.len()).rev() {
                let prefix = segments[..split].join("::");
                let rest = &segments[split..];
                if let Some(import) = self.imports.get(&prefix)
                    && let Some(target) = self.absolutise(&import.module, &import.target)
                    && target != prefix
                {
                    queue.push_back(join_path(&target, rest));
                }
                if split < segments.len()
                    && let Some(globs) = self.globs.get(&prefix)
                {
                    for glob in globs {
                        if let Some(target) = self.absolutise(&glob.module, &glob.target)
                            && target != prefix
                        {
                            queue.push_back(join_path(&target, rest));
                        }
                    }
                }
            }
        }
        None
    }
}

fn join_path(base: &str, rest: &[&str]) -> String {
    if rest.is_empty() {
        base.to_owned()
    } else {
        format!("{base}::{}", rest.join("::"))
    }
}

/// Which package is being walked, and from which kind of root.
struct Context<'a> {
    structural: bool,
    tree: &'a dyn Tree,
    package: &'a str,
    package_dir: &'a str,
    /// A library, binary or build-script root, not a test, bench or example.
    shipping: bool,
    /// Every `.rs` file of the package, by path: its text and syntax tree.
    parsed: &'a mut Inventory,
    origins: &'a mut BTreeMap<String, FileScopes>,
    active: BTreeSet<String>,
}

/// Where in the source the walk is.
struct Place<'a> {
    file: &'a str,
    source: &'a str,
    module: &'a str,
    scope: &'a ModuleScope,
    /// The directory a child `mod x;` of this module is looked up in.
    directory: &'a str,
    /// Explicit paths use the physical file parent except inside inline modules.
    explicit_base: &'a str,
}

/// Every name a parameter pattern binds.
#[derive(Default)]
struct ParamNames(BTreeSet<String>);

impl<'ast> Visit<'ast> for ParamNames {
    fn visit_pat_ident(&mut self, pat: &'ast syn::PatIdent) {
        self.0.insert(pat.ident.to_string());
        syn::visit::visit_pat_ident(self, pat);
    }

    fn visit_type(&mut self, _: &'ast syn::Type) {}
}

/// Re-lex the source a span covers. With `strip_braces`, the span is a braced
/// block and only its contents are returned.
pub(crate) fn relex(source: &str, span: proc_macro2::Span, strip_braces: bool) -> TokenStream {
    let range = span.byte_range();
    let (start, end) = if strip_braces {
        (range.start + 1, range.end.saturating_sub(1))
    } else {
        (range.start, range.end)
    };
    source
        .get(start..end.max(start))
        .and_then(|slice| TokenStream::from_str(slice).ok())
        .unwrap_or_default()
}

/// The string literals of a re-lexed stream whose first line is `first_line` of
/// its file, each carrying its line in the file.
fn absolute_lines(stream: &TokenStream, first_line: usize) -> Vec<(String, usize)> {
    let mut strings = Vec::new();
    normalize::string_literals(stream, &mut strings);
    for (_, line) in &mut strings {
        *line += first_line.saturating_sub(1);
    }
    strings
}

pub(crate) fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::ExternCrate(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::ForeignMod(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::TraitAlias(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Union(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        _ => &[],
    }
}

/// Whether this is a test or the item's configuration requires `cfg(test)`.
pub(crate) fn is_test_only(attrs: &[syn::Attribute]) -> bool {
    if attrs.iter().any(|attr| attr.path().is_ident("test")) || helper_census::is_cfg_test(attrs) {
        return true;
    }
    // An unrecognised attribute cannot exempt an item from inspection.
    // Module discovery reports invalid configuration with its source path.
    ItemConfig::parse(attrs).is_ok_and(|config| {
        if config.conditions.is_empty() {
            return false;
        }
        let guard = Predicate::Group {
            all: true,
            terms: config.conditions,
        };
        let possible = |test| guard.can_be(true, &mut BTreeMap::from([("test", test)]));
        !possible(false) && possible(true)
    })
}

type Attributes = syn::punctuated::Punctuated<syn::Meta, syn::Token![,]>;

/// Each explicit module file needs all its enclosing conditions. The
/// conventional file is reachable if every explicit choice can be off at
/// once. Keep the decisions independent of the host running the census.
#[derive(Clone, PartialEq, Eq)]
enum Predicate {
    Constant(bool),
    Flag(String),
    Not(Box<Self>),
    Group { all: bool, terms: Vec<Self> },
}

impl syn::parse::Parse for Predicate {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        if input.peek(syn::LitBool) {
            return Ok(Self::Constant(input.parse::<syn::LitBool>()?.value));
        }
        let meta = &input.parse::<syn::Meta>()?;
        let Some(name) = meta.path().get_ident() else {
            return Err(syn::Error::new_spanned(
                meta,
                "expected a configuration key",
            ));
        };
        match meta {
            syn::Meta::Path(_) => Ok(Self::Flag(name.to_string())),
            syn::Meta::NameValue(pair) => {
                let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(value),
                    ..
                }) = &pair.value
                else {
                    return Err(syn::Error::new_spanned(
                        meta,
                        "expected a configuration string",
                    ));
                };
                Ok(Self::Flag(format!("{name}={}", value.value())))
            }
            syn::Meta::List(list) if name == "all" || name == "any" || name == "not" => {
                let children = list.parse_args_with(
                    syn::punctuated::Punctuated::<Self, syn::Token![,]>::parse_terminated,
                )?;
                if name == "not" {
                    let mut children = children.into_iter();
                    if let (Some(child), None) = (children.next(), children.next()) {
                        return Ok(Self::Not(Box::new(child)));
                    }
                    return Err(syn::Error::new_spanned(
                        meta,
                        "expected one negated predicate",
                    ));
                }
                Ok(Self::Group {
                    all: name == "all",
                    terms: children.into_iter().collect(),
                })
            }
            syn::Meta::List(list) => Ok(Self::Flag(format!("{name}({})", list.tokens))),
        }
    }
}

impl Predicate {
    /// Return an undecided flag only when no other term settles the result.
    fn evaluate<'a>(&'a self, flags: &BTreeMap<&str, bool>) -> Result<bool, &'a str> {
        match self {
            Self::Constant(value) => Ok(*value),
            Self::Flag(name) => flags.get(name.as_str()).copied().ok_or(name.as_str()),
            Self::Not(child) => child.evaluate(flags).map(|value| !value),
            Self::Group { all, terms } => {
                let mut result = Ok(*all);
                for term in terms {
                    match term.evaluate(flags) {
                        Ok(value) if value != *all => return Ok(value),
                        Err(flag) => result = Err(flag),
                        Ok(_) => {}
                    }
                }
                result
            }
        }
    }

    fn can_be<'a>(&'a self, expected: bool, flags: &mut BTreeMap<&'a str, bool>) -> bool {
        match self.evaluate(flags) {
            Ok(value) => value == expected,
            Err(flag) => {
                let possible = [true, false].into_iter().any(|value| {
                    flags.insert(flag, value);
                    self.can_be(expected, flags)
                });
                flags.remove(flag);
                possible
            }
        }
    }
}

#[derive(Default)]
struct ItemConfig {
    conditions: Vec<Predicate>,
    explicit: Vec<(String, Predicate)>,
}

impl ItemConfig {
    fn parse(attrs: &[syn::Attribute]) -> syn::Result<Self> {
        let mut config = Self::default();
        for attr in attrs {
            config.record(&attr.meta, &mut Vec::new())?;
        }
        Ok(config)
    }

    fn record(&mut self, meta: &syn::Meta, enclosing: &mut Vec<Predicate>) -> syn::Result<()> {
        if meta.path().is_ident("path") {
            let syn::Meta::NameValue(pair) = meta else {
                return Err(syn::Error::new_spanned(
                    meta,
                    "expected a literal module path",
                ));
            };
            let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(text),
                ..
            }) = &pair.value
            else {
                return Err(syn::Error::new_spanned(
                    meta,
                    "expected a literal module path",
                ));
            };
            let when = Predicate::Group {
                all: true,
                terms: enclosing.clone(),
            };
            self.explicit.push((text.value(), when));
        } else if let syn::Meta::List(list) = meta {
            if list.path.is_ident("cfg") {
                // A conditional cfg only constrains the module when every
                // enclosing cfg_attr is active.
                let condition = list.parse_args_with(|input: syn::parse::ParseStream<'_>| {
                    let predicate = input.parse::<Predicate>()?;
                    input.parse::<Option<syn::Token![,]>>()?;
                    Ok(predicate)
                })?;
                self.conditions.push(if enclosing.is_empty() {
                    condition
                } else {
                    Predicate::Group {
                        all: false,
                        terms: vec![
                            Predicate::Not(Box::new(Predicate::Group {
                                all: true,
                                terms: enclosing.clone(),
                            })),
                            condition,
                        ],
                    }
                });
            } else if list.path.is_ident("cfg_attr") {
                let (condition, attributes) =
                    list.parse_args_with(|input: syn::parse::ParseStream<'_>| {
                        let predicate = input.parse::<Predicate>()?;
                        input.parse::<syn::Token![,]>()?;
                        Ok((predicate, Attributes::parse_terminated(input)?))
                    })?;
                enclosing.push(condition);
                for member in attributes {
                    self.record(&member, enclosing)?;
                }
                enclosing.pop();
            }
        }
        Ok(())
    }
}

/// The configurations in which the selected path and all its parents exist.
#[derive(Clone)]
pub(crate) struct ModuleScope(Predicate);

impl Default for ModuleScope {
    fn default() -> Self {
        Self(Predicate::Constant(true))
    }
}

pub(crate) struct ModulePath {
    pub(crate) directory: String,
    pub(crate) explicit: bool,
    pub(crate) scope: ModuleScope,
}

impl ModuleScope {
    fn include(&mut self, other: &Self) {
        if self.0 == other.0 || matches!(self.0, Predicate::Constant(true)) {
            return;
        }
        if matches!(other.0, Predicate::Constant(true)) {
            self.0 = Predicate::Constant(true);
        } else if let Predicate::Group { all: false, terms } = &mut self.0 {
            terms.push(other.0.clone());
        } else {
            self.0 = Predicate::Group {
                all: false,
                terms: vec![self.0.clone(), other.0.clone()],
            };
        }
    }

    pub(crate) fn test_only(&self) -> bool {
        if let Predicate::Constant(value) = &self.0 {
            return !value;
        }
        !self.0.can_be(true, &mut BTreeMap::from([("test", false)]))
    }

    fn restrict(&self, mut terms: Vec<Predicate>) -> Option<Self> {
        if terms.is_empty() {
            return Some(self.clone());
        }
        terms.push(self.0.clone());
        let guard = Predicate::Group { all: true, terms };
        guard
            .can_be(true, &mut BTreeMap::new())
            .then_some(Self(guard))
    }

    pub(crate) fn with_attrs(
        &self,
        file: &str,
        attrs: &[syn::Attribute],
    ) -> Result<Option<Self>, Discovery> {
        let config = ItemConfig::parse(attrs).map_err(|cause| Discovery::Syntax {
            path: file.into(),
            cause,
        })?;
        Ok(self.restrict(config.conditions))
    }

    /// Intersect a non-module item with its owner before classifying it.
    pub(crate) fn production_item(
        &self,
        file: &str,
        attrs: &[syn::Attribute],
    ) -> Result<Option<Self>, Discovery> {
        if attrs.iter().any(|attr| attr.path().is_ident("test")) {
            return Ok(None);
        }
        Ok(self
            .with_attrs(file, attrs)?
            .filter(|scope| !scope.test_only()))
    }

    /// Retain an unrecognised associated item for inspection.
    pub(crate) fn excludes(&self, attrs: &[syn::Attribute]) -> bool {
        attrs.iter().any(|attr| attr.path().is_ident("test"))
            || ItemConfig::parse(attrs).is_ok_and(|config| {
                self.restrict(config.conditions)
                    .is_none_or(|scope| scope.test_only())
            })
    }

    /// Resolve each reachable path under the guard that selects it. Several
    /// alternatives can select one file. The default requires all to be off.
    pub(crate) fn module_paths(
        &self,
        base: &str,
        explicit_base: &str,
        item: &syn::ItemMod,
        file: &str,
    ) -> Result<Vec<ModulePath>, Discovery> {
        let config = ItemConfig::parse(&item.attrs).map_err(|cause| Discovery::Syntax {
            path: file.into(),
            cause,
        })?;
        let Some(parent) = self.restrict(config.conditions) else {
            return Ok(Vec::new());
        };
        let mut choices = BTreeMap::<String, Vec<Predicate>>::new();
        let mut conventional = Vec::new();
        for (path, when) in config.explicit {
            conventional.push(Predicate::Not(Box::new(when.clone())));
            choices.entry(path).or_default().push(when);
        }
        let mut paths = Vec::new();
        if let Some(scope) = parent.restrict(conventional) {
            let name = item.ident.to_string();
            let directory = name.strip_prefix("r#").unwrap_or(&name);
            paths.push(ModulePath {
                directory: join_normalised(base, directory)?,
                explicit: false,
                scope,
            });
        }
        let root = if item.content.is_some() {
            base
        } else {
            explicit_base
        };
        for (path, terms) in choices {
            if let Some(scope) = parent.restrict(vec![Predicate::Group { all: false, terms }]) {
                paths.push(ModulePath {
                    directory: join_normalised(root, &path)?,
                    explicit: true,
                    scope,
                });
            }
        }
        Ok(paths)
    }
}

fn parent_dir(file: &str) -> String {
    file.rsplit_once('/')
        .map_or_else(String::new, |(parent, _)| parent.to_owned())
}

/// `base/relative` with `.` and `..` folded.
pub(crate) fn join_normalised(base: &str, relative: &str) -> Result<String, Discovery> {
    let invalid = || Discovery::Invalid {
        path: format!("{base}/{relative}"),
        message: "expected a workspace-relative path".into(),
    };
    let mut parts = Vec::new();
    for component in Path::new(base)
        .components()
        .chain(Path::new(relative).components())
    {
        match component {
            Component::Normal(part) => parts.push(part.to_str().ok_or_else(invalid)?),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop().ok_or_else(invalid)?;
            }
            Component::Prefix(_) | Component::RootDir => return Err(invalid()),
        }
    }
    Ok(parts.join("/"))
}

/// Whether `file` sits in a directory of its package that never holds shipping
/// source, or outside the package altogether.
fn is_excluded(package_dir: &str, file: &str) -> bool {
    let Some(inside) = file
        .strip_prefix(package_dir)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return true;
    };
    let mut components: Vec<&str> = inside.split('/').collect();
    components.pop();
    components
        .iter()
        .any(|directory| EXCLUDED_DIRS.contains(directory))
}

/// Whether `file` sits outside its package or under one of its `generated/`
/// directories: what a test, bench or example target never reads as its own.
fn is_outside_or_generated(package_dir: &str, file: &str) -> bool {
    let Some(inside) = file
        .strip_prefix(package_dir)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return true;
    };
    let mut components: Vec<&str> = inside.split('/').collect();
    components.pop();
    components.contains(&"generated")
}

#[cfg(test)]
mod tests {
    use super::{Memory, Workspace, is_excluded, join_normalised};

    /// Inline paths resolve under the module directory. An active file
    /// cannot include itself, while disabled binary roots stay unreachable.
    #[test]
    fn explicit_roots_keep_their_directory_and_active_chain() {
        let mut tree = Memory::default();
        for (path, text) in [
            (
                "Cargo.toml",
                "[package]\nname='demo'\nautobins=false\n[lib]\npath='src/root.inc'\n[[test]]\nname='special'\npath='tests/one.rs'\n[[test]]\nname='second'\npath='tests/one.rs'\n[[example]]\nname='demo'\npath='tests/check.rs'",
            ),
            ("tests/one.rs", "pub fn shared() {}"),
            ("tests/check.rs", "pub fn probe() {}"),
            (
                "src/root.inc",
                "mod outer { #[path=\"alt.rs\"] mod inner; }",
            ),
            ("src/outer/alt.rs", "pub fn selected() {}"),
            (
                "src/unix.rs",
                r#"#[cfg_attr(not(unix), path="missing.rs")] mod alt;"#,
            ),
            (
                "src/portable.rs",
                r#"#[cfg_attr(unix, path="missing.rs")] mod alt;"#,
            ),
            ("src/portable/alt.rs", "pub fn portable() {}"),
            (
                "src/guarded.rs",
                r#"#![cfg(unix)] #[cfg_attr(not(unix), path="missing.rs")] mod alt;"#,
            ),
            ("src/guarded/alt.rs", "pub fn guarded() {}"),
            ("src/alt.rs", "pub fn decoy() {}"),
            ("src/bin/unbuilt.rs", "mod absent;"),
        ] {
            tree.files
                .insert(format!("crates/example/{path}"), text.into());
        }
        let found = Workspace::walk(&tree).expect("explicit root");
        assert!(found.resolve("demo::outer::inner::selected").is_some());
        for target in ["special", "second"] {
            assert!(
                found
                    .resolve(&format!("demo::test_crate::{target}::shared"))
                    .is_some()
            );
        }
        assert!(!found.crates.contains("demo::test_crate::one"));
        assert!(found.resolve("demo::test_crate::check::probe").is_some());
        assert!(found.resolve("demo::example_crate::demo::probe").is_some());
        for module in [
            r#"#[cfg(unix)] mod outer { #[cfg_attr(not(unix), path="missing.rs")] mod alt; }"#,
            r#"#[cfg_attr(unix, path="unix.rs")] mod portable;"#,
            "mod guarded;",
            r#"#[cfg_attr(all(false), path="missing.rs")] mod alt;"#,
            r#"#[cfg_attr(true, path="outer/alt.rs")] mod other;"#,
            r#"#[cfg(unix)] #[cfg_attr(not(unix), path="missing.rs")] mod alt;"#,
            r#"#[cfg_attr(unix, path="outer/alt.rs")] #[cfg(unix)] mod other;"#,
            r#"#[cfg_attr(unix, cfg(false), path="missing.rs")] mod alt;"#,
            "#[cfg(false)] mod missing;",
            r#"#[cfg_attr(unix, cfg_attr(not(unix), path="missing.rs"))] mod alt;"#,
            r#"#[cfg_attr(all(unix, target_pointer_width="64"), cfg_attr(not(unix), path="missing.rs"))] mod alt;"#,
            r#"#[cfg_attr(any(unix, windows), cfg_attr(not(any(windows, unix)), path="missing.rs"))] mod alt;"#,
            r#"#[cfg_attr(unix, cfg_attr(unix, path="alt.rs"))] #[cfg_attr(not(unix), path="outer/alt.rs")] mod other;"#,
            "#[cfg_attr(any(),path=\"missing.rs\")] mod alt;",
            "#[cfg_attr(all(),path=\"outer/alt.rs\")] mod alt;",
            "#[cfg_attr(unix,path=\"outer/alt.rs\")] mod alt;",
            "#[cfg_attr(unix,path=\"alt.rs\")] #[cfg_attr(not(unix),path=\"outer/alt.rs\")] mod other;",
        ] {
            tree.files
                .insert("crates/example/src/root.inc".into(), module.into());
            Workspace::walk(&tree).expect("all selectable paths exist");
        }
        tree.files.insert(
            "crates/example/src/root.inc".into(),
            r#"#[cfg_attr(unix, cfg_attr(target_pointer_width="64", path="alt.rs"), cfg_attr(not(target_pointer_width="64"), path="outer/alt.rs"))] mod platform;"#.into(),
        );
        assert!(
            Workspace::walk(&tree)
                .expect_err("non-Unix branch needs its module")
                .to_string()
                .contains("platform")
        );
        tree.files
            .insert("crates/example/src/platform.rs".into(), String::new());
        Workspace::walk(&tree).expect("non-Unix module present");
        for (module, expected) in [
            (
                r#"#[cfg(unix)] mod outer { #[cfg_attr(unix, path="missing.rs")] mod alt; }"#,
                "missing.rs",
            ),
            (
                r#"#[cfg_attr(all(true),path="missing.rs")] mod alt;"#,
                "missing.rs",
            ),
            (
                r#"#[cfg(unix)] #[cfg_attr(unix,path="missing.rs")] mod alt;"#,
                "missing.rs",
            ),
            (
                r#"#[cfg_attr(unix, cfg_attr(target_pointer_width="64",path="missing.rs"))] mod platform;"#,
                "missing.rs",
            ),
            (
                "#[cfg_attr(all(), path=\"missing.rs\")] mod alt;",
                "missing.rs",
            ),
            ("mod alt;", "ambiguous"),
        ] {
            tree.files
                .insert("crates/example/src/root.inc".into(), module.into());
            tree.files
                .insert("crates/example/src/alt/mod.rs".into(), String::new());
            assert!(
                Workspace::walk(&tree)
                    .expect_err("uncertain source")
                    .to_string()
                    .contains(expected)
            );
        }
        tree.files.insert(
            "crates/example/src/root.inc".into(),
            "#[path=\"root.inc\"] mod cycle;".into(),
        );
        assert!(
            Workspace::walk(&tree)
                .expect_err("cycle")
                .to_string()
                .contains("cyclic module")
        );
    }

    /// A missing optional directory is legal. A file in its place, a
    /// missing explicit target or a failed source read blocks every report.
    #[test]
    fn incomplete_inventory_has_a_path_and_native_cause() {
        use super::Discovery;
        use std::io::ErrorKind;

        let mut tree = Memory::default();
        let manifest = "crates/demo/Cargo.toml";
        let base = "[package]\nname = 'demo'\n";
        tree.files.insert(manifest.into(), base.into());
        tree.files.insert(
            "bindings/virtual/Cargo.toml".into(),
            "[workspace]\nmembers=[]".into(),
        );
        tree.files
            .insert("crates/demo/src/lib.rs".into(), "pub fn value() {}".into());
        Workspace::walk(&tree).expect("library alone");
        let bin = "crates/demo/src/bin/target/main.rs";
        tree.files.insert(bin.into(), "mod absent;".into());
        assert!(
            Workspace::walk(&tree)
                .expect_err("target is a binary name")
                .to_string()
                .contains("absent")
        );
        tree.files.insert(bin.into(), "fn main(){}".into());
        assert!(
            Workspace::walk(&tree)
                .expect("named binary")
                .crates
                .contains("target")
        );
        for section in ["[lib]", "[[example]]", "[[bench]]", "[[test]]", "[[bin]]"] {
            tree.files.insert(
                manifest.into(),
                format!("{base}{section}\nname='demo'\npath='missing.rs' # required"),
            );
            assert!(
                matches!(Workspace::walk(&tree),Err(Discovery::Io{path,cause,..}) if path.ends_with("crates/demo/missing.rs") && cause.kind()==ErrorKind::NotFound)
            );
        }
        tree.files
            .insert(manifest.into(), format!("{base}[[example]]\nname='demo'"));
        tree.files.insert(
            "crates/demo/examples/demo/main.rs".into(),
            "fn main() {}".into(),
        );
        let workspace = Workspace::walk(&tree).expect("directory example");
        assert!(workspace.crates.contains("demo::example_crate::demo"));
        tree.files
            .insert("crates/demo/src/bin".into(), String::new());
        assert!(
            matches!(Workspace::walk(&tree),Err(Discovery::Io{path,cause,..}) if path.ends_with("src/bin") && cause.kind()==ErrorKind::NotADirectory)
        );
    }

    fn workspace(files: &[(&str, &str)]) -> Workspace {
        let memory = Memory {
            files: files
                .iter()
                .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
                .collect(),
        };
        let walked = Workspace::walk(&memory).expect("valid fixture");
        assert!(walked.errors.is_empty(), "{:?}", walked.errors);
        walked
    }

    #[test]
    fn modules_resolve_through_reexports_and_impls_land_on_their_type() {
        let walked = workspace(&[
            ("crates/a/Cargo.toml", "[package]\nname = \"demo-a\"\n"),
            (
                "crates/a/src/lib.rs",
                "mod base;\nmod ops;\npub use base::Thing;\n#[cfg(test)]\nmod tests;\n",
            ),
            ("crates/a/src/base.rs", "/// A thing.\npub struct Thing;\n"),
            (
                "crates/a/src/ops.rs",
                "use crate::base::Thing;\nimpl Thing {\n    /// Go.\n    pub fn go(&self) -> u8 { 1 }\n}\n#[cfg(test)]\nmod tests { fn hidden() {} }\n",
            ),
        ]);
        assert_eq!(
            walked.resolve("demo_a::Thing::go").as_deref(),
            Some("demo_a::base::Thing::go")
        );
        assert!(walked.definitions["demo_a::base::Thing::go"].documented);
        assert_eq!(
            walked.definitions["demo_a::base::Thing::go"].module,
            "demo_a::base::Thing"
        );
        assert!(walked.resolve("demo_a::ops::tests::hidden").is_none());
        assert!(walked.resolve("demo_a::Thing::gone").is_none());
    }

    #[test]
    fn raw_module_identifiers_use_unprefixed_file_names() {
        let walked = workspace(&[
            ("crates/a/Cargo.toml", "[package]\nname = \"demo-a\"\n"),
            (
                "crates/a/src/lib.rs",
                "mod r#match; mod r#loop; mod r#type { mod r#enum; } #[path = \"explicit.rs\"] mod r#async;",
            ),
            ("crates/a/src/match.rs", "pub fn flat() {}"),
            ("crates/a/src/loop/mod.rs", "mod child;"),
            ("crates/a/src/loop/child.rs", "pub fn directory() {}"),
            ("crates/a/src/type/enum.rs", "pub fn inline() {}"),
            ("crates/a/src/explicit.rs", "pub fn explicit() {}"),
        ]);
        for (symbol, file) in [
            ("demo_a::r#match::flat", "crates/a/src/match.rs"),
            (
                "demo_a::r#loop::child::directory",
                "crates/a/src/loop/child.rs",
            ),
            (
                "demo_a::r#type::r#enum::inline",
                "crates/a/src/type/enum.rs",
            ),
            ("demo_a::r#async::explicit", "crates/a/src/explicit.rs"),
        ] {
            assert!(walked.resolve(symbol).is_some(), "{symbol}");
            assert_eq!(walked.definitions[symbol].file, file);
        }
    }

    #[test]
    fn test_only_items_and_test_directories_are_not_walked() {
        let walked = workspace(&[
            ("crates/a/Cargo.toml", "[package]\nname = \"demo-a\"\n"),
            (
                "crates/a/src/lib.rs",
                "#[test]\nfn t() {}\n#[cfg(all(test, unix))]\nfn u() {}\n#[cfg(any(test, unix))]\nfn shipped() {}\n#[cfg(not(test))]\nfn also_shipped() {}\n#[path = \"../tests/support.rs\"]\nmod support;\n#[cfg_attr(test, path=\"oracle.rs\")] mod imp;\n",
            ),
            ("crates/a/src/oracle.rs", "pub fn oracle() {}"),
            (
                "crates/a/src/imp.rs",
                "pub fn production() {} #[cfg(any(unix, test))] mod outer { #[cfg(not(unix))] fn oracle() {} #[cfg(unix)] fn live() {} }",
            ),
            ("crates/a/tests/support.rs", "pub fn helper() {}\n"),
        ]);
        let shipping: Vec<&str> = walked
            .units
            .iter()
            .filter(|unit| unit.shipping)
            .map(|unit| unit.name.as_str())
            .collect();
        assert_eq!(shipping, ["shipped", "also_shipped", "production", "live"]);
        assert!(walked.capacity_files.contains("crates/a/src/imp.rs"));
        assert!(!walked.capacity_files.contains("crates/a/src/oracle.rs"));
        // The library's `#[path]` into `tests/` is not followed; the file is a test
        // target of its own, walked as test code.
        let tests: Vec<&str> = walked
            .units
            .iter()
            .filter(|unit| !unit.shipping)
            .map(|unit| unit.symbol.as_str())
            .collect();
        assert_eq!(tests, ["demo_a::test_crate::support::helper"]);
    }

    /// Every test, bench and example target is a crate of its own, the declared
    /// ones included; a file several targets declare is fingerprinted once.
    #[test]
    fn test_targets_are_crates_and_a_shared_file_is_one_source() {
        let walked = workspace(&[
            (
                "crates/a/Cargo.toml",
                "[package]\nname = \"demo-a\"\n[[bench]]\nname = \"speed\"\npath = \"benches/speed/run.rs\"\nharness = false\n",
            ),
            ("crates/a/src/lib.rs", "pub fn lib() {}\n"),
            ("crates/a/tests/one.rs", "mod common;\nfn only_one() {}\n"),
            (
                "crates/a/tests/two/main.rs",
                "#[path = \"../common/mod.rs\"]\nmod common;\n",
            ),
            ("crates/a/tests/common/mod.rs", "pub fn shared() {}\n"),
            ("crates/a/benches/speed/run.rs", "fn main() {}\n"),
            ("crates/a/examples/demo.rs", "fn main() {}\n"),
        ]);
        let mut symbols: Vec<(&str, bool)> = walked
            .units
            .iter()
            .map(|unit| (unit.symbol.as_str(), unit.shipping))
            .collect();
        symbols.sort_unstable();
        assert_eq!(
            symbols,
            [
                ("demo_a::bench_crate::speed::main", false),
                ("demo_a::example_crate::demo::main", false),
                ("demo_a::lib", true),
                ("demo_a::test_crate::one::common::shared", false),
                ("demo_a::test_crate::one::only_one", false),
            ]
        );
        // The second declaration of the shared file still resolves.
        assert!(
            walked
                .resolve("demo_a::test_crate::two::common::shared")
                .is_some()
        );
    }

    #[test]
    fn paths_fold_and_escapes_are_excluded() {
        assert_eq!(
            join_normalised("crates/a/src", "../../b/src/x.rs").expect("sibling path"),
            "crates/b/src/x.rs"
        );
        assert!(join_normalised("crates/a", "/crates/a/src/lib.rs").is_err());
        assert!(join_normalised("crates/a", "../../../crates/a/src/lib.rs").is_err());
        assert!(is_excluded("crates/a", "crates/b/src/x.rs"));
        assert!(is_excluded("crates/a", "crates/a/generated/x.rs"));
        assert!(!is_excluded("crates/a", "crates/a/src/x.rs"));
    }
}
