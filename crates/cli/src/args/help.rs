// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The rendering of usage lines and `--help` text, from the same declarations the parser
//! reads.
//!
//! Documentation text is declared as source doc comments. A paragraph is its lines joined
//! by one space; paragraphs are separated by a blank line. The *summary* of a text is its
//! first paragraph without a trailing period, and it is all `-h` shows. The *full* text
//! is every paragraph, and `--help` shows it. A command whose arguments have a full text
//! longer than their summary, or choices with descriptions, renders `--help` with one
//! block per argument; every other command renders both forms alike.

use super::spec::{Arg, Kind, Spec};

const INDENT: &str = "          ";

/// The paragraphs of a doc comment, each with its lines joined by one space.
fn paragraphs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            if !current.is_empty() {
                out.push(current.join(" "));
                current.clear();
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        out.push(current.join(" "));
    }
    out
}

/// The summary of a doc comment: its first paragraph without a trailing period.
pub(crate) fn summary(text: &str) -> String {
    let first = paragraphs(text).into_iter().next().unwrap_or_default();
    match first.strip_suffix('.') {
        Some(stripped) if !stripped.ends_with('.') => stripped.to_owned(),
        _ => first,
    }
}

/// The full text of a doc comment when it holds more than one paragraph.
fn full(text: &str) -> Option<Vec<String>> {
    let all = paragraphs(text);
    (all.len() > 1).then_some(all)
}

/// Whether `arg` has a full text longer than its summary or described choices.
fn is_verbose(arg: &Arg) -> bool {
    full(arg.help).is_some() || has_docs(arg)
}

fn has_docs(arg: &Arg) -> bool {
    (arg.possible)().iter().any(|(_, doc)| !doc.is_empty())
}

/// Whether the command's own text, subcommand or arguments have a full form.
fn has_full_form(text: &str, spec: &Spec, globals: &[&Arg]) -> bool {
    full(text).is_some()
        || spec
            .args
            .iter()
            .chain(globals.iter().copied())
            .any(is_verbose)
}

/// The usage line of a command: its path, its options and positionals, and its subcommand
/// placeholder.
pub(crate) fn usage_line(path: &str, spec: &Spec) -> String {
    let mut line = format!("Usage: {path}");
    // Every command accepts `--help`, so the options placeholder is always present.
    line.push_str(" [OPTIONS]");
    for arg in spec
        .args
        .iter()
        .filter(|arg| arg.kind != Kind::Positional && arg.required)
    {
        line.push(' ');
        line.push_str(&arg.display());
    }
    for group in spec.groups.iter().filter(|group| group.required) {
        let members: Vec<String> = group
            .ids
            .iter()
            .filter_map(|id| spec.args.iter().find(|arg| arg.id == *id))
            .map(Arg::display)
            .collect();
        line.extend([" <", &members.join("|"), ">"]);
    }
    for arg in spec.args.iter().filter(|arg| arg.kind == Kind::Positional) {
        let (open, close) = if arg.required { ('<', '>') } else { ('[', ']') };
        line.extend([" ", &open.to_string(), arg.value_name, &close.to_string()]);
    }
    if spec.subcommands.is_some() {
        line.push_str(" <COMMAND>");
    }
    line
}

/// The complete `--help` (`long`) or `-h` text of a command.
pub(crate) fn help_text(
    path: &str,
    text: &str,
    spec: &Spec,
    globals: &[&Arg],
    long: bool,
) -> String {
    let has_full = has_full_form(text, spec, globals);
    let verbose = long && has_full;
    let mut out = String::new();
    let about = if verbose {
        full(text).map_or_else(|| summary(text), |all| all.join("\n\n"))
    } else {
        summary(text)
    };
    if !about.is_empty() {
        out.extend([about.as_str(), "\n\n"]);
    }
    out.push_str(&usage_line(path, spec));
    out.push('\n');
    if let Some(variants) = &spec.subcommands {
        let help_name = "help";
        let width = variants
            .iter()
            .map(|variant| variant.name.len())
            .chain([help_name.len()])
            .max()
            .unwrap_or(0);
        out.push_str("\nCommands:\n");
        for variant in variants {
            push_command(&mut out, variant.name, &summary(variant.summary), width);
        }
        push_command(
            &mut out,
            help_name,
            "Print this message or the help of the given subcommand(s)",
            width,
        );
    }
    let positionals: Vec<&Arg> = spec
        .args
        .iter()
        .filter(|arg| arg.kind == Kind::Positional)
        .collect();
    if !positionals.is_empty() {
        out.push_str("\nArguments:\n");
        let width = positionals
            .iter()
            .map(|arg| positional_name(arg).len())
            .max()
            .unwrap_or(0);
        push_entries(&mut out, &positionals, verbose, Some(width));
    }
    out.push_str("\nOptions:\n");
    let options: Vec<&Arg> = spec
        .args
        .iter()
        .chain(globals.iter().copied())
        .filter(|arg| arg.kind != Kind::Positional)
        .collect();
    push_entries(&mut out, &options, verbose, None);
    let print_help = if has_full && !verbose {
        "Print help (see more with '--help')"
    } else if verbose {
        "Print help (see a summary with '-h')"
    } else {
        "Print help"
    };
    if verbose && !options.is_empty() {
        out.push('\n');
    }
    out.extend(["  -h, --help\n", INDENT, print_help, "\n"]);
    if verbose {
        out.push('\n');
    }
    out.extend(["  -V, --version\n", INDENT, "Print version\n"]);
    out
}

fn push_command(out: &mut String, name: &str, summary: &str, width: usize) {
    let pad = " ".repeat(width.saturating_sub(name.len()));
    out.extend(["  ", name, &pad, "  ", summary, "\n"]);
}

fn positional_name(arg: &Arg) -> String {
    if arg.required {
        format!("<{}>", arg.value_name)
    } else {
        format!("[{}]", arg.value_name)
    }
}

fn option_name(arg: &Arg) -> String {
    let long = arg.long.unwrap_or_default();
    match arg.kind {
        Kind::Switch => format!("      --{long}"),
        Kind::Optional => format!("      --{long}[=<{}>]", arg.value_name),
        _ => format!("      --{long} <{}>", arg.value_name),
    }
}

/// The bracketed notes that follow an argument's help: its default and its choices.
fn notes(arg: &Arg, with_choices: bool) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(default) = arg.default {
        notes.push(format!("[default: {default}]"));
    }
    let possible = (arg.possible)();
    if with_choices && !possible.is_empty() {
        let names: Vec<&str> = possible.iter().map(|(name, _)| *name).collect();
        notes.push(format!("[possible values: {}]", names.join(", ")));
    }
    notes
}

fn push_entries(out: &mut String, args: &[&Arg], verbose: bool, inline_width: Option<usize>) {
    for (index, arg) in args.iter().enumerate() {
        if verbose && index > 0 {
            out.push('\n');
        }
        let name = if arg.kind == Kind::Positional {
            format!("  {}", positional_name(arg))
        } else {
            option_name(arg)
        };
        if verbose {
            push_verbose(out, &name, arg);
            continue;
        }
        let line = std::iter::once(summary(arg.help))
            .chain(notes(arg, true))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(width) = inline_width {
            let pad = " ".repeat(width.saturating_sub(name.len() - 2));
            out.extend([name.as_str(), &pad, "  ", &line, "\n"]);
        } else {
            out.extend([name.as_str(), "\n", INDENT, &line, "\n"]);
        }
    }
}

fn push_verbose(out: &mut String, name: &str, arg: &Arg) {
    out.extend([name, "\n"]);
    let body: Vec<String> = full(arg.help)
        .unwrap_or_else(|| vec![summary(arg.help)])
        .into_iter()
        .filter(|paragraph| !paragraph.is_empty())
        .collect();
    for (index, paragraph) in body.iter().enumerate() {
        if index > 0 {
            out.extend([INDENT, "\n"]);
        }
        out.extend([INDENT, paragraph, "\n"]);
    }
    let possible = (arg.possible)();
    let listed = has_docs(arg);
    if listed {
        if !body.is_empty() {
            out.push('\n');
        }
        out.extend([INDENT, "Possible values:\n"]);
        let width = possible
            .iter()
            .map(|(name, _)| name.len())
            .max()
            .unwrap_or(0);
        for (value, doc) in &possible {
            if doc.is_empty() {
                out.extend([INDENT, "- ", value, "\n"]);
            } else {
                let pad = " ".repeat(width - value.len());
                out.extend([INDENT, "- ", value, ":", &pad, " ", doc, "\n"]);
            }
        }
    }
    let notes = notes(arg, !listed);
    if notes.is_empty() {
        if body.is_empty() && !listed {
            out.extend([INDENT, "\n"]);
        }
        return;
    }
    if !body.is_empty() || listed {
        out.extend([INDENT, "\n"]);
    }
    for note in notes {
        out.extend([INDENT, &note, "\n"]);
    }
}
