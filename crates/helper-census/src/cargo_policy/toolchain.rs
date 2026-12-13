// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Toolchain selection: `rust-toolchain.toml` names the floating `nightly`
//! channel, and every workflow job that installs a toolchain installs that
//! channel or says otherwise through `RUSTUP_TOOLCHAIN`.
//!
//! Nightly clippy and rustdoc carry lints stable lacks, and a dated channel
//! freezes that analysis surface as of one day, so a date or an exact release
//! in the pin is drift. Byte determinism is a property of the code, proved by
//! the goldens on whatever compiler runs them, and is no reason to freeze.
//!
//! `dtolnay/rust-toolchain` selects with `rustup default`, which loses to
//! `rust-toolchain.toml`, so an install step naming another toolchain
//! silently runs the pin. Only `RUSTUP_TOOLCHAIN` outranks the pin: set on
//! the install step, on one of the three steps after it, or at workflow
//! level. A step is one YAML sequence item, split by indentation, so a
//! neighbouring job's environment cannot excuse a drifting install.

use super::evidence::{Error, Evidence, TomlTable};
use super::{Glob, Outcome};
use crate::toml::Value;

/// The one channel this workspace develops and gates on.
const FLOATING_CHANNEL: &str = "nightly";
const WORKFLOWS: &str = ".github/workflows";

/// The channel the pin names, or why it is not the floating nightly.
fn pinned_channel(document: &TomlTable) -> Result<&str, String> {
    let Some(Value::Table(toolchain)) = document.get("toolchain") else {
        return Err("rust-toolchain.toml: no [toolchain] channel = \"...\" found".to_owned());
    };
    let Some(Value::Str(channel)) = toolchain.get("channel") else {
        return Err("rust-toolchain.toml: no [toolchain] channel = \"...\" found".to_owned());
    };
    if channel == FLOATING_CHANNEL {
        return Ok(channel);
    }
    if dated(channel) || release(channel) {
        return Err(format!(
            "rust-toolchain.toml: channel = \"{channel}\" is frozen. It pins the lint and \
             borrow-checker surface to a single day, so every check that gets sharper afterwards \
             stops being a finding and becomes invisible debt while the gates still report green. \
             Byte determinism is a property of the code, proved by the goldens and vectors on \
             whatever compiler runs them; a golden that moves under a compiler bump is a \
             serializer defect to fix. Use channel = \"{FLOATING_CHANNEL}\"."
        ));
    }
    Err(format!(
        "rust-toolchain.toml: channel = \"{channel}\" is not the development channel. Nightly \
         clippy and rustdoc carry lints the other channels lack, and its default borrow checker \
         is the stronger one; the `msrv` CI job holds the stable floor. Use channel = \
         \"{FLOATING_CHANNEL}\"."
    ))
}

/// `nightly-2026-09-02` and its beta and stable spellings.
fn dated(channel: &str) -> bool {
    ["nightly-", "beta-", "stable-"].iter().any(|prefix| {
        channel.strip_prefix(prefix).is_some_and(|date| {
            let bytes = date.as_bytes();
            bytes.len() == 10
                && bytes.iter().enumerate().all(|(index, byte)| {
                    if index == 4 || index == 7 {
                        *byte == b'-'
                    } else {
                        byte.is_ascii_digit()
                    }
                })
        })
    })
}

/// `1.96`, `1.96.0`, `1.96.0-x86_64-unknown-linux-gnu`: an exact release.
fn release(channel: &str) -> bool {
    let mut parts = channel.splitn(2, '.');
    let (Some(major), Some(rest)) = (parts.next(), parts.next()) else {
        return false;
    };
    let minor: String = rest.chars().take_while(char::is_ascii_digit).collect();
    !major.is_empty() && major.bytes().all(|byte| byte.is_ascii_digit()) && !minor.is_empty()
}

fn leading_whitespace(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// The indentation of a YAML sequence item (`  - `), if `line` is one.
fn list_item(line: &str) -> Option<usize> {
    let indent = leading_whitespace(line);
    let rest = &line[indent..];
    let mut chars = rest.chars();
    (chars.next() == Some('-') && chars.next().is_some_and(char::is_whitespace)).then_some(indent)
}

/// A workflow split into YAML sequence items. An item ends at the next item
/// at the same or a shallower indent, or at the next non-blank line indented
/// no deeper than its marker.
///
/// Each block carries the number of the job it belongs to. The number
/// advances at a non-blank, non-item line indented shallower than the
/// shallowest item marker seen so far in the job: that is where one job's
/// `steps:` list ends and the next job's keys begin.
fn steps(text: &str) -> Vec<(usize, String)> {
    let mut blocks = Vec::new();
    let mut current: Option<(usize, String)> = None;
    let mut indent = 0;
    let mut base = usize::MAX;
    let mut job = 0;
    for line in text.split_inclusive('\n') {
        let item = list_item(line);
        let content = !line.trim().is_empty();
        let boundary = content && !line.trim_start().starts_with('#');
        if item.is_none() && boundary && leading_whitespace(line) < base {
            if base != usize::MAX {
                job += 1;
            }
            base = usize::MAX;
        }
        if let Some((owner, open)) = current.take() {
            let ends = item.is_some_and(|depth| depth <= indent)
                || (content && leading_whitespace(line) <= indent && item.is_none());
            if ends {
                blocks.push((owner, open));
            } else {
                current = Some((owner, open));
            }
        }
        if let Some(depth) = item {
            current = Some((job, line.to_owned()));
            indent = depth;
            base = base.min(depth);
        } else if let Some((_, open)) = current.as_mut() {
            open.push_str(line);
        }
    }
    blocks.extend(current);
    blocks
}

/// The value of the first `KEY: value` line in `text`, quotes removed.
fn keyed_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let value = line
            .trim_start()
            .strip_prefix(key)?
            .strip_prefix(':')?
            .trim_start();
        let value = value.strip_prefix(['"', '\'']).unwrap_or(value);
        let end = value
            .find(|character: char| {
                character == '"'
                    || character == '\''
                    || character == '#'
                    || character.is_whitespace()
            })
            .unwrap_or(value.len());
        (end > 0).then(|| &value[..end])
    })
}

/// The `RUSTUP_TOOLCHAIN` a column-0 workflow `env:` block sets.
fn workflow_escape(text: &str) -> Option<&str> {
    let lines: Vec<&str> = text.split('\n').collect();
    for (index, line) in lines.iter().enumerate() {
        if *line != "env:" {
            continue;
        }
        for following in &lines[index + 1..] {
            if !following.starts_with([' ', '\t']) {
                break;
            }
            if let Some(value) = keyed_value(following, "RUSTUP_TOOLCHAIN") {
                return Some(value);
            }
        }
    }
    None
}

/// One problem per toolchain install step that drifts from `channel`.
fn audit(text: &str, channel: &str) -> Vec<String> {
    let blocks = steps(text);
    let file_escape = workflow_escape(text);
    let mut problems = Vec::new();
    for (index, (job, body)) in blocks.iter().enumerate() {
        let installs = body.lines().any(|line| {
            line.find("uses:").is_some_and(|at| {
                line[at + "uses:".len()..]
                    .trim_start()
                    .trim_start_matches(['"', '\''])
                    .starts_with("dtolnay/rust-toolchain@")
            })
        });
        if !installs {
            continue;
        }
        let Some(name) = keyed_value(body, "toolchain") else {
            problems.push(
                "installs the action default (stable) with no explicit `toolchain:` input"
                    .to_owned(),
            );
            continue;
        };
        if name == channel {
            continue;
        }
        let following: String = blocks[index + 1..blocks.len().min(index + 4)]
            .iter()
            .take_while(|(next, _)| next == job)
            .map(|(_, text)| text.as_str())
            .collect();
        let escape = keyed_value(body, "RUSTUP_TOOLCHAIN")
            .or_else(|| keyed_value(&following, "RUSTUP_TOOLCHAIN"))
            .or(file_escape);
        match escape {
            None => problems.push(format!(
                "installs `{name}` but the repo pins `{channel}`, and nothing sets\n      \
                 RUSTUP_TOOLCHAIN -- `rustup default` loses to rust-toolchain.toml,\n      \
                 so cargo would silently run `{channel}` instead of `{name}`"
            )),
            Some(selected) if selected != name => problems.push(format!(
                "installs `{name}` but RUSTUP_TOOLCHAIN selects `{selected}`"
            )),
            Some(_) => {}
        }
    }
    problems
}

/// Check the pin and every workflow against it.
pub(super) fn check(evidence: &mut Evidence) -> Result<Outcome, Error> {
    let document = evidence.toml("rust-toolchain.toml")?;
    let channel = match pinned_channel(&document) {
        Ok(channel) => channel.to_owned(),
        Err(problem) => return Ok(Outcome::failed(vec![problem])),
    };
    let directory = evidence.root().join(WORKFLOWS);
    let entries = std::fs::read_dir(&directory).map_err(|cause| Error::Read {
        path: directory.clone(),
        cause,
    })?;
    let pattern = Glob::new("*.y*ml")?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|cause| Error::Read {
            path: directory.clone(),
            cause,
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if pattern.matches(&name)? {
            names.push(name);
        }
    }
    names.sort();
    let mut failures = Vec::new();
    for name in &names {
        let relative = format!("{WORKFLOWS}/{name}");
        let text = evidence.text(&relative)?;
        for problem in audit(&text, &channel) {
            failures.push(format!("  {relative}: {problem}"));
        }
    }
    if failures.is_empty() {
        return Ok(Outcome::passed(format!(
            "toolchain: every workflow agrees with the `{channel}` pin ({} workflows)",
            names.len()
        )));
    }
    failures.insert(
        0,
        format!("Toolchain drift: rust-toolchain.toml pins `{channel}`, but:"),
    );
    Ok(Outcome::failed(failures))
}

fn pin(channel: &str) -> TomlTable {
    super::fixture_toml(&format!("[toolchain]\nchannel = \"{channel}\"\n"))
}

/// Each refusal beside the valid neighbour that must still pass.
pub(super) fn self_test_cases() -> Vec<(&'static str, bool)> {
    let drifting = "jobs:\n  a:\n    steps:\n      - uses: dtolnay/rust-toolchain@abc # v1\n        with:\n          toolchain: \"1.98\"\n";
    let matching = "jobs:\n  a:\n    steps:\n      - uses: dtolnay/rust-toolchain@abc # v1\n        with:\n          toolchain: \"nightly\"\n          targets: wasm32-unknown-unknown\n";
    let far_away = format!(
        "{drifting}\n  b:\n    steps:\n      - name: Unrelated\n        run: true\n      - name: Also unrelated\n        run: true\n      - name: Still unrelated\n        run: true\n      - name: Far away\n        run: true\n        env:\n          RUSTUP_TOOLCHAIN: \"1.98\"\n"
    );
    let blank_env = format!("env:\n{}{drifting}", " \t\n".repeat(40));
    let frozen_refused = ["nightly-2026-09-02", "beta-2026-09-02", "1.96", "1.96.0"]
        .iter()
        .all(|channel| pinned_channel(&pin(channel)).is_err());
    vec![
        ("toolchain: a drifting install step is caught", !audit(drifting, "nightly").is_empty()),
        (
            "toolchain: an escape on the install step itself passes",
            audit(&format!("{drifting}        env:\n          RUSTUP_TOOLCHAIN: \"1.98\"\n"), "nightly").is_empty(),
        ),
        (
            "toolchain: an escape on the following run step passes",
            audit(
                &format!("{drifting}\n      - name: Check\n        run: cargo check\n        env:\n          RUSTUP_TOOLCHAIN: \"1.98\"\n"),
                "nightly",
            )
            .is_empty(),
        ),
        (
            "toolchain: a workflow-level escape passes",
            audit(&format!("env:\n  RUSTUP_TOOLCHAIN: \"1.98\"\n\n{drifting}"), "nightly").is_empty(),
        ),
        (
            "toolchain: an env block with no RUSTUP_TOOLCHAIN excuses nothing",
            !audit(&blank_env, "nightly").is_empty(),
        ),
        (
            "toolchain: a distant job's env does not excuse a drifting step",
            !audit(&far_away, "nightly").is_empty(),
        ),
        (
            "toolchain: an adjacent job's escape does not excuse a drifting step",
            !audit(
                &format!("{drifting}  b:\n    runs-on: x\n    steps:\n      - name: Check\n        run: true\n        env:\n          RUSTUP_TOOLCHAIN: \"1.98\"\n"),
                "nightly",
            )
            .is_empty(),
        ),
        (
            "toolchain: a quoted action reference is still an install step",
            !audit(&drifting.replace("uses: dtolnay", "uses: \"dtolnay").replace("@abc", "@abc\""), "nightly")
                .is_empty()
                && audit(matching, "nightly").is_empty(),
        ),
        (
            "toolchain: a job-level comment between steps does not end the lookahead",
            audit(
                &format!("{drifting}\n  # a comment at job-key depth\n      - name: Check\n        run: cargo check\n        env:\n          RUSTUP_TOOLCHAIN: \"1.98\"\n"),
                "nightly",
            )
            .is_empty(),
        ),
        (
            "toolchain: single-quoted values compare unquoted",
            audit(&drifting.replace("\"1.98\"", "'nightly'"), "nightly").is_empty(),
        ),
        (
            "toolchain: an implicit stable install is caught",
            !audit("jobs:\n  a:\n    steps:\n      - uses: dtolnay/rust-toolchain@abc # v1\n\n", "nightly").is_empty(),
        ),
        ("toolchain: a matching step passes", audit(matching, "nightly").is_empty()),
        (
            "toolchain: back-to-back matching steps pass",
            audit(&format!("{matching}{matching}"), "nightly").is_empty(),
        ),
        ("toolchain: dated and exact-release channels are refused", frozen_refused),
        (
            "toolchain: stable and beta channels are refused",
            pinned_channel(&pin("stable")).is_err() && pinned_channel(&pin("beta")).is_err(),
        ),
        (
            "toolchain: the floating nightly is accepted",
            pinned_channel(&pin("nightly")) == Ok("nightly"),
        ),
    ]
}
