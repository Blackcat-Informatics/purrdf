// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The error-inspection gate pairs shipping `std::error::Error` declarations
//! with `purrdf_hash::error::StructuredError` declarations for the same target.
//!
//! The scan reads shipping library, binary and build-script source reached
//! through `mod` declarations, counting each source location once across Cargo
//! targets. It resolves the target path, plain type aliases and qualified
//! standard library arguments. A generic inspection may require additional
//! bounds on its payload. An error declaration uses the `Error` trait name
//! in an impl block or invokes `error_source!`, `error_sources!`, or
//! `message_error!`. The shared message macro also implements inspection.
//! The scan recognizes impls using the
//! `StructuredError` trait name and item macros whose matcher binds the
//! inspection target. The macro definition and invocation share a source module.
//!
//! Development and host tooling packages ([`TOOLING`]) are outside the gate.
//!
//! `error-inspection-exempt.txt` lists the types that do not yet have an
//! implementation, one package-qualified type path per line. An entry
//! naming a type that is no longer an error, or that is inspected, fails the
//! gate, so the list only shrinks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proc_macro2::TokenStream;
use proc_macro2::TokenTree::{Group, Ident, Punct};
use syn::parse::{ParseStream, Parser};
use syn::spanned::Spanned;

use crate::source::{Disk, Tree, Workspace};

/// The repository-relative exemption list.
const EXEMPT: &str = "error-inspection-exempt.txt";
/// Packages that are development and host tooling, not a shipped error
/// surface: their errors end at a command line or a test report.
const TOOLING: &[&str] = &[
    "helper-census",
    "wasm-link",
    "purrdf-testkit",
    "purrdf-alloc-probe",
    "purrdf-conformance-kit",
    "purrdf-bench",
    "purrdf-envelope-probe",
    "purrdf-sparql-conformance",
    "purrdf-shacl-conformance",
    "purrdf-hash-conformance",
];
/// Macros that declare an error type from their first path.
const DECLARING_MACROS: &[&str] = &["error_source", "error_sources"];
/// The macro that defines error structs and enums inside its invocation.
const DEFINING_MACRO: &str = "message_error";

/// A shipping declaration to resolve after the workspace walk.
#[derive(Debug, Clone)]
struct Declaration {
    package: String,
    module: String,
    file: String,
    path: Vec<String>,
    arguments: Vec<Argument>,
    error: bool,
    inspection: bool,
}

/// Error declarations and inspection implementations seen in shipping source.
#[derive(Debug, Default)]
pub(crate) struct Facts {
    declarations: Vec<Declaration>,
    /// The latest local definition of each macro, by package, module, file and name.
    inspector_macros: BTreeMap<(String, String, String, String), Option<Inspector>>,
}

impl Facts {
    /// Record an `impl` block.
    pub(crate) fn impl_block(
        &mut self,
        package: &str,
        module: &str,
        file: &str,
        source: &str,
        item: &syn::ItemImpl,
    ) {
        if TOOLING.contains(&package) {
            return;
        }
        let Some((path, _)) = &item.trait_ else {
            return;
        };
        let Some(trait_name) = path.segments.last() else {
            return;
        };
        let syn::Type::Path(owner) = item.self_ty.as_ref() else {
            return;
        };
        let (error, inspection) = match trait_name.ident.to_string().as_str() {
            "Error" => (true, false),
            "StructuredError" => (false, true),
            _ => return,
        };
        let Some((path, arguments)) = type_target(&owner.path, source, &item.generics) else {
            return;
        };
        self.declarations.push(Declaration {
            package: package.to_owned(),
            module: module.to_owned(),
            file: file.to_owned(),
            path,
            arguments,
            error,
            inspection,
        });
    }

    /// Record an item macro: a definition or an invocation.
    pub(crate) fn macro_item(
        &mut self,
        package: &str,
        module: &str,
        file: &str,
        source: &str,
        item: &syn::ItemMacro,
    ) {
        if TOOLING.contains(&package) {
            return;
        }
        let Some(name) = item.mac.path.segments.last().map(|s| s.ident.to_string()) else {
            return;
        };
        let macro_key = |name| (package.to_owned(), module.to_owned(), file.to_owned(), name);
        if name == "macro_rules" {
            if let Some(defined) = &item.ident {
                self.inspector_macros.insert(
                    macro_key(defined.to_string()),
                    Inspector::from_definition(&item.mac.tokens),
                );
            }
            return;
        }
        let mut record = |path, arguments, error, inspection| {
            self.declarations.push(Declaration {
                package: package.to_owned(),
                module: module.to_owned(),
                file: file.to_owned(),
                path,
                arguments,
                error,
                inspection,
            });
        };
        if name == DEFINING_MACRO {
            let path = &item.mac.path.segments;
            let shared = path.len() == 2 && path[0].ident == "purrdf_lex";
            for owner in defined_types(&item.mac.tokens) {
                record(vec![owner], Vec::new(), true, shared);
            }
        } else {
            let error = DECLARING_MACROS.contains(&name.as_str());
            let owner = if error {
                Inspector::default().target(&item.mac.tokens)
            } else if item.mac.path.segments.len() == 1 {
                self.inspector_macros
                    .get(&macro_key(name))
                    .and_then(Option::as_ref)
                    .and_then(|inspector| inspector.target(&item.mac.tokens))
            } else {
                None
            };
            if let Some(owner) = owner
                && let Some((path, arguments)) =
                    type_target(&owner.path, source, &syn::Generics::default())
            {
                record(path, arguments, error, !error);
            }
        }
    }
}

/// The simple argument prefix before a local macro's inspection target.
#[derive(Debug, Default)]
struct Inspector {
    separators: Vec<char>,
}

impl Inspector {
    fn from_definition(tokens: &TokenStream) -> Option<Self> {
        let tokens: Vec<_> = tokens.clone().into_iter().collect();
        let [
            Group(matcher),
            Punct(equal),
            Punct(arrow),
            Group(expansion),
            tail @ ..,
        ] = tokens.as_slice()
        else {
            return None;
        };
        if equal.as_char() != '='
            || arrow.as_char() != '>'
            || !tail
                .iter()
                .all(|token| matches!(token, Punct(p) if matches!(p.as_char(), ';' | ',')))
        {
            return None;
        }
        let target = inspection_parameter(&expansion.stream())?;
        let mut matcher = matcher.stream().into_iter();
        let mut separators = Vec::new();
        loop {
            let (Some(Punct(dollar)), Some(Ident(name)), Some(Punct(colon)), Some(Ident(kind))) = (
                matcher.next(),
                matcher.next(),
                matcher.next(),
                matcher.next(),
            ) else {
                return None;
            };
            if dollar.as_char() != '$'
                || colon.as_char() != ':'
                || !matches!(kind.to_string().as_str(), "ident" | "path" | "ty")
            {
                return None;
            }
            if name == target {
                return Some(Self { separators });
            }
            match matcher.next() {
                Some(Punct(separator)) if matches!(separator.as_char(), ',' | ';') => {
                    separators.push(separator.as_char());
                }
                _ => return None,
            }
        }
    }

    fn target(&self, tokens: &TokenStream) -> Option<syn::TypePath> {
        let parse = |input: ParseStream<'_>| {
            for &separator in &self.separators {
                input.parse::<syn::Type>()?;
                match separator {
                    ',' => _ = input.parse::<syn::Token![,]>()?,
                    _ => _ = input.parse::<syn::Token![;]>()?,
                }
            }
            let target = input.parse::<syn::TypePath>()?;
            input.parse::<TokenStream>()?;
            Ok(target)
        };
        parse.parse2(tokens.clone()).ok()
    }
}

/// A single metavariable used as the inspection impl's complete self type.
fn inspection_parameter(tokens: &TokenStream) -> Option<proc_macro2::Ident> {
    let mut tokens = tokens.clone().into_iter();
    while let Some(token) = tokens.next() {
        if !matches!(token, Ident(ident) if ident == "impl") {
            continue;
        }
        let mut last = None;
        for token in tokens.by_ref() {
            match token {
                Ident(ident) if ident == "for" => {
                    break;
                }
                Ident(ident) => last = Some(ident),
                Punct(punct) if matches!(punct.as_char(), ':' | '$') => {}
                _ => break,
            }
        }
        if last.is_some_and(|last| last == "StructuredError")
            && let (Some(Punct(dollar)), Some(Ident(parameter)), Some(Group(body))) =
                (tokens.next(), tokens.next(), tokens.next())
            && dollar.as_char() == '$'
            && body.delimiter() == proc_macro2::Delimiter::Brace
        {
            return Some(parameter);
        }
    }
    None
}

/// Keep the owner path and the self type's specialization separately.
fn type_target(
    path: &syn::Path,
    source: &str,
    generics: &syn::Generics,
) -> Option<(Vec<String>, Vec<Argument>)> {
    let owner = path.segments.last()?;
    let mut arguments = Vec::new();
    if !owner.arguments.is_empty() {
        let parameters: Vec<_> = generics
            .params
            .iter()
            .map(|parameter| match parameter {
                syn::GenericParam::Lifetime(parameter) => parameter.lifetime.ident.to_string(),
                syn::GenericParam::Type(parameter) => parameter.ident.to_string(),
                syn::GenericParam::Const(parameter) => parameter.ident.to_string(),
            })
            .collect();
        signature(
            crate::source::relex(source, owner.arguments.span(), false),
            &parameters,
            &mut arguments,
        );
    }
    let written = path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    Some((written, arguments))
}

/// An argument retains names until the workspace's module index is complete.
#[derive(Debug, Clone)]
enum Argument {
    Syntax(String),
    Path(Vec<String>),
}

fn signature(tokens: TokenStream, parameters: &[String], output: &mut Vec<Argument>) {
    let tokens: Vec<_> = tokens.into_iter().collect();
    let mut remaining = tokens.as_slice();
    while let Some((token, tail)) = remaining.split_first() {
        remaining = tail;
        match token {
            Ident(name) => {
                if let Some(index) = parameters.iter().position(|p| name == p) {
                    output.push(Argument::Syntax(format!("\0parameter {index}")));
                    continue;
                }
                let mut path = vec![name.to_string()];
                while let [Punct(first), Punct(second), Ident(segment), rest @ ..] = remaining {
                    if first.as_char() != ':' || second.as_char() != ':' {
                        break;
                    }
                    path.push(segment.to_string());
                    remaining = rest;
                }
                output.push(Argument::Path(path));
            }
            Punct(punct) if punct.as_char() == '\'' => {
                if let Some((Ident(lifetime), rest)) = remaining.split_first() {
                    let name = parameters.iter().position(|p| lifetime == p).map_or_else(
                        || lifetime.to_string(),
                        |index| format!("\0parameter {index}"),
                    );
                    output.push(Argument::Syntax(format!("'{name}")));
                    remaining = rest;
                }
            }
            Group(group) => {
                output.push(Argument::Syntax(format!("\0{:?}", group.delimiter())));
                signature(group.stream(), parameters, output);
                output.push(Argument::Syntax("\0end".to_owned()));
            }
            token => output.push(Argument::Syntax(token.to_string())),
        }
    }
}

fn argument_identity(workspace: &Workspace, module: &str, argument: &Argument) -> String {
    match argument {
        Argument::Syntax(token) => token.clone(),
        Argument::Path(path) => {
            let name = workspace
                .resolve_error_path(module, path)
                .unwrap_or_else(|| format!("{module}::{}", path.join("::")));
            format!("\0path {name}")
        }
    }
}

/// The names following `struct` or `enum` at any depth of `tokens`.
fn defined_types(tokens: &TokenStream) -> Vec<String> {
    let mut found = Vec::new();
    let mut previous_declares = false;
    for tree in tokens.clone() {
        match tree {
            Ident(ident) => {
                if previous_declares {
                    found.push(ident.to_string());
                }
                previous_declares = ident == "struct" || ident == "enum";
            }
            Group(group) => {
                previous_declares = false;
                found.extend(defined_types(&group.stream()));
            }
            _ => previous_declares = false,
        }
    }
    found
}

/// The exemption entries of `tree`: `(package, type path)` with the line.
fn exemptions(tree: &dyn Tree, problems: &mut Vec<String>) -> Vec<((String, String), usize)> {
    let text = match tree.read(EXEMPT) {
        Ok(text) => text,
        Err(cause) => {
            problems.push(cause.to_string());
            return Vec::new();
        }
    };
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        match line.split_once("::") {
            Some((package, name)) if !package.is_empty() && !name.is_empty() => {
                entries.push(((package.to_owned(), name.to_owned()), index + 1));
            }
            _ => problems.push(format!(
                "{EXEMPT}:{} entry `{line}` is not a package-qualified type path",
                index + 1
            )),
        }
    }
    entries
}

/// Every violation found in the walked `workspace`, in a stable order.
pub(crate) fn check(workspace: &Workspace, tree: &dyn Tree) -> Vec<String> {
    let mut problems = Vec::new();
    let exempt = exemptions(tree, &mut problems);
    let exempt_keys: BTreeSet<&(String, String)> = exempt.iter().map(|(key, _)| key).collect();
    let mut errors = BTreeMap::<_, Vec<_>>::new();
    let mut inspected = BTreeMap::<_, usize>::new();
    for declaration in &workspace.errors_seen.declarations {
        let Some(owner) = workspace.error_owner(&declaration.module, &declaration.path) else {
            continue;
        };
        let root = format!("{}::", declaration.package.replace('-', "_"));
        let name = owner.strip_prefix(&root).unwrap_or(&owner).to_owned();
        let arguments: Vec<_> = declaration
            .arguments
            .iter()
            .map(|argument| argument_identity(workspace, &declaration.module, argument))
            .collect();
        let key = ((declaration.package.clone(), name), arguments);
        if declaration.inspection {
            *inspected.entry(key.clone()).or_default() += 1;
        }
        if declaration.error {
            errors.entry(key).or_default().push(&declaration.file);
        }
    }
    let mut missing_types = BTreeSet::new();
    let mut error_types = BTreeSet::new();
    for (key @ ((package, name), _), sites) in &errors {
        error_types.insert((package.clone(), name.clone()));
        let missing = sites.len() > inspected.get(key).copied().unwrap_or(0);
        if missing
            && missing_types.insert((package.clone(), name.clone()))
            && !exempt_keys.contains(&(package.clone(), name.clone()))
        {
            problems.push(format!(
                "{package}::{name} ({}) implements Error without StructuredError",
                sites[0]
            ));
        }
    }
    for (key @ (package, name), line) in &exempt {
        if !error_types.contains(key) {
            problems.push(format!(
                "{EXEMPT}:{line} exempts {package}::{name}, which is not a shipping error type"
            ));
            continue;
        }
        if !missing_types.contains(key) {
            problems.push(format!(
                "{EXEMPT}:{line} exempts {package}::{name}, which is inspected; remove the entry"
            ));
        }
    }
    problems
}

/// Check the checkout at `root`; print the verdict and return the exit code.
pub(crate) fn run(root: &Path) -> Result<std::process::ExitCode, String> {
    let disk = Disk {
        root: root.to_path_buf(),
    };
    let workspace = Workspace::walk(&disk).map_err(|cause| cause.to_string())?;
    if !workspace.errors.is_empty() {
        return Err(format!(
            "unparsable source:\n  {}",
            workspace.errors.join("\n  ")
        ));
    }
    let problems = check(&workspace, &disk);
    if problems.is_empty() {
        println!(
            "error inspection: every shipping error declaration has a matching inspection declaration or is listed in {EXEMPT}"
        );
        return Ok(std::process::ExitCode::SUCCESS);
    }
    Err(format!(
        "{} problem(s):\n  {}\nImplement purrdf_hash::error::StructuredError for the type (error_visit!), or fix {EXEMPT}.",
        problems.len(),
        problems.join("\n  ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Memory;

    fn tree(source: &str, exempt: &str) -> Memory {
        let mut tree = Memory::default();
        tree.files.insert(
            "crates/alpha/Cargo.toml".to_owned(),
            "[package]\nname = \"alpha\"\n".to_owned(),
        );
        tree.files
            .insert("crates/alpha/src/lib.rs".to_owned(), source.to_owned());
        tree.files.insert(EXEMPT.to_owned(), exempt.to_owned());
        tree
    }

    fn problems(source: &str, exempt: &str) -> Vec<String> {
        let tree = tree(source, exempt);
        check(&Workspace::walk(&tree).expect("fixture inventory"), &tree)
    }

    const NONE: [String; 0] = [];

    const INSPECTED: &str = "pub struct Known;\nimpl std::error::Error for Known {}\nimpl purrdf_hash::error::StructuredError for Known {}\n";

    /// A plain error and a macro-declared error without inspection are refused,
    /// while the same shapes with an implementation pass.
    #[test]
    fn an_uninspected_error_is_refused_and_an_inspected_one_passes() {
        assert_eq!(problems(INSPECTED, ""), NONE);
        let plain = "pub struct Bare;\nimpl core::error::Error for Bare {}\n";
        assert_eq!(problems(plain, "").len(), 1);
        let declared = "pub enum Declared { A }\npurrdf_lex::error_source!(Declared { A });\n";
        assert_eq!(problems(declared, "").len(), 1);
        let defined = "message_error! { pub struct Told; }\n";
        assert_eq!(problems(defined, "").len(), 1);
        let shared = "purrdf_lex::message_error! { pub struct Told; }\n";
        assert_eq!(problems(shared, ""), NONE);
    }

    /// A macro-generated implementation counts for the types the invocation
    /// names, and only for those.
    #[test]
    fn an_inspector_macro_covers_the_types_it_is_invoked_for() {
        let covered = "macro_rules! inspect { ($t:ty) => { impl purrdf_hash::error::StructuredError for $t {} }; }\npub struct One;\nimpl std::error::Error for One {}\ninspect!(One);\n";
        assert_eq!(problems(covered, ""), NONE);
        let other = "macro_rules! inspect { ($t:ty, $unused:ty) => { impl purrdf_hash::error::StructuredError for $t {} }; }\npub struct One;\nimpl std::error::Error for One {}\npub struct Two;\nimpl std::error::Error for Two {}\ninspect!(One, Two);\n";
        let found = problems(other, "");
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("alpha::Two"));
        let mention = "macro_rules! label { ($t:ty) => { stringify!(StructuredError) }; }\npub struct Bare;\nimpl std::error::Error for Bare {}\nlabel!(Bare);\n";
        assert_eq!(problems(mention, "").len(), 1);
    }

    /// A different macro bearing the same name does not cover a caller's error.
    #[test]
    fn macro_inspection_does_not_cross_module_or_package_definitions() {
        let source = "mod covered {
            macro_rules! inspect { ($t:ty) => { impl StructuredError for $t {} }; }
            pub struct One;
            impl std::error::Error for One {}
            inspect!(One);
        }
        mod uncovered {
            macro_rules! inspect { ($t:ty) => {} }
            pub struct Two;
            impl std::error::Error for Two {}
            inspect!(Two);
        }";
        let mut tree = tree(source, "");
        tree.files.insert(
            "crates/beta/Cargo.toml".to_owned(),
            "[package]\nname = \"beta\"\n".to_owned(),
        );
        tree.files.insert(
            "crates/beta/src/lib.rs".to_owned(),
            "macro_rules! inspect { ($t:ty) => {} }
            pub struct Three;
            impl std::error::Error for Three {}
            inspect!(Three);"
                .to_owned(),
        );
        let found = check(&Workspace::walk(&tree).expect("fixture inventory"), &tree);
        assert_eq!(found.len(), 2);
        assert!(found[0].contains("alpha::uncovered::Two"));
        assert!(found[1].contains("beta::Three"));
    }

    /// Distinct owners and concrete generic arguments cannot cover each other.
    #[test]
    fn inspection_matches_the_specific_owner_and_implementation_target() {
        let source = "
            mod first { pub struct Same<T>(pub T); }
            mod second { pub struct Same<T>(pub T); }
            use first::Same as Original;
            impl std::error::Error for Original<u8> {}
            impl StructuredError for second::Same<u8> {}
            impl StructuredError for Original<u16> {}
        ";
        let found = problems(source, "");
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("alpha::first::Same"));
        let matching = format!("{source}\nimpl StructuredError for first::Same<u8> {{}}");
        assert_eq!(problems(&matching, ""), NONE);
    }

    /// A nested argument follows its defining type through local imports.
    #[test]
    fn nested_concrete_arguments_are_resolved_in_the_impl_module() {
        let source = "
            pub struct Wrapper<T>(pub T);
            pub struct Payload<T>(pub T);
            mod first {
                pub struct Arg;
                impl std::error::Error for crate::Wrapper<crate::Payload<Arg>> {}
            }
            mod second {
                pub struct Arg;
                impl StructuredError for crate::Wrapper<crate::Payload<Arg>> {}
            }
        ";
        let found = problems(source, "");
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("alpha::Wrapper"));
        let matching = format!(
            "{source}\nmod third {{\nuse crate::first::Arg as Alias;\nimpl StructuredError for crate::Wrapper<crate::Payload<Alias>> {{}}\n}}"
        );
        assert_eq!(problems(&matching, ""), NONE);
    }

    /// A plain type alias names the same owner as its direct target.
    #[test]
    fn inspection_resolves_a_plain_type_alias() {
        let source = "
            pub struct Refusal;
            pub struct Other;
            type Report = Refusal;
            impl std::error::Error for Report {}
            impl StructuredError for Other {}
        ";
        let found = problems(source, "");
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("alpha::Refusal"));
        let matching = format!("{source}\nimpl StructuredError for Refusal {{}}");
        assert_eq!(problems(&matching, ""), NONE);
    }

    /// A primitive alias shares its target with a direct spelling of the primitive.
    #[test]
    fn inspection_resolves_a_primitive_argument_alias() {
        let source = "
            pub struct Refusal<T>(T);
            mod first {
                type Arg = u8;
                impl std::error::Error for crate::Refusal<Arg> {}
            }
            mod shadow {
                pub struct u8;
                impl StructuredError for crate::Refusal<u8> {}
            }
        ";
        let found = problems(source, "");
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("alpha::Refusal"));
        let matching =
            format!("{source}\nmod third {{\nimpl StructuredError for crate::Refusal<u8> {{}}\n}}");
        assert_eq!(problems(&matching, ""), NONE);
    }

    /// A qualified standard type keeps its identity across impl modules.
    #[test]
    fn inspection_resolves_qualified_standard_arguments() {
        let source = "
            pub struct Refusal<T>(T);
            mod first {
                impl std::error::Error for crate::Refusal<std::string::String> {}
            }
            mod second {
                mod std { pub mod string { pub struct String; } }
                impl StructuredError for crate::Refusal<std::string::String> {}
            }
        ";
        let found = problems(source, "");
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("alpha::Refusal"));
        let matching = format!(
            "{source}\nmod third {{\nimpl StructuredError for crate::Refusal<std::string::String> {{}}\n}}"
        );
        assert_eq!(problems(&matching, ""), NONE);
    }

    /// An exemption excuses an uninspected error; an entry that names an
    /// inspected type, a missing type or a malformed line is refused.
    #[test]
    fn exemptions_excuse_only_uninspected_errors() {
        let plain = "pub struct Bare;\nimpl core::error::Error for Bare {}\n";
        assert_eq!(problems(plain, "alpha::Bare # pending\n"), NONE);
        assert_eq!(problems(INSPECTED, "alpha::Known\n").len(), 1);
        assert_eq!(problems(plain, "alpha::Bare\nalpha::Ghost\n").len(), 1);
        assert_eq!(problems(plain, "alpha::Bare\nnonsense\n").len(), 1);
    }

    /// Tooling packages are outside the gate; the same source in a shipped
    /// package is refused.
    #[test]
    fn tooling_packages_are_not_gated() {
        let plain = "pub struct Bare;\nimpl core::error::Error for Bare {}\n";
        let mut tree = tree(plain, "");
        tree.files.insert(
            "crates/alpha/Cargo.toml".to_owned(),
            "[package]\nname = \"wasm-link\"\n".to_owned(),
        );
        assert_eq!(
            check(&Workspace::walk(&tree).expect("fixture inventory"), &tree),
            NONE
        );
        assert_eq!(problems(plain, "").len(), 1);
    }

    /// Test-only code is not shipping source.
    #[test]
    fn test_only_errors_are_ignored() {
        let source = "#[cfg(test)]\nmod tests {\n    pub struct T;\n    impl std::error::Error for T {}\n}\n";
        assert_eq!(problems(source, ""), NONE);
    }

    /// A module file reached from the library root and a binary root of one package
    /// is one declaration: its error is covered by one inspection, not refused as
    /// declared twice.
    #[test]
    fn a_module_file_reached_from_two_roots_counts_once() {
        let mut tree = tree(
            "mod shared;\nimpl purrdf_hash::error::StructuredError for shared::Shared {}\n",
            "",
        );
        tree.files.insert(
            "crates/alpha/src/main.rs".to_owned(),
            "mod shared;\nfn main() {}\n".to_owned(),
        );
        tree.files.insert(
            "crates/alpha/src/shared.rs".to_owned(),
            "pub struct Shared;\nimpl std::error::Error for Shared {}\n".to_owned(),
        );
        assert_eq!(
            check(&Workspace::walk(&tree).expect("fixture inventory"), &tree),
            NONE
        );
    }
}
