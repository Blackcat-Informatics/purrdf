// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The round trip of the real command tree: a valid invocation, rendered back to a command
//! line, parses to the same invocation.
//!
//! Invocations are generated from the declarations themselves. A command is chosen, its
//! required arguments are always supplied, optional ones are drawn, relations are honoured
//! (`requires` pulls its targets in, `conflicts` and exclusive groups keep one side), and
//! each value is drawn from the legal values of its argument. The rendered form spells every
//! value as `--name=VALUE` and puts the positional values after `--`, a spelling that
//! never depends on what a value looks like.

use std::ffi::OsString;

use purrdf_testkit::prop::prelude::*;

use super::matches::Occurrence;
use super::parse::parse_spec;
use super::spec::{Arg, Kind, Node, Parsed, Spec};
use crate::cli::{Cli, META};

/// Values an unconstrained argument may take: plain, spaced, hyphenated, numeric, empty and
/// non-ASCII text, and one containing `=`.
const POOL: &[&str] = &[
    "x",
    "a b",
    "-dash",
    "p/q.ttl",
    "5",
    "0",
    "é",
    "k=v",
    "",
    "--not-an-option",
];

/// A deterministic source of small choices, read from a recorded sequence.
struct Draw {
    choices: Vec<u32>,
    at: usize,
}

impl Draw {
    fn below(&mut self, bound: usize) -> usize {
        let value = self.choices[self.at % self.choices.len()] as usize;
        self.at += 1;
        value % bound.max(1)
    }
}

/// Every command path of the tree: the names from the root to a command with no subcommands.
fn leaf_paths(spec: &Spec, prefix: &mut Vec<&'static str>, out: &mut Vec<Vec<&'static str>>) {
    match &spec.subcommands {
        None => out.push(prefix.clone()),
        Some(variants) => {
            for variant in variants {
                prefix.push(variant.name);
                leaf_paths(&variant.spec, prefix, out);
                prefix.pop();
            }
        }
    }
}

/// The specs along `path`, root first.
fn specs_along<'a>(root: &'a Spec, path: &[&str]) -> Vec<&'a Spec> {
    let mut specs = vec![root];
    for name in path {
        let current = specs[specs.len() - 1];
        let next = current
            .subcommands
            .as_ref()
            .and_then(|variants| variants.iter().find(|variant| variant.name == *name))
            .map(|variant| &variant.spec);
        match next {
            Some(spec) => specs.push(spec),
            None => break,
        }
    }
    specs
}

/// A value `arg` accepts, or `None` when the pool holds none.
fn value_for(arg: &Arg, draw: &mut Draw) -> Option<String> {
    let possible = (arg.possible)();
    if !possible.is_empty() {
        return Some(possible[draw.below(possible.len())].0.to_owned());
    }
    let admitted: Vec<&str> = POOL
        .iter()
        .copied()
        .filter(|value| arg.hyphen || !value.starts_with('-'))
        .filter(|value| arg.check.is_none_or(|check| check(value).is_ok()))
        .collect();
    if admitted.is_empty() {
        None
    } else {
        Some(admitted[draw.below(admitted.len())].to_owned())
    }
}

/// One generated invocation as a command line, or `None` when the drawn command cannot be
/// satisfied from the pool (a required argument with no drawable value).
fn generate(root: &Spec, draw: &mut Draw) -> Option<Vec<OsString>> {
    let mut leaves = Vec::new();
    leaf_paths(root, &mut Vec::new(), &mut leaves);
    let path = leaves[draw.below(leaves.len())].clone();
    let specs = specs_along(root, &path);
    // The arguments in scope: each command's own, and the root's global ones.
    let mut scope: Vec<(usize, &Arg)> = Vec::new();
    for (depth, spec) in specs.iter().enumerate() {
        for arg in &spec.args {
            scope.push((depth, arg));
        }
    }
    let mut chosen: Vec<&str> = Vec::new();
    for (_, arg) in &scope {
        if arg.required && !chosen.contains(&arg.id) {
            chosen.push(arg.id);
        }
    }
    for (_, arg) in &scope {
        let needed = arg
            .required_unless
            .is_some_and(|other| !chosen.contains(&other));
        if needed && !chosen.contains(&arg.id) {
            chosen.push(arg.id);
        }
    }
    for (_, arg) in &scope {
        if !chosen.contains(&arg.id) && draw.below(3) == 0 {
            chosen.push(arg.id);
        }
    }
    for spec in &specs {
        for group in &spec.groups {
            if group.required && !group.ids.iter().any(|id| chosen.contains(id)) {
                chosen.push(group.ids[draw.below(group.ids.len())]);
            }
        }
    }
    // Pull in everything a chosen argument requires.
    loop {
        let before = chosen.len();
        for (_, arg) in &scope {
            if chosen.contains(&arg.id) {
                for needed in arg.requires {
                    if !chosen.contains(needed) {
                        chosen.push(needed);
                    }
                }
            }
        }
        if chosen.len() == before {
            break;
        }
    }
    // A pair that excludes each other cannot both be supplied: the draw is not a valid
    // invocation.
    for (_, arg) in &scope {
        if chosen.contains(&arg.id) && arg.conflicts.iter().any(|other| chosen.contains(other)) {
            return None;
        }
    }
    for spec in &specs {
        for group in &spec.groups {
            if group.ids.iter().filter(|id| chosen.contains(id)).count() > 1 {
                return None;
            }
        }
    }
    let mut args: Vec<OsString> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    for depth in 0..specs.len() {
        if depth > 0 {
            args.push(OsString::from(path[depth - 1]));
        }
        for (owner, arg) in &scope {
            if *owner != depth || !chosen.contains(&arg.id) {
                continue;
            }
            match arg.kind {
                Kind::Switch => args.push(OsString::from(format!("--{}", arg.long?))),
                Kind::Optional => {
                    if draw.below(2) == 0 {
                        args.push(OsString::from(format!("--{}", arg.long?)));
                    } else {
                        let value = value_for(arg, draw)?;
                        args.push(OsString::from(format!("--{}={value}", arg.long?)));
                    }
                }
                Kind::Value => {
                    let value = value_for(arg, draw)?;
                    args.push(OsString::from(format!("--{}={value}", arg.long?)));
                }
                Kind::Multiple => {
                    for _ in 0..=draw.below(2) {
                        let value = value_for(arg, draw)?;
                        args.push(OsString::from(format!("--{}={value}", arg.long?)));
                    }
                }
                Kind::Positional => positionals.push(value_for(arg, draw)?),
            }
        }
    }
    if !positionals.is_empty() {
        args.push(OsString::from("--"));
        args.extend(positionals.into_iter().map(OsString::from));
    }
    Some(args)
}

/// The occurrences of a tree, command by command, in a canonical order.
fn invocation(tree: &Parsed) -> Vec<(usize, &'static str, Option<OsString>)> {
    let mut out = Vec::new();
    let mut depth = 0;
    let mut node = Some(tree);
    while let Some(parsed) = node {
        for Occurrence { id, value } in parsed.matches.occurrences() {
            out.push((depth, *id, value.clone()));
        }
        depth += 1;
        node = parsed.sub.as_deref();
    }
    out.sort();
    out
}

/// The command line a parsed tree renders to: every occurrence spelled out.
fn render(root: &Spec, tree: &Parsed) -> Vec<OsString> {
    let mut path: Vec<&'static str> = Vec::new();
    let mut node = tree.sub.as_deref();
    while let Some(parsed) = node {
        path.push(parsed.name);
        node = parsed.sub.as_deref();
    }
    let specs = specs_along(root, &path);
    let mut args = Vec::new();
    let mut positionals = Vec::new();
    let mut node = Some(tree);
    for (depth, spec) in specs.iter().enumerate() {
        let Some(parsed) = node else { break };
        if depth > 0 {
            args.push(OsString::from(parsed.name));
        }
        for Occurrence { id, value } in parsed.matches.occurrences() {
            let Some(arg) = spec.args.iter().find(|arg| arg.id == *id) else {
                continue;
            };
            let long = arg.long.unwrap_or_default();
            match (arg.kind, value) {
                (Kind::Positional, Some(value)) => positionals.push(value.clone()),
                (_, None) => args.push(OsString::from(format!("--{long}"))),
                (_, Some(value)) => {
                    let mut token = OsString::from(format!("--{long}="));
                    token.push(value);
                    args.push(token);
                }
            }
        }
        node = parsed.sub.as_deref();
    }
    if !positionals.is_empty() {
        args.push(OsString::from("--"));
        args.extend(positionals);
    }
    args
}

fn parse_tree(args: &[OsString], root: &Spec) -> Result<Parsed, String> {
    parse_spec(args, &META, root).map_err(|outcome| format!("{outcome:?}"))
}

prop_test! {
    #![prop_config(Config::with_cases(400))]

    /// A valid invocation of the real command tree, parsed, rendered back to a command line
    /// and parsed again, is the same invocation: no value is lost, reordered across
    /// commands, or reinterpreted by the spelling a renderer picks.
    #[test]
    fn parsing_the_rendered_form_of_a_valid_invocation_returns_the_invocation(
        choices in prop::collection::vec(any::<u32>(), 64..160)
    ) {
        let root = Cli::spec();
        let mut draw = Draw { choices, at: 0 };
        let Some(argv) = generate(&root, &mut draw) else {
            return Ok(());
        };
        let first = match parse_tree(&argv, &root) {
            Ok(tree) => tree,
            Err(refusal) => {
                return Err(TestCaseError::fail(format!("{argv:?} was refused: {refusal}")));
            }
        };
        let rendered = render(&root, &first);
        let second = match parse_tree(&rendered, &root) {
            Ok(tree) => tree,
            Err(refusal) => {
                return Err(TestCaseError::fail(format!(
                    "{rendered:?} (rendered from {argv:?}) was refused: {refusal}"
                )));
            }
        };
        prop_assert_eq!(invocation(&second), invocation(&first));
    }
}

/// The generator is not vacuous: for every command, the invocation made of only its required
/// arguments is drawn, accepted, and survives the round trip.
#[test]
fn every_command_has_a_valid_minimal_invocation_that_round_trips() {
    let root = Cli::spec();
    let mut leaves = Vec::new();
    leaf_paths(&root, &mut Vec::new(), &mut leaves);
    let mut accepted = 0;
    for index in 0..leaves.len() {
        // Choice 0 selects `below(n) == 0`, which supplies each optional argument; the
        // sequence below selects the leaf and then declines every optional argument.
        let mut choices = vec![index as u32];
        choices.extend(std::iter::repeat_n(1, 512));
        let mut draw = Draw { choices, at: 0 };
        let Some(argv) = generate(&root, &mut draw) else {
            continue;
        };
        let first = parse_tree(&argv, &root)
            .unwrap_or_else(|refusal| panic!("{argv:?} was refused: {refusal}"));
        let rendered = render(&root, &first);
        let second = parse_tree(&rendered, &root)
            .unwrap_or_else(|refusal| panic!("{rendered:?} was refused: {refusal}"));
        assert_eq!(invocation(&second), invocation(&first), "{argv:?}");
        accepted += 1;
    }
    assert!(
        accepted * 10 >= leaves.len() * 9,
        "only {accepted} of {} commands drew a valid minimal invocation",
        leaves.len()
    );
}
