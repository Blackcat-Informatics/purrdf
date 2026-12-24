// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The source policy portion of the native self-test. Each seed reaches
//! the production syntax visitor and keeps its admissible neighbours.

use super::{IRI, TERMINALS, domains, grammar, shared, storage};
use crate::ledger;
use std::collections::BTreeSet;

fn productions() -> Result<bool, String> {
    let ledger = ledger::parse("job = []")?;
    let selected = BTreeSet::from([IRI, TERMINALS]);
    let mut checker = grammar::Grammar::default();
    let mut findings = Vec::new();
    let source = r#"
        use purrdf_core::parse_iri as parse;
        fn is_absolute_iri(s:&str) -> bool { matches!(purrdf_iri::parse(s), Ok(_)) }
        fn has_iri_scheme(s:&str) -> bool { matches!(s, candidate if purrdf_iri::parse(candidate).is_ok()) }
        mod language { use purrdf_iri::langtag::parse as parse_tag; fn is_absolute_iri(s:&str) -> bool { parse_tag(s).is_ok() } }
        mod local_lexer { fn is_absolute_iri(s:&str) -> bool { matches!(parse(s), Ok(_)) } }
        fn resolve_relative(s: &str) { parse(s); }
        fn resolve_reference(s: &str) { self.parse(s); }
        mod sibling { use purrdf_core::parse_iri as parse; fn resolve_ref(s:&str) {parse(s);} }
        mod other { #[cfg(test)] use purrdf_core::parse_iri as parse; fn resolve_ref(s:&str) { parse(s); } }
        fn ok(c: char) { c.is_ascii_alphanumeric(); } // '+' | '-' | '.'
        mod local { fn resolve_ref(s:&str) { use purrdf_core::parse_iri; parse_iri(s); } }
        fn pattern(c:char) { c.is_ascii_alphanumeric() || match c { '+' | '-' | '.' => true, _ => false } }
        fn bad(c: char) { c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.') }
        trait Probe { #[cfg(test)] fn probe(c: char) { c.is_control(); } }
        fn is_pn_chars_base(c: char) -> bool { terminals::is_pn_chars_base(c) && c != ':' }
        fn is_ws(c: char) -> bool { terminals::is_ws(c) || c == 'x' }
        fn is_hex(c: char) -> bool { c.is_ascii_hexdigit() }
        fn trim(s: &str) { let _ = ".is_whitespace()"; }
        impl Reader {
            #[cfg(test)] fn probe(c: char) { c.is_control(); }
            fn guarded(&self) { matches!(self.peek(), c if c.is_alphabetic()); }
            fn peek(&self) -> char { self.pos }
            fn classify(&self) { if self.peek().is_whitespace() { self.advance(); } }
        }
        #[cfg(test)] // ;
        mod tests { fn unicode(c: char) { c.is_control(); } }
    "#;
    checker.scan(
        "crates/example/src/lib.rs",
        &syn::parse_file(source).map_err(|e| e.to_string())?,
        &selected,
        &ledger,
        &mut findings,
    );
    checker.scan(
        "crates/fixture/target/debug/gen.rs",
        &syn::parse_file(source).map_err(|e| e.to_string())?,
        &selected,
        &ledger,
        &mut findings,
    );
    checker.finish(true, false, &ledger, &mut findings);
    Ok(findings.len() == 10
        && findings
            .iter()
            .filter(|line| line.contains("[scheme-fn]"))
            .count()
            == 2
        && [
            "scheme-grammar",
            "missing iri-reference-resolution",
            "resolver-fn",
            "forked-terminal",
            "unicode-whitespace",
            "unicode-name-class",
        ]
        .iter()
        .all(|rule| findings.iter().any(|line| line.contains(rule))))
}

fn buffers() -> Result<bool, String> {
    let mut checker = storage::Storage::default();
    let mut findings = Vec::new();
    let source = r##"
        macro_rules! emit {
            ($lt:lifetime, $out:ident) => {{
                let text: &$lt str = "label";
                $out.clear();
                let literal = "thread_local! {static FAKE:()}";
                /* $out.clear(); */
                std::thread_local! { static IN_MACRO: Cell<u8> = Cell::new(0); }
            }}
        }
        fn emit() {
            output.truncate(0);
            output.insert(0, byte);
            output.insert(1, byte);
            let _ = vec![items.pop(); counts.pop().unwrap_or(0)];
            let _ = vec![other.pop(), other.last()];
            let text = r#"output.clear();"#;
            /* scratch.pop(); */
        }
        std::thread_local!{
            static FIRST: &'static str = "text";
            pub(crate) static SECOND: Cell<u8> = { buffer.clear(); Cell::new(0) };
        }
        thread_local!(static LOCAL: () = { local.clear(); });
    "##;
    let path = "crates/sparql-results/src/sample.rs";
    let file = syn::parse_file(source).map_err(|e| e.to_string())?;
    checker.scan(path, &file, true, true, &mut findings);
    let mut standalone = Vec::new();
    storage::Storage::default().scan(path, &file, false, true, &mut standalone);
    if standalone != findings
        || !["out", "items", "counts", "other", "buffer", "local"]
            .iter()
            .all(|receiver| {
                standalone
                    .iter()
                    .any(|line| line.contains(&format!("rewind on {receiver} via")))
            })
    {
        return Ok(false);
    }
    checker.scan(
        "crates/fixture/target/debug/gen.rs",
        &syn::parse_file(source).map_err(|e| e.to_string())?,
        true,
        true,
        &mut findings,
    );
    let entries = r#"
        const LEDGER: &[ThreadLocal]=&[
            ThreadLocal{file:"crates/sparql-results/src/sample.rs",name:"FIRST"},
            ThreadLocal{file:"crates/sparql-results/src/sample.rs",name:"FIRST"},
            ThreadLocal{file:"crates/sparql-results/src/sample.rs",name:"GONE"},
        ];
    "#;
    checker.scan(
        "crates/rdf-wasm/src/interleaving.rs",
        &syn::parse_file(entries).map_err(|e| e.to_string())?,
        true,
        false,
        &mut findings,
    );
    checker.finish(true, false, &mut findings);
    Ok(findings.len() == 12
        && [
            "IN_MACRO", "clear", "twice", "SECOND", "GONE", "truncate", "insert",
        ]
        .iter()
        .all(|name| findings.iter().any(|line| line.contains(name))))
}

fn registry() -> Result<bool, Box<dyn std::error::Error>> {
    let source = r#"
        macro_rules! hash { ($h:ident) => { $h.update(b"raw/v1"); /* $h.update(b"false/v2"); */ } }
        const TAG: Domain=Domain::new(b"record/v1");
        const OTHER: Domain=Domain::new("record/v1/sub".as_bytes());
        const SAME: Domain=Domain::new(br"record/v1");
        impl Sample {
            #[cfg(all(test, true))] const ORACLE: Domain=Domain::new(b"record/v1");
            #[cfg(test)] probe!(h.update(b"test/v3"));
            #[cfg(any(test, true))] const ACTIVE: Domain=Domain::new(b"active/v1");
        }
        trait Label {
            #[cfg_attr(true, cfg(test))] const FAKE: Domain=Domain::new(b"record/v1");
            #[cfg(test)] fn check() { h.update(b"test/v4"); }
            #[cfg(test)] probe!(h.update(b"test/v5"));
            const DEFAULT: Domain=Domain::new(b"default/v1");
        }
        pub const RDFS_DOMAIN: &str="http://example.org/domain";
        fn a(h: &mut H){ h.update(TAG.as_bytes()); }
        fn b(h: &mut H){ frame(h,TAG.as_bytes()); h.update(b"\x72aw/v3"); }
        fn c(){ let mut h=Hasher::new(); h.update(b"not-a-version"); }
        #[cfg(test)] mod golden;
        #[cfg(test)] #[path = "test_support.rs"] mod tests;
        #[cfg(test)] #[path = "production.rs"] mod mirror;
        #[path = "production.rs"] mod shipped;
        #[cfg_attr(test, path = "oracle/mod.rs")] mod imp;
        #[cfg(any(unix, test))] mod outer;
        #[cfg(unix)] mod platform;
        #[cfg(unix)] mod dormant;
    "#;
    let path = "crates/example/src/lib.rs";
    let mut registry = domains::Domains::default();
    let mut failures = Vec::new();
    let mut tree = crate::source::Memory::default();
    tree.files.insert(
        "crates/example/Cargo.toml".into(),
        "[package]\nname='example'\n".into(),
    );
    for (name, text) in [
        ("lib", source),
        ("golden", r#"fn test(){ h.update(b"test/v2"); }"#),
        (
            "oracle/mod",
            r#"mod child; const ORACLE: Domain=Domain::new(b"test/v1");"#,
        ),
        (
            "imp",
            r#"const IMPLEMENTATION: Domain=Domain::new(b"impl/v1");"#,
        ),
        (
            "test_support",
            r#"const TEST_ONLY: Domain=Domain::new(b"extra/v1");"#,
        ),
        (
            "production",
            r#"const LIVE: Domain=Domain::new(b"extra/v1");"#,
        ),
        (
            "oracle/child",
            r#"const CHILD: Domain=Domain::new(b"extra/v1");"#,
        ),
        (
            "outer",
            r#"#[cfg_attr(not(unix), path="probe.rs")] mod local;
            #[cfg(not(unix))] const FAKE: Domain=Domain::new(b"unused/v1");"#,
        ),
        ("probe", r#"const ORACLE: Domain=Domain::new(b"probe/v1");"#),
        (
            "outer/local",
            r#"const LOCAL: Domain=Domain::new(b"local/v1");"#,
        ),
        (
            "platform",
            r#"#[cfg_attr(not(unix), path="../../other/src/lib.rs")] mod inner;"#,
        ),
        ("platform/inner", ""),
        (
            "dormant",
            r#"#![cfg(not(unix))]
                #[path="../../other/src/lib.rs"] mod never;
                const INACTIVE: Domain=Domain::new(b"unused/v2");"#,
        ),
    ] {
        tree.files
            .insert(format!("crates/example/src/{name}.rs"), text.into());
    }
    let mut tracked = shared::Tracked::default();
    tracked.manifests.insert("crates/example".into());
    crate::source::Workspace::inspect(&tree, false, &mut |path, syntax, origins| {
        let scopes = origins.ok_or_else(|| crate::source::Discovery::Invalid {
            path: path.into(),
            message: "expected an incoming module declaration".into(),
        })?;
        tracked.includes(path, syntax, &scopes, &mut failures);
        registry.scan(path, syntax, scopes)
    })?;
    if !failures.is_empty() {
        return Ok(false);
    }
    let mut hits = Vec::new();
    let table = registry.collect_hits(true, false, &mut hits, &mut failures)?;
    Ok(hits.len() == 3
        && hits.iter().any(|hit| hit.detail.contains("raw/v1"))
        && hits.iter().any(|hit| hit.detail.contains("raw/v3"))
        && registry.matched(path, domains::BARE, "c")
        && registry.matched(path, domains::SHARED, "TAG")
        && table.contains("record/v1/sub")
        && table.contains("LIVE")
        && table.contains("ACTIVE")
        && table.contains("DEFAULT")
        && table.contains("IMPLEMENTATION")
        && table.contains("LOCAL")
        && !table.contains("INACTIVE")
        && !table.contains("CHILD")
        && !table.contains("ORACLE")
        && !table.contains("FAKE")
        && !table.contains("TEST_ONLY")
        && !failures.iter().any(|line| line.contains("test_support"))
        && failures.iter().any(|line| line.contains("duplicate"))
        && failures.iter().any(|line| line.contains("prefix")))
}

fn includes() -> Result<bool, String> {
    let mut tracked = shared::Tracked::default();
    tracked.manifests.insert("crates/example".into());
    let source = r##"
        mod outer { #[path="../../support.rs"] mod common; #[path="../../../bad.rs"] mod invalid; }
        #[cfg(unix)] mod platform { #[cfg_attr(not(unix), path="../../../absent.rs")] mod inner; }
        #[path="../support.rs"] mod common;
        #[path="../../other/src/lib.rs"] mod other;
        macro_rules! external { () => { #[path="../../foreign/src/lib.rs"] mod foreign; } }
        const TOKEN:&str=r#"#[path="../../x.rs"]"#;
    "##;
    let mut findings = Vec::new();
    tracked.includes(
        "crates/example/src/lib.rs",
        &syn::parse_file(source).map_err(|e| e.to_string())?,
        &crate::source::FileScopes::from([(
            "crates/example/src".into(),
            crate::source::ModuleScope::default(),
        )]),
        &mut findings,
    );
    Ok(findings.len() == 3
        && findings[0].contains("bad.rs")
        && findings[1].contains("other")
        && findings[2].contains("foreign"))
}

fn generated() -> Result<bool, Box<dyn std::error::Error>> {
    let ledger = ledger::parse("job = []")?;
    let mut policy = super::Policy {
        selected: BTreeSet::from(super::RULES),
        ledger: &ledger,
        tracked: shared::Tracked::default(),
        domains: domains::Domains::default(),
        grammar: grammar::Grammar::default(),
        storage: storage::Storage::default(),
        files: BTreeSet::new(),
        findings: Vec::new(),
    };
    let mut tree = crate::source::Memory::default();
    tree.files.insert(
        "crates/fixture/target/debug/gen.rs".into(),
        "fn unfinished(".into(),
    );
    let mut workspace = crate::source::Workspace::default();
    policy.extra(&tree, "", &mut workspace)?;
    let tracked = "crates/fixture/src/.support/probe.rs";
    policy.selected = BTreeSet::from([super::HASH]);
    policy.tracked.sources.insert(tracked.into());
    tree.files
        .insert(tracked.into(), "const ID: u8 = 1;".into());
    tree.files.insert(
        "crates/fixture/src/.other/bad.rs".into(),
        "fn unfinished(".into(),
    );
    policy.extra(&tree, "", &mut workspace)?;
    if !policy.tracked.sources.is_empty() || !policy.files.contains(tracked) {
        return Ok(false);
    }
    tree.files
        .insert("crates/fixture/src/gen.rs".into(), "fn unfinished(".into());
    Ok(matches!(
        policy.extra(&tree, "", &mut workspace),
        Err(crate::source::Discovery::Syntax { path, .. }) if path == "crates/fixture/src/gen.rs"
    ))
}

pub(crate) fn cases() -> Vec<(&'static str, bool)> {
    [
        (
            "untracked build output outside the selected source scopes",
            generated().map_err(|error| error.to_string()),
        ),
        (
            "scanner boundaries and shared resolver aliases",
            productions(),
        ),
        (
            "emitted document rewinds and thread-local inventory",
            buffers(),
        ),
        (
            "domain registry literals, prefixes and target exclusions",
            registry().map_err(|error| error.to_string()),
        ),
        (
            "path includes stay inside their declaring crate",
            includes(),
        ),
    ]
    .into_iter()
    .map(|(label, result)| {
        (
            label,
            result.unwrap_or_else(|error| {
                eprintln!("{label}: {error}");
                false
            }),
        )
    })
    .collect()
}
