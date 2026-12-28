// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Supply-chain policy for GitHub Actions workflows and release downloads.

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::wasm_bindgen_release;
use purrdf_lex::{
    json::{self, Value},
    yaml,
};

mod proof_grammar;
mod self_tests;

pub(crate) use self_tests::self_test_cases;

use proof_grammar::{
    CasePaths, DigestProofState, InterpreterHooks, ProofEnvironment, RunStep, SriProofState,
    artifact_use_environment_is_data, case_branch, case_end, case_start, errexit_transition,
    merge_sri_states, nested_shell_execution, persistent_shell_state_change, proof_environment_at,
    run_steps, update_interpreter_hooks,
};

const INVENTORY: &str = ".github/release-downloads.tsv";
/// The acquisition whose archive must be of the release `Cargo.lock` holds.
const WASM_BINDGEN_KEY: &str = "wasm-bindgen-cli";

#[derive(Debug)]
pub(crate) struct WorkflowSecurityError {
    path: PathBuf,
    source: io::Error,
}

impl fmt::Display for WorkflowSecurityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.path.display(), self.source)
    }
}

impl Error for WorkflowSecurityError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

fn io_error(path: &Path, source: io::Error) -> WorkflowSecurityError {
    WorkflowSecurityError {
        path: path.to_owned(),
        source,
    }
}

/// Check the repository's workflow and release-download policy.
pub(crate) fn run(root: &Path) -> Result<ExitCode, WorkflowSecurityError> {
    let findings = findings(root)?;
    if findings.is_empty() {
        println!(
            "OK: workflow actions, privileged package selectors, and release downloads are pinned"
        );
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!(
            "helper-census --workflow-security: {} finding(s)",
            findings.len()
        );
        for finding in findings {
            eprintln!("  {finding}");
        }
        Ok(ExitCode::FAILURE)
    }
}

fn findings(root: &Path) -> Result<Vec<String>, WorkflowSecurityError> {
    let workflows = yaml_files(&root.join(".github/workflows"))?;
    let actions = yaml_files(&root.join(".github/actions"))?;
    let mut findings = Vec::new();
    let inventory = read(&root.join(INVENTORY))?;
    let records = parse_inventory(&inventory, &mut findings);
    check_inventory_records(
        &records,
        |path| {
            let path = root.join(path);
            if path.is_file() {
                read(&path).map(Some)
            } else {
                Ok(None)
            }
        },
        &mut findings,
    )?;
    for path in workflows.iter().chain(&actions) {
        let text = read(path)?;
        check_action_pins(root, path, &text, &mut findings);
        check_selected_source_actions(root, path, &text, &mut findings);
        check_package_selectors(root, path, &text, &mut findings);
        let source_path = display(root, path).to_string_lossy();
        if should_scan_acquisitions(path, actions.contains(path), &source_path, &records, &text) {
            check_acquisition_inventory(root, path, &text, &records, &mut findings);
        }
        if actions.contains(path) || is_release_workflow(path) {
            check_runtime_selectors(root, path, &text, &mut findings);
        }
    }
    for path in &workflows {
        if is_release_workflow(path) {
            continue;
        }
        let text = read(path)?;
        check_privileged_runtime_selectors(root, path, &text, &mut findings);
    }
    findings.sort();
    Ok(findings)
}

fn should_scan_acquisitions(
    path: &Path,
    is_action: bool,
    source_path: &str,
    records: &[InventoryRecord<'_>],
    text: &str,
) -> bool {
    is_action
        || is_release_workflow(path)
        || records.iter().any(|record| record.source == source_path)
        || workflow_has_privilege(text)
}

#[derive(Clone, Copy)]
struct InventoryRecord<'a> {
    line: usize,
    name: &'a str,
    key: &'a str,
    source: &'a str,
    selector: &'a str,
    kind: &'a str,
    verification: &'a str,
}

fn check_acquisition_inventory(
    root: &Path,
    path: &Path,
    text: &str,
    records: &[InventoryRecord<'_>],
    findings: &mut Vec<String>,
) {
    let source = display(root, path).to_string_lossy();
    let Ok(document) = yaml::read(text) else {
        return;
    };
    let steps = run_steps(&document);
    for step in &steps {
        let logical = logical_lines(step.script);
        for (index, (line, command)) in logical.iter().enumerate() {
            if !acquires_code(command) {
                continue;
            }
            let marker = index
                .checked_sub(1)
                .and_then(|previous| acquisition_marker(&logical[previous].1));
            let Some(key) = marker else {
                findings.push(format!(
                    "{}:{line}: code acquisition has no immediately preceding `# release-download: KEY` marker",
                    display(root, path).display()
                ));
                continue;
            };
            let matching: Vec<_> = records
                .iter()
                .filter(|record| record.source == source && record.key == key)
                .collect();
            if matching.is_empty() {
                findings.push(format!(
                    "{}:{line}: acquisition marker `{key}` has no release-download inventory record",
                    display(root, path).display()
                ));
                continue;
            }
            for record in matching {
                if !record_is_bound(record, &logical, index, step) {
                    findings.push(format!(
                        "{}:{line}: acquisition marker `{key}` does not bind `{}` and its verification before use",
                        display(root, path).display(), record.name
                    ));
                }
            }
        }
    }
    for step in &steps {
        for (line, command) in logical_lines(step.script) {
            let Some(key) = acquisition_marker(&command) else {
                continue;
            };
            if !records
                .iter()
                .any(|record| record.source == source && record.key == key)
            {
                findings.push(format!(
                    "{}:{line}: release-download marker `{key}` has no inventory record",
                    display(root, path).display()
                ));
            }
        }
    }
}

fn record_is_bound(
    record: &InventoryRecord<'_>,
    commands: &[(usize, String)],
    acquisition: usize,
    step: &RunStep<'_>,
) -> bool {
    let command = shell_code(&commands[acquisition].1);
    if record.kind == "registry-metadata" {
        // The fetch is a command substitution, which the general grammar refuses;
        // this kind checks its own, narrower grammar.
        return registry_metadata_proof(command, commands, acquisition, record);
    }
    let parsed = ParsedShell::new(command);
    if !parsed.separators.is_empty()
        || parsed
            .invocations
            .iter()
            .any(|invocation| shell_program_with_context(invocation, None).is_err())
        || nested_shell_execution(command)
        || persistent_shell_state_change(command)
    {
        return false;
    }
    let paired_selector = commands[..acquisition].iter().any(|(_, candidate)| {
        let code = shell_code(candidate);
        !code.is_empty() && code.contains(record.selector) && code.contains(record.verification)
    });
    let selector_bound = command.contains(record.selector)
        || (record.kind == "lockfile"
            && record.selector == "cargo package --locked"
            && cargo_package_command(command));
    if !selector_bound
        && !((command.contains("$file")
            || command.contains("$artifact")
            || command.contains("$rust_artifact")
            || command.contains("$uv_url"))
            && paired_selector)
    {
        return false;
    }
    match record.kind {
        "sha256" => digest_proof_before_use(
            commands,
            acquisition,
            step,
            record.selector,
            record.verification,
            paired_selector,
        ),
        "sha512-sri" => sri_proof_before_use(commands, acquisition, step, record.verification),
        "lockfile" => lockfile_proof(commands, acquisition, record.verification),
        "digest-lock" => {
            digest_lock_proof(commands, acquisition, record.verification, record.selector)
        }
        "archive-lock" => archive_lock_proof(commands, acquisition, record.verification),
        "source-lock" => source_lock_proof(commands, acquisition, record.verification),
        "registry-attestation" => {
            let proof: Vec<_> = record.verification.split('|').collect();
            let Some(artifact) = acquisition_artifact(command) else {
                return false;
            };
            proof.len() >= 4
                && proof[..2].iter().all(|required| {
                    commands[..acquisition].iter().any(|(_, candidate)| {
                        !is_comment(candidate)
                            && candidate.contains("$(")
                            && candidate.contains(required)
                    })
                })
                && commands[acquisition + 1..].iter().any(|(_, candidate)| {
                    executes_tool(candidate, "sha256sum")
                        && candidate.contains(artifact.as_str())
                        && candidate.contains("$checksum")
                })
                && commands[acquisition + 1..].iter().any(|(_, candidate)| {
                    candidate.contains(artifact.as_str())
                        && executes_tool(candidate, "gh")
                        && proof[2..]
                            .iter()
                            .all(|required| candidate.contains(required))
                })
        }
        _ => false,
    }
}

/// The only registry metadata endpoints a `registry-metadata` record may name.
const REGISTRY_METADATA_PREFIXES: &[&str] = &["https://pypi.org/pypi/"];

/// The token with any surrounding quote removed.
fn bare_shell_token(token: &str) -> &str {
    token.trim_matches(['"', '\''])
}

/// Whether a `curl` fetch reads only registry metadata that jq alone consumes.
///
/// The fetch must be an HTTPS-only `curl` of one URL under the record's allowed
/// prefix, assigned to a variable, with no output file, config file or
/// redirection. It must be the only network command in its step, and the
/// variable may afterwards be tested for emptiness, reset, or given to jq as a
/// here-string, and nothing else.
fn registry_metadata_proof(
    command: &str,
    commands: &[(usize, String)],
    acquisition: usize,
    record: &InventoryRecord<'_>,
) -> bool {
    let prefix = record.verification;
    if !REGISTRY_METADATA_PREFIXES.contains(&prefix) {
        return false;
    }
    let code = shell_code(command);
    if code.contains(['>', '<', '`', '|', ';', '&', '\n', '\\']) || code.contains("${{") {
        return false;
    }
    let Some((variable, rest)) = code.split_once("=\"$(") else {
        return false;
    };
    let Some(inner) = rest.strip_suffix(")\"") else {
        return false;
    };
    if variable.is_empty()
        || !variable
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || inner.contains(")\"")
        || inner.contains("$(")
    {
        return false;
    }
    let tokens = shell_tokens(inner);
    let bare: Vec<&str> = tokens.iter().map(|token| bare_shell_token(token)).collect();
    let curl = match bare.as_slice() {
        ["curl", ..] => 0,
        ["timeout", seconds, "curl", ..]
            if !seconds.is_empty() && seconds.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            2
        }
        _ => return false,
    };
    let Some(url) = curl_transfer_url(&bare[curl + 1..]) else {
        return false;
    };
    if !inner.contains(record.selector)
        || !url.starts_with(prefix)
        || url.contains(['@', ' '])
        || url.contains("$(")
    {
        return false;
    }
    let plain = format!("${variable}");
    let braced = format!("${{{variable}}}");
    commands.iter().enumerate().all(|(index, (_, other))| {
        if index == acquisition {
            return true;
        }
        let other = shell_code(other);
        if other.is_empty() {
            return true;
        }
        if acquires_code(other) {
            return false;
        }
        let Some(uses) = variable_uses(other, variable) else {
            return false;
        };
        if index < acquisition || uses == 0 {
            return true;
        }
        if uses != 1 || nested_shell_execution(other) {
            return false;
        }
        let tokens = shell_tokens(other);
        let words: Vec<&str> = tokens.iter().map(|token| bare_shell_token(token)).collect();
        let reference = [plain.as_str(), braced.as_str()];
        let program = words.iter().find(|word| {
            !matches!(
                **word,
                "if" | "elif" | "while" | "until" | "then" | "do" | "!"
            )
        });
        let jq_here_string = program == Some(&"jq")
            && words
                .windows(2)
                .any(|pair| pair[0] == "<<<" && reference.contains(&pair[1]));
        let emptiness_test = words.windows(4).any(|quad| {
            quad[0] == "[["
                && matches!(quad[1], "-z" | "-n")
                && reference.contains(&quad[2])
                && quad[3] == "]]"
        });
        jq_here_string || emptiness_test
    })
}

/// The one transfer URL of a `curl` invocation whose options are all understood, or `None`.
///
/// Only options that cannot redirect the request, name another destination, or change what
/// is read or written are accepted; any other option, and any number of operands but one, is
/// refused, so the operand it returns is the URL curl transfers from.
fn curl_transfer_url<'a>(arguments: &[&'a str]) -> Option<&'a str> {
    const PLAIN: &[&str] = &[
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--tlsv1.2",
        "--tlsv1.3",
    ];
    const WITH_OPERAND: &[&str] = &[
        "--max-time",
        "--connect-timeout",
        "--retry",
        "--retry-delay",
    ];
    let mut operands = Vec::new();
    let mut https_only = false;
    let mut fail = false;
    let mut remaining = arguments.iter().copied();
    while let Some(argument) = remaining.next() {
        if argument == "--proto" {
            https_only = remaining.next() == Some("=https");
            if !https_only {
                return None;
            }
        } else if argument == "--proto=https" {
            https_only = true;
        } else if PLAIN.contains(&argument) {
            fail |= argument == "--fail";
        } else if WITH_OPERAND.contains(&argument) {
            let value = remaining.next()?;
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
        } else if argument.starts_with('-') {
            return None;
        } else {
            operands.push(argument);
        }
    }
    match operands.as_slice() {
        [url] if https_only && fail && url.starts_with("https://") => Some(url),
        _ => None,
    }
}

/// How many times `code` expands `variable` as `$variable` or `${variable}`, or `None` when it
/// expands it in a form that can carry the value elsewhere (`${variable:-}`, `${variable%x}`,
/// `${variable[0]}`) and so cannot be followed.
fn variable_uses(code: &str, variable: &str) -> Option<usize> {
    let mut uses = 0;
    for (start, _) in code.match_indices('$') {
        let rest = &code[start + 1..];
        if let Some(braced) = rest.strip_prefix('{') {
            let Some(after) = braced.strip_prefix(variable) else {
                continue;
            };
            if after.starts_with('}') {
                uses += 1;
            } else if !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
                return None;
            }
        } else if let Some(after) = rest.strip_prefix(variable)
            && !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        {
            uses += 1;
        }
    }
    Some(uses)
}

fn digest_proof_before_use(
    commands: &[(usize, String)],
    acquisition: usize,
    step: &RunStep<'_>,
    selector: &str,
    digest: &str,
    paired_selector: bool,
) -> bool {
    let Some(artifact) = acquisition_artifact(&commands[acquisition].1) else {
        return false;
    };
    let environment = proof_environment_at(step, commands, acquisition);
    let mut state = DigestProofState {
        verified: false,
        fail_stop: environment.fail_stop,
        environment_sealed: environment.sealed,
        interpreter_hooks: environment.interpreter_hooks,
    };
    let mut saw_proof = false;
    let mut saw_use = false;
    let mut case = None;
    for (_, command) in &commands[acquisition + 1..] {
        let code = shell_code(command);
        if code.is_empty() {
            continue;
        }
        if case_start(code) {
            if case.is_some() {
                return false;
            }
            case = Some(CasePaths::new(state));
            continue;
        }
        if case.as_ref().is_some_and(CasePaths::expects_branch) && case_branch(code) {
            let Some(paths) = case.as_mut() else {
                return false;
            };
            state = paths.begin_branch(state, code);
            continue;
        }
        if code.trim() == ";;" {
            let Some(paths) = case.as_mut() else {
                return false;
            };
            paths.close_branch(state);
            continue;
        }
        if case_end(code) {
            let Some(paths) = case.take() else {
                return false;
            };
            state = paths.finish(state, |states| DigestProofState {
                verified: states.iter().all(|branch| branch.verified),
                fail_stop: states.iter().all(|branch| branch.fail_stop),
                environment_sealed: states.iter().all(|branch| branch.environment_sealed),
                interpreter_hooks: InterpreterHooks {
                    node: states.iter().all(|branch| branch.interpreter_hooks.node),
                    python: states.iter().all(|branch| branch.interpreter_hooks.python),
                    rust: states.iter().all(|branch| branch.interpreter_hooks.rust),
                },
            });
            continue;
        }
        if let Some(enabled) = errexit_transition(code) {
            state.fail_stop = enabled;
            continue;
        }
        if persistent_shell_state_change(code) {
            state.environment_sealed = false;
            state.verified = false;
            continue;
        }
        update_interpreter_hooks(code, &mut state.interpreter_hooks);
        if state.fail_stop
            && state.environment_sealed
            && enforces_sha256(
                commands,
                acquisition,
                code,
                &artifact,
                selector,
                digest,
                paired_selector,
            )
        {
            state.verified = true;
            saw_proof = true;
            continue;
        }
        if canonical_artifact_use(code, &artifact) {
            if !state.verified
                || !state.environment_sealed
                || !artifact_use_environment_is_data(state.interpreter_hooks, code)
            {
                return false;
            }
            saw_use = true;
            state.verified = false;
            continue;
        }
        if canonical_artifact_mutation(code, &artifact) {
            state.verified = false;
            continue;
        }
        if canonical_epoch_transition(code, &artifact) {
            continue;
        }
        return false;
    }
    case.is_none() && saw_proof && (state.verified || saw_use)
}

fn enforces_sha256(
    commands: &[(usize, String)],
    acquisition: usize,
    command: &str,
    artifact: &str,
    selector: &str,
    digest: &str,
    paired_selector: bool,
) -> bool {
    let parsed = ParsedShell::new(command);
    let sha256sum_check =
        sha256_record_operands(&parsed).is_some_and(|(digest_operand, artifact_operand)| {
            artifact_operand == artifact
                && digest_operand_matches(
                    commands,
                    acquisition,
                    &digest_operand,
                    selector,
                    digest,
                    paired_selector,
                )
                && !command.contains("$(")
                && !command.contains('`')
                && !invocation_has_redirection(&parsed.invocations[0])
                && canonical_sha256sum_verifier(&parsed.invocations[1])
        });
    let openssl_token = format!("$(openssl dgst -sha256 -r {artifact} | awk '{{print $1}}')");
    let openssl_comparison = parsed.separators.is_empty()
        && parsed.invocations.len() == 1
        && shell_program_with_index(&parsed.invocations[0]).is_some_and(|(program, index)| {
            program == "test"
                && parsed.invocations[0]
                    .get(index + 1)
                    .is_some_and(|token| token == &openssl_token)
                && parsed.invocations[0]
                    .get(index + 2)
                    .is_some_and(|token| shell_word(token) == "=")
                && parsed.invocations[0].len() == index + 4
                && parsed.invocations[0].get(index + 3).is_some_and(|operand| {
                    digest_operand_matches(
                        commands,
                        acquisition,
                        operand,
                        selector,
                        digest,
                        paired_selector,
                    )
                })
        });
    sha256sum_check || openssl_comparison
}

fn canonical_sha256sum_verifier(invocation: &[String]) -> bool {
    shell_program_with_index(invocation).is_some_and(|(program, index)| {
        program == "sha256sum"
            && invocation[index + 1..]
                .iter()
                .map(|token| shell_word(token))
                .all(|token| {
                    matches!(
                        token,
                        "--strict" | "--check" | "--check=strict" | "-c" | "-c-" | "-"
                    )
                })
            && invocation[index + 1..].iter().any(|token| {
                matches!(
                    shell_word(token),
                    "--check" | "--check=strict" | "-c" | "-c-"
                )
            })
    })
}

fn sha256_record_operands(parsed: &ParsedShell) -> Option<(String, String)> {
    if parsed.separators.as_slice() != ["|"] || parsed.invocations.len() != 2 {
        return None;
    }
    let producer = &parsed.invocations[0];
    let (program, index) = shell_program_with_index(producer)?;
    let arguments: Vec<_> = producer[index + 1..]
        .iter()
        .map(|token| shell_word(token))
        .collect();
    match program {
        "echo" if arguments.len() == 1 => checksum_record(arguments[0]),
        "printf" if arguments.len() == 3 && arguments[0] == "%s  %s\\n" => {
            Some((arguments[1].to_owned(), arguments[2].to_owned()))
        }
        "printf" if arguments.len() == 1 => checksum_record(arguments[0]),
        _ => None,
    }
}

fn checksum_record(record: &str) -> Option<(String, String)> {
    let record = record.strip_suffix("\\n").unwrap_or(record);
    let mut fields = record.split_ascii_whitespace();
    let digest = fields.next()?;
    let artifact = fields.next()?;
    fields
        .next()
        .is_none()
        .then(|| (digest.to_owned(), artifact.to_owned()))
}

fn canonical_local_sha256_proof(
    commands: &[(usize, String)],
    acquisition: usize,
    command: &str,
    artifact: &str,
) -> bool {
    let parsed = ParsedShell::new(command);
    sha256_record_operands(&parsed).is_some_and(|(digest, candidate)| {
        candidate == artifact
            && local_sha256_operand(commands, acquisition, &digest)
            && canonical_sha256sum_verifier(&parsed.invocations[1])
    })
}

fn local_sha256_operand(commands: &[(usize, String)], acquisition: usize, operand: &str) -> bool {
    if sha256_digest(operand) {
        return true;
    }
    let Some(name) = shell_variable_name(operand) else {
        return false;
    };
    latest_assignment(commands, acquisition, name).is_some_and(|(assignment, value)| {
        sha256_digest(&value) && binding_is_fresh(commands, assignment, acquisition)
    })
}

fn sha256_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn digest_operand_matches(
    commands: &[(usize, String)],
    acquisition: usize,
    operand: &str,
    selector: &str,
    expected: &str,
    paired_selector: bool,
) -> bool {
    let operand = shell_word(operand);
    if operand == expected {
        return true;
    }
    let Some(name) = shell_variable_name(operand) else {
        return false;
    };
    if let Some((assignment, value)) = latest_assignment(commands, acquisition, name)
        && value == expected
        && binding_is_fresh(commands, assignment, acquisition)
    {
        return value == expected;
    }
    if paired_selector
        && commands[..acquisition]
            .iter()
            .enumerate()
            .any(|(assignment, (_, candidate))| {
                paired_variable_assignment(candidate, name, selector, expected)
                    && binding_is_fresh(commands, assignment, acquisition)
            })
    {
        return true;
    }
    paired_selector
        && name == "digest"
        && commands[..acquisition].iter().any(|(_, candidate)| {
            let code = shell_code(candidate);
            code.contains("read -r file digest") && code.contains("$component")
        })
}

fn binding_is_fresh(commands: &[(usize, String)], assignment: usize, acquisition: usize) -> bool {
    commands[assignment + 1..acquisition]
        .iter()
        .all(|(_, command)| canonical_binding_transition(shell_code(command)))
}

fn canonical_binding_transition(command: &str) -> bool {
    if command.is_empty()
        || case_start(command)
        || case_branch(command)
        || case_end(command)
        || command.trim() == ";;"
    {
        return true;
    }
    if canonical_version_assignment(command, "") {
        return true;
    }
    let parsed = ParsedShell::new(command);
    if nested_shell_execution(command) {
        return false;
    }
    if canonical_case_assignments(command, "") || canonical_test_failure(command, "") {
        return true;
    }
    if !parsed.separators.is_empty() {
        return canonical_assignment_sequence(&parsed);
    }
    parsed.invocations.len() == 1
        && (matches!(shell_program(&parsed.invocations[0]), Some("set" | "test"))
            || parsed.invocations[0]
                .iter()
                .all(|token| assignment(token).is_some())
            || shell_program(&parsed.invocations[0]).is_some_and(|program| program == "mkdir"))
}

fn canonical_assignment_sequence(parsed: &ParsedShell) -> bool {
    !parsed.separators.is_empty()
        && parsed.separators.iter().all(|separator| separator == ";")
        && parsed.invocations.iter().all(|invocation| {
            !invocation.is_empty() && invocation.iter().all(|token| assignment(token).is_some())
        })
}

fn paired_variable_assignment(command: &str, name: &str, selector: &str, expected: &str) -> bool {
    let code = shell_code(command);
    let parsed = ParsedShell::new(code);
    let selector_bound = contains_exact_shell_word(code, selector)
        || parsed.invocations.iter().any(|invocation| {
            invocation
                .iter()
                .any(|token| assignment(token).is_some_and(|(_, value)| value == selector))
        });
    selector_bound
        && parsed.invocations.iter().any(|invocation| {
            invocation.iter().any(|token| {
                assignment(token)
                    .is_some_and(|(candidate, value)| candidate == name && value == expected)
            })
        })
}

fn sri_proof_before_use(
    commands: &[(usize, String)],
    acquisition: usize,
    step: &RunStep<'_>,
    digest: &str,
) -> bool {
    let Some(artifact) = acquisition_artifact(&commands[acquisition].1) else {
        return false;
    };
    let integrity_approved =
        latest_assignment(commands, acquisition, "integrity").is_some_and(|(assignment, value)| {
            value == digest && binding_is_fresh(commands, assignment, acquisition)
        });
    let ProofEnvironment {
        fail_stop,
        sealed: environment_sealed,
        interpreter_hooks,
    } = proof_environment_at(step, commands, acquisition);
    let mut state = SriProofState {
        decoded: false,
        hashed: false,
        verified: false,
        integrity_approved,
        fail_stop,
        environment_sealed,
        interpreter_hooks,
    };
    let mut saw_proof = false;
    let mut saw_use = false;
    let mut case = None;
    for (_, command) in &commands[acquisition + 1..] {
        let code = shell_code(command);
        if code.is_empty() {
            continue;
        }
        if case_start(code) {
            if case.is_some() {
                return false;
            }
            case = Some(CasePaths::new(state));
            continue;
        }
        if case.as_ref().is_some_and(CasePaths::expects_branch) && case_branch(code) {
            let Some(paths) = case.as_mut() else {
                return false;
            };
            state = paths.begin_branch(state, code);
            continue;
        }
        if code.trim() == ";;" {
            let Some(paths) = case.as_mut() else {
                return false;
            };
            paths.close_branch(state);
            continue;
        }
        if case_end(code) {
            let Some(paths) = case.take() else {
                return false;
            };
            state = paths.finish(state, merge_sri_states);
            continue;
        }
        if let Some(value) = exact_assignment(code, "integrity") {
            state.integrity_approved = value == digest;
            state.decoded = false;
            state.hashed = false;
            state.verified = false;
            continue;
        }
        if let Some(enabled) = errexit_transition(code) {
            state.fail_stop = enabled;
            continue;
        }
        if persistent_shell_state_change(code) {
            state.environment_sealed = false;
            state.decoded = false;
            state.hashed = false;
            state.verified = false;
            continue;
        }
        update_interpreter_hooks(code, &mut state.interpreter_hooks);
        let decoded_step = canonical_sri_decode(code) && state.integrity_approved;
        state.decoded |= decoded_step;
        let hashed_step = canonical_sri_hash(code, &artifact);
        state.hashed |= hashed_step;
        if state.decoded
            && state.hashed
            && state.fail_stop
            && state.environment_sealed
            && canonical_sri_comparison(code)
        {
            state.verified = true;
            saw_proof = true;
            continue;
        }
        if decoded_step || hashed_step {
            continue;
        }
        if canonical_artifact_use(code, &artifact) {
            if !state.verified
                || !state.environment_sealed
                || !artifact_use_environment_is_data(state.interpreter_hooks, code)
            {
                return false;
            }
            saw_use = true;
            state.verified = false;
            continue;
        }
        if canonical_artifact_mutation(code, &artifact) {
            state.decoded = false;
            state.hashed = false;
            state.verified = false;
            continue;
        }
        if canonical_epoch_transition(code, &artifact) {
            continue;
        }
        return false;
    }
    case.is_none() && saw_proof && (state.verified || saw_use)
}

fn exact_assignment(command: &str, name: &str) -> Option<String> {
    let parsed = ParsedShell::new(command);
    if !parsed.separators.is_empty()
        || parsed.invocations.len() != 1
        || parsed.invocations[0].len() != 1
    {
        return None;
    }
    assignment(&parsed.invocations[0][0])
        .filter(|(candidate, _)| *candidate == name)
        .map(|(_, value)| value.to_owned())
}

fn acquisition_artifact(command: &str) -> Option<String> {
    let code = shell_code(command);
    let tokens = shell_tokens(code);
    tokens
        .windows(2)
        .find_map(|pair| {
            matches!(pair[0].as_str(), "-o" | "--output")
                .then(|| pair[1].trim_matches(['\'', '"']).to_owned())
        })
        .or_else(|| {
            tokens.iter().find_map(|token| {
                token
                    .strip_prefix("--output=")
                    .map(|value| value.trim_matches(['\'', '"']).to_owned())
            })
        })
        .filter(|artifact| !artifact.is_empty())
}

struct ParsedShell {
    invocations: Vec<Vec<String>>,
    runtime_expansions: Vec<Vec<bool>>,
    fixed_operands: Vec<Vec<bool>>,
    separators: Vec<String>,
}

impl ParsedShell {
    fn new(command: &str) -> Self {
        let mut invocations = vec![Vec::new()];
        let mut runtime_expansions = vec![Vec::new()];
        let mut fixed_operands = vec![Vec::new()];
        let mut separators = Vec::new();
        for token in shell_tokens_with_context(command) {
            if token.separator {
                separators.push(token.value);
                invocations.push(Vec::new());
                runtime_expansions.push(Vec::new());
                fixed_operands.push(Vec::new());
            } else {
                invocations
                    .last_mut()
                    .expect("initial invocation")
                    .push(token.value);
                runtime_expansions
                    .last_mut()
                    .expect("initial invocation")
                    .push(token.runtime_expansion);
                fixed_operands
                    .last_mut()
                    .expect("initial invocation")
                    .push(!token.variable_arity);
            }
        }
        Self {
            invocations,
            runtime_expansions,
            fixed_operands,
            separators,
        }
    }
}

fn invocation_contains_path(invocation: &[String], path: &str) -> bool {
    let file_path = format!("file:{path}");
    invocation.iter().any(|token| {
        let token = shell_word(token);
        token == path
            || token == file_path
            || token
                .rsplit_once('=')
                .is_some_and(|(_, value)| value == path)
    })
}

fn invocation_has_redirection(invocation: &[String]) -> bool {
    invocation.iter().any(|token| token.ends_with('>'))
}

fn canonical_sri_decode(command: &str) -> bool {
    let parsed = ParsedShell::new(command);
    parsed.separators.as_slice() == ["|"]
        && parsed.invocations.len() == 2
        && shell_program_with_index(&parsed.invocations[0]).is_some_and(|(program, index)| {
            program == "printf"
                && parsed.invocations[0][index + 1..]
                    .iter()
                    .map(|token| shell_word(token))
                    .eq(["%s", "${integrity#sha512-}"])
        })
        && shell_program_with_index(&parsed.invocations[1]).is_some_and(|(program, index)| {
            program == "base64"
                && parsed.invocations[1][index + 1..]
                    .iter()
                    .map(|token| shell_word(token))
                    .eq(["--decode", ">", "$expected"])
        })
}

fn canonical_sri_hash(command: &str, artifact: &str) -> bool {
    let parsed = ParsedShell::new(command);
    parsed.separators.is_empty()
        && parsed.invocations.len() == 1
        && shell_program_with_index(&parsed.invocations[0]).is_some_and(|(program, index)| {
            program == "openssl"
                && parsed.invocations[0][index + 1..]
                    .iter()
                    .map(|token| shell_word(token))
                    .eq(["dgst", "-sha512", "-binary", "-out", "$actual", artifact])
        })
}

fn canonical_sri_comparison(command: &str) -> bool {
    let parsed = ParsedShell::new(command);
    parsed.separators.is_empty()
        && parsed.invocations.len() == 1
        && shell_program_with_index(&parsed.invocations[0]).is_some_and(|(program, index)| {
            program == "cmp"
                && parsed.invocations[0][index + 1..]
                    .iter()
                    .map(|token| shell_word(token))
                    .eq(["$expected", "$actual"])
        })
}

fn canonical_artifact_use(command: &str, artifact: &str) -> bool {
    if nested_shell_execution(command) {
        return false;
    }
    let parsed = ParsedShell::new(command);
    if parsed.separators.iter().any(|separator| separator != "|") {
        return false;
    }
    canonical_artifact_invocation(&parsed, artifact)
        && match parsed.invocations.as_slice() {
            [_] => true,
            [_, tail] => canonical_head_tail(tail),
            _ => false,
        }
}

fn canonical_head_tail(invocation: &[String]) -> bool {
    shell_program_with_index(invocation).is_some_and(|(program, index)| {
        index == 0
            && program == "head"
            && invocation[index + 1..]
                .iter()
                .map(|token| shell_word(token))
                .eq(["-n", "1"])
    })
}

fn canonical_artifact_invocation(parsed: &ParsedShell, artifact: &str) -> bool {
    let Some(invocation) = parsed.invocations.first() else {
        return false;
    };
    let Some((program, index)) = shell_program_with_index(invocation) else {
        return false;
    };
    if index != 0 {
        return false;
    }
    let arguments: Vec<_> = invocation[index + 1..]
        .iter()
        .map(|token| shell_word(token))
        .collect();
    match program {
        direct if direct == artifact => !invocation_has_redirection(invocation),
        "bash" | "sh" | "node" => {
            arguments.first().is_some_and(|value| *value == artifact)
                && !invocation_has_redirection(invocation)
        }
        "python" | "python3" => {
            let extracts_zip = matches!(arguments.as_slice(), ["-I", "-m", "zipfile", "-e", source, _]
                if *source == artifact)
                && parsed.fixed_operands[0].iter().all(|fixed| *fixed)
                && parsed.runtime_expansions[0].get(5) == Some(&artifact.contains('$'));
            let reads_artifact =
                arguments.first().is_some_and(|value| *value == artifact) || extracts_zip;
            (reads_artifact && !invocation_has_redirection(invocation))
                || arguments
                    .strip_prefix(&["-m", "pip", "install"])
                    .is_some_and(|arguments| pip_install_reads(arguments, artifact))
        }
        "pip" => arguments
            .strip_prefix(&["install"])
            .is_some_and(|arguments| pip_install_reads(arguments, artifact)),
        "tar" => tar_reads_artifact(&arguments, artifact),
        "unzip" => unzip_reads_artifact(&arguments, artifact),
        "install" => install_reads_artifact(&arguments, artifact),
        "npm" => npm_reads_artifact(&arguments, artifact),
        "cargo" => cargo_reads_artifact(&arguments, artifact),
        _ => false,
    }
}

fn tar_reads_artifact(arguments: &[&str], artifact: &str) -> bool {
    let mut mode = None;
    let mut file = None;
    let mut compression = None;
    let mut to_stdout = false;
    let mut positional = false;
    let mut index = 0;
    while let Some(argument) = arguments.get(index).copied() {
        match argument {
            "--" => positional = true,
            "--extract" | "--get" if !positional && mode.replace('x').is_none() => {}
            "--list" if !positional && mode.replace('t').is_none() => {}
            "--file" if !positional => {
                index += 1;
                if file.is_some() {
                    return false;
                }
                file = arguments.get(index).copied();
            }
            "-C" if !positional => {
                index += 1;
                if arguments.get(index).is_none() {
                    return false;
                }
            }
            value if !positional && value.starts_with("--file=") => {
                if file.is_some() {
                    return false;
                }
                file = value.strip_prefix("--file=");
            }
            value if !positional && valid_strip_components(value) => {}
            value if !positional && value.starts_with("--") => return false,
            value if !positional && value.starts_with('-') => {
                let options = &value[1..];
                if options.is_empty()
                    || options.matches('f').count() > 1
                    || options
                        .chars()
                        .any(|option| !matches!(option, 'x' | 't' | 'z' | 'J' | 'O' | 'f'))
                {
                    return false;
                }
                for option in options.chars() {
                    match option {
                        'x' | 't' if mode.replace(option).is_none() => {}
                        'z' | 'J' if compression.replace(option).is_none() => {}
                        'O' if !to_stdout => to_stdout = true,
                        'f' => {}
                        _ => return false,
                    }
                }
                if options.contains('f') {
                    index += 1;
                    if file.is_some() {
                        return false;
                    }
                    file = arguments.get(index).copied();
                }
            }
            _ => positional = true,
        }
        index += 1;
    }
    matches!(mode, Some('x' | 't'))
        && (!to_stdout || mode == Some('x'))
        && (compression.is_none() || mode == Some('x'))
        && file == Some(artifact)
}

fn valid_strip_components(argument: &str) -> bool {
    argument
        .strip_prefix("--strip-components=")
        .is_some_and(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
}

fn tar_file_argument<'a>(arguments: &'a [&str]) -> Option<&'a str> {
    let mut index = 0;
    while let Some(argument) = arguments.get(index).copied() {
        if argument == "--file" {
            return arguments.get(index + 1).copied();
        }
        if let Some(value) = argument.strip_prefix("--file=") {
            return Some(value);
        }
        if argument
            .strip_prefix('-')
            .filter(|options| !options.starts_with('-'))
            .is_some_and(|options| options.contains('f'))
        {
            return arguments.get(index + 1).copied();
        }
        index += 1;
    }
    None
}

fn unzip_reads_artifact(arguments: &[&str], artifact: &str) -> bool {
    matches!(
        arguments,
        [candidate, "-d", _] | ["-q", candidate, "-d", _] if *candidate == artifact
    )
}

fn install_reads_artifact(arguments: &[&str], artifact: &str) -> bool {
    install_operands(arguments).is_some_and(|(source, _)| source == artifact)
}

fn install_operands<'a>(arguments: &'a [&str]) -> Option<(&'a str, &'a str)> {
    let mut positional = Vec::new();
    let mut index = 0;
    while let Some(argument) = arguments.get(index).copied() {
        match argument {
            "-D" => {}
            "-m" => {
                index += 1;
                if arguments.get(index).is_none_or(|mode| {
                    mode.is_empty() || !mode.bytes().all(|byte| byte.is_ascii_digit())
                }) {
                    return None;
                }
            }
            value if value.starts_with("-Dm") => {
                if value.len() == 3 || !value[3..].bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
            }
            value if value.starts_with('-') => return None,
            value => positional.push(value),
        }
        index += 1;
    }
    (positional.len() == 2).then(|| (positional[0], positional[1]))
}

fn npm_reads_artifact(arguments: &[&str], artifact: &str) -> bool {
    if arguments.first().copied() != Some("install") {
        return false;
    }
    let package = format!("file:{artifact}");
    let mut saw_package = false;
    for argument in &arguments[1..] {
        if matches!(*argument, "-g" | "--global" | "--ignore-scripts") {
            continue;
        }
        if *argument == package {
            if saw_package {
                return false;
            }
            saw_package = true;
            continue;
        }
        return false;
    }
    saw_package
}

fn pip_install_reads(arguments: &[&str], artifact: &str) -> bool {
    let mut saw_artifact = false;
    let mut index = 0;
    while let Some(argument) = arguments.get(index).copied() {
        match argument {
            "--no-cache-dir" | "--disable-pip-version-check" => {}
            "--only-binary" => {
                index += 1;
                if arguments.get(index).is_none() {
                    return false;
                }
            }
            exact if exact == artifact => {
                if saw_artifact {
                    return false;
                }
                saw_artifact = true;
            }
            _ => return false,
        }
        index += 1;
    }
    saw_artifact
}

fn cargo_reads_artifact(arguments: &[&str], artifact: &str) -> bool {
    if arguments.first().copied() != Some("install") {
        return false;
    }
    let mut path = None;
    let mut index = 1;
    while let Some(argument) = arguments.get(index).copied() {
        match argument {
            "--locked" | "--offline" => {}
            "--path" => {
                index += 1;
                path = arguments.get(index).copied();
            }
            value if value.starts_with("--path=") => path = value.strip_prefix("--path="),
            _ => return false,
        }
        index += 1;
    }
    path == Some(artifact)
}

fn canonical_artifact_mutation(command: &str, artifact: &str) -> bool {
    let parsed = ParsedShell::new(command);
    if !parsed.separators.is_empty() || parsed.invocations.len() != 1 {
        return false;
    }
    let invocation = &parsed.invocations[0];
    let Some((program, index)) = shell_program_with_index(invocation) else {
        return false;
    };
    let arguments: Vec<_> = invocation[index + 1..]
        .iter()
        .map(|token| shell_word(token))
        .collect();
    match program {
        "cp" | "mv" => arguments.last().copied() == Some(artifact),
        "install" => {
            arguments.last().copied() == Some(artifact)
                && !install_reads_artifact(&arguments, artifact)
        }
        "tar" => tar_writes_artifact(&arguments, artifact),
        "npm" => option_writes_artifact(
            &arguments,
            artifact,
            &["--prefix", "--cache", "--userconfig"],
        ),
        "pip" => option_writes_artifact(
            &arguments,
            artifact,
            &["--target", "--prefix", "--root", "--cache-dir", "--report"],
        ),
        "cargo" => option_writes_artifact(
            &arguments,
            artifact,
            &["--target-dir", "--root", "--out-dir"],
        ),
        _ => redirection_writes_artifact(invocation, artifact),
    }
}

fn tar_writes_artifact(arguments: &[&str], artifact: &str) -> bool {
    let writes = arguments.iter().any(|argument| {
        matches!(
            *argument,
            "--create" | "--append" | "--update" | "--concatenate" | "--delete"
        ) || argument
            .strip_prefix('-')
            .filter(|options| !options.starts_with('-'))
            .is_some_and(|options| {
                options
                    .chars()
                    .any(|option| matches!(option, 'c' | 'r' | 'u' | 'A' | 'd'))
            })
    });
    writes
        && (arguments
            .windows(2)
            .any(|pair| matches!(pair[0], "--file" | "-f") && pair[1] == artifact)
            || arguments.iter().any(|argument| {
                argument
                    .strip_prefix("--file=")
                    .is_some_and(|value| value == artifact)
            })
            || arguments.windows(2).any(|pair| {
                pair[0]
                    .strip_prefix('-')
                    .filter(|options| !options.starts_with('-'))
                    .is_some_and(|options| options.contains('f'))
                    && pair[1] == artifact
            }))
}

fn option_writes_artifact(arguments: &[&str], artifact: &str, options: &[&str]) -> bool {
    arguments
        .windows(2)
        .any(|pair| options.contains(&pair[0]) && pair[1] == artifact)
        || arguments.iter().any(|argument| {
            options.iter().any(|option| {
                argument
                    .strip_prefix(option)
                    .and_then(|value| value.strip_prefix('='))
                    .is_some_and(|value| value == artifact)
            })
        })
}

fn redirection_writes_artifact(invocation: &[String], artifact: &str) -> bool {
    invocation
        .windows(2)
        .any(|pair| pair[0].ends_with('>') && shell_word(&pair[1]) == artifact)
}

fn canonical_epoch_transition(command: &str, artifact: &str) -> bool {
    let parsed = ParsedShell::new(command);
    if command.contains('`') || parsed.invocations.is_empty() {
        return false;
    }
    if canonical_version_assignment(command, artifact)
        || canonical_version_assertion(command, artifact)
        || canonical_windows_installer(command, artifact)
    {
        return true;
    }
    if nested_shell_execution(command) {
        return false;
    }
    if persistent_shell_state_change(command) {
        return false;
    }
    if acquires_code(command)
        && !command.contains(artifact)
        && parsed.separators.is_empty()
        && parsed.invocations.len() == 1
    {
        return true;
    }
    if canonical_independent_artifact_transition(command, artifact) {
        return true;
    }
    let trimmed = command.trim();
    if case_start(trimmed)
        || case_branch(trimmed)
        || case_end(trimmed)
        || trimmed == "done"
        || trimmed == ";;"
        || canonical_case_assignments(command, artifact)
    {
        return true;
    }
    if parsed.separators.is_empty() && parsed.invocations.len() == 1 {
        let invocation = &parsed.invocations[0];
        if invocation.iter().all(|token| assignment(token).is_some()) {
            return true;
        }
        if shell_program(invocation).is_some_and(|program| {
            program == "mkdir" && !invocation_contains_path(invocation, artifact)
        }) || shell_program(invocation).is_some_and(|program| {
            program == "chmod" && invocation_contains_path(invocation, artifact)
        }) {
            return true;
        }
        if shell_program(invocation)
            .is_some_and(|program| matches!(program, "echo" | "printf" | "export" | "test"))
            && !invocation_contains_path(invocation, artifact)
        {
            return true;
        }
        if canonical_derived_execution(invocation, artifact) {
            return true;
        }
    }
    canonical_safe_pipeline(&parsed, artifact)
        || canonical_test_failure(command, artifact)
        || canonical_wasm_opt_probe(command, artifact)
        || canonical_repository_build_transition(command, artifact)
}

fn canonical_independent_artifact_transition(command: &str, artifact: &str) -> bool {
    let parsed = ParsedShell::new(command);
    if sha256_record_operands(&parsed).is_some_and(|(_, candidate)| {
        candidate != artifact && canonical_sha256sum_verifier(&parsed.invocations[1])
    }) {
        return true;
    }
    if !parsed.separators.is_empty() || parsed.invocations.len() != 1 {
        return false;
    }
    let invocation = &parsed.invocations[0];
    let Some((program, index)) = shell_program_with_index(invocation) else {
        return false;
    };
    let arguments: Vec<_> = invocation[index + 1..]
        .iter()
        .map(|token| shell_word(token))
        .collect();
    match program {
        "tar" => tar_file_argument(&arguments).is_some_and(|candidate| {
            candidate != artifact && tar_reads_artifact(&arguments, candidate)
        }),
        "unzip" => arguments
            .iter()
            .copied()
            .find(|argument| !argument.starts_with('-'))
            .is_some_and(|candidate| {
                candidate != artifact && unzip_reads_artifact(&arguments, candidate)
            }),
        _ => false,
    }
}

fn canonical_derived_execution(invocation: &[String], artifact: &str) -> bool {
    if invocation_contains_path(invocation, artifact) {
        return false;
    }
    shell_program_with_index(invocation).is_some_and(|(program, index)| {
        let prefix = &invocation[..index];
        let prefix_safe = prefix.is_empty()
            || prefix == ["sudo"]
            || prefix.iter().all(|token| assignment(token).is_some())
            || (prefix.first().is_some_and(|token| token == "env")
                && prefix[1..]
                    .iter()
                    .all(|token| assignment(token).is_some()));
        if !prefix_safe {
            return false;
        }
        let raw_program = shell_word(&invocation[index]);
        let derived_program = [
            "$runtime/",
            "${runtime}/",
            "$source/",
            "${source}/",
            "$extracted/",
            "${extracted}/",
            "$install_dir/",
            "${install_dir}/",
            "$wheel_tools/",
            "${wheel_tools}/",
            "$rust_source/",
            "${rust_source}/",
            "$python_path",
            "$uv_binary",
            "${installer[0]}",
        ]
        .iter()
        .any(|prefix| raw_program.starts_with(prefix));
        let arguments: Vec<_> = invocation[index + 1..]
            .iter()
            .map(|token| shell_word(token))
            .collect();
        (derived_program
            && matches!(
                arguments.as_slice(),
                ["--version" | "version"]
                    | ["--prefix=$runtime" | "--prefix=$rust_runtime", "--disable-ldconfig"]
                    | ["venv", "--python", _, _]
                    | [
                        "pip",
                        "sync",
                        "--python",
                        "$build_tools/bin/python",
                        "--require-hashes",
                        "--only-binary",
                        ":all:",
                        "scripts/python-build-requirements.txt"
                    ]
            ))
            || (program == "installer"
                && matches!(arguments.as_slice(), ["-pkg", package, "-target", "/"] if derived_path(package)))
            || derived_package_command(invocation, program, index)
    })
}

fn derived_package_command(invocation: &[String], program: &str, index: usize) -> bool {
    let arguments: Vec<_> = invocation[index + 1..]
        .iter()
        .map(|token| shell_word(token))
        .collect();
    match program {
        "cargo" => match arguments.as_slice() {
            ["install", "--path", path, "--locked"]
            | ["install", "--locked", "--path", path]
            | ["install", "--offline", "--path", path, "--locked"]
            | ["fetch", "--locked", "--manifest-path", path] => derived_path(path),
            _ => false,
        },
        "install" => install_operands(&arguments).is_some_and(|(source, _)| derived_path(source)),
        _ => false,
    }
}

fn derived_path(path: &str) -> bool {
    [
        "$runtime/",
        "${runtime}/",
        "$source/",
        "${source}/",
        "$extracted/",
        "${extracted}/",
        "$install_dir/",
        "${install_dir}/",
        "$PURRDF_RELEASE_SOURCE/",
        "${PURRDF_RELEASE_SOURCE}/",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
        || matches!(path, "$source")
}

fn canonical_safe_pipeline(parsed: &ParsedShell, artifact: &str) -> bool {
    if parsed.separators.as_slice() != ["|"] || parsed.invocations.len() != 2 {
        return false;
    }
    let first = &parsed.invocations[0];
    let tail = &parsed.invocations[1];
    canonical_derived_execution(first, artifact)
        && shell_program_with_index(tail).is_some_and(|(program, index)| {
            program == "grep"
                && matches!(
                    tail[index + 1..]
                        .iter()
                        .map(|token| shell_word(token))
                        .collect::<Vec<_>>()
                        .as_slice(),
                    ["-F" | "-Fx" | "-E", _]
                )
        })
}

fn canonical_version_assignment(command: &str, artifact: &str) -> bool {
    if (!artifact.is_empty() && command.contains(artifact)) || command.contains('`') {
        return false;
    }
    let Some((name, value)) = command.split_once('=') else {
        return false;
    };
    if !matches!(name.trim(), "found" | "installed" | "ver" | "version") {
        return false;
    }
    let value = value.trim().trim_matches('"');
    let Some(inner) = value
        .strip_prefix("$(")
        .and_then(|inner| inner.strip_suffix(')'))
    else {
        return false;
    };
    if nested_shell_execution(inner) {
        return false;
    }
    let parsed = ParsedShell::new(inner);
    match parsed.invocations.as_slice() {
        [invocation] => canonical_version_source(invocation),
        [source, filter] if parsed.separators.as_slice() == ["|"] => {
            canonical_version_source(source) && canonical_version_filter(filter)
        }
        [source, filter, head] if parsed.separators.as_slice() == ["|", "|"] => {
            canonical_version_source(source)
                && canonical_version_filter(filter)
                && shell_program_with_index(head).is_some_and(|(program, index)| {
                    program == "head"
                        && head[index + 1..]
                            .iter()
                            .map(|token| shell_word(token))
                            .eq(["-1"])
                })
        }
        _ => false,
    }
}

fn canonical_version_source(invocation: &[String]) -> bool {
    shell_program_with_index(invocation).is_some_and(|(program, index)| {
        if index != 0 {
            return false;
        }
        let arguments: Vec<_> = invocation[index + 1..]
            .iter()
            .map(|token| shell_word(token))
            .collect();
        matches!(
            (program, arguments.as_slice()),
            ("cargo", ["install", "--list"])
                | ("grep", ["-oP", _, "Makefile"])
                | ("wasm-opt" | "wasm-bindgen", ["--version"])
        )
    })
}

fn canonical_version_filter(invocation: &[String]) -> bool {
    shell_program_with_index(invocation).is_some_and(|(program, index)| {
        if index != 0 {
            return false;
        }
        let arguments: Vec<_> = invocation[index + 1..]
            .iter()
            .map(|token| shell_word(token))
            .collect();
        matches!(
            (program, arguments.as_slice()),
            ("grep", ["-oE", "[0-9]+"]) | ("awk", ["{print $2}"])
        )
    })
}

fn canonical_windows_installer(command: &str, artifact: &str) -> bool {
    if command.contains(artifact) || command.contains('`') {
        return false;
    }
    let parsed = ParsedShell::new(command);
    parsed.separators.is_empty()
        && parsed.invocations.len() == 1
        && shell_program_with_index(&parsed.invocations[0]).is_some_and(|(_, index)| {
            parsed.invocations[0][..index] == ["MSYS_NO_PATHCONV=1"]
                && shell_word(&parsed.invocations[0][index]) == "${installer[0]}"
                && parsed.invocations[0][index + 1..]
                    .iter()
                    .map(String::as_str)
                    .eq([
                        "/quiet",
                        "InstallAllUsers=0",
                        "TargetDir=$(cygpath -w $runtime)",
                        "Include_pip=0",
                        "Include_test=0",
                        "PrependPath=0",
                    ])
        })
}

fn canonical_version_assertion(command: &str, artifact: &str) -> bool {
    if (!artifact.is_empty() && command.contains(artifact)) || command.contains('`') {
        return false;
    }
    let parsed = ParsedShell::new(command);
    parsed.separators.is_empty()
        && parsed.invocations.len() == 1
        && shell_program_with_index(&parsed.invocations[0]).is_some_and(|(program, index)| {
            program == "test"
                && parsed.invocations[0][index + 1..]
                    .iter()
                    .map(String::as_str)
                    .eq(["$(npm --version)", "=", "$NPM_VERSION"])
        })
}

fn canonical_test_failure(command: &str, artifact: &str) -> bool {
    if (!artifact.is_empty() && command.contains(artifact)) || command.contains("$(") {
        return false;
    }
    let parsed = ParsedShell::new(command);
    parsed
        .separators
        .first()
        .is_some_and(|separator| separator == "||")
        && parsed
            .invocations
            .first()
            .and_then(|invocation| shell_program(invocation))
            .is_some_and(|program| matches!(program, "grep" | "test"))
        && parsed.invocations[1..].iter().all(|invocation| {
            shell_program(invocation)
                .is_some_and(|program| matches!(program, "echo" | "printf" | "exit" | "{" | "}"))
        })
}

fn canonical_case_assignments(command: &str, artifact: &str) -> bool {
    if (!artifact.is_empty() && command.contains(artifact)) || !command.trim_end().ends_with(";;") {
        return false;
    }
    let body = command.trim_end_matches(';');
    let body = if let Some((pattern, assignments)) = body.split_once(')') {
        if pattern.is_empty() || pattern.contains(char::is_whitespace) {
            return false;
        }
        assignments
    } else {
        body
    };
    body.split(';')
        .filter(|segment| !segment.trim().is_empty())
        .all(|segment| {
            segment
                .split_ascii_whitespace()
                .all(|token| assignment(token).is_some())
        })
}

fn canonical_wasm_opt_probe(command: &str, artifact: &str) -> bool {
    !command.contains(artifact)
        && command
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            == "printf '(module)\\n' | wasm-opt --enable-simd -o /dev/null - || { echo \"FAIL: installed wasm-opt lacks --enable-simd support\"; exit 1; }"
}

fn canonical_repository_build_transition(command: &str, artifact: &str) -> bool {
    let parsed = ParsedShell::new(command);
    if command.contains(artifact) || !parsed.separators.is_empty() || parsed.invocations.len() != 1
    {
        return false;
    }
    let words: Vec<_> = parsed.invocations[0]
        .iter()
        .map(|token| shell_word(token))
        .collect();
    matches!(
        words.as_slice(),
        ["make", "capi-bundle"]
            | ["python3", "scripts/package-text-lexicons.py"]
            | ["make", "w3c-earl", _]
            | [
                "uv",
                "build",
                "--offline",
                "--no-python-downloads",
                "--no-build-isolation",
                "--project",
                "package"
            ]
            | [
                "bash",
                "scripts/build-python-release-wheel.sh",
                _,
                _,
                _,
                _,
                _,
                _
            ]
    )
}

fn contains_exact_shell_word(command: &str, expected: &str) -> bool {
    shell_tokens(command).iter().any(|token| {
        token
            .split_ascii_whitespace()
            .any(|word| shell_word(word) == expected)
    })
}

fn shell_word(token: &str) -> &str {
    token.trim_matches(['(', ')'])
}

fn shell_separator(token: &str) -> bool {
    matches!(token, "&&" | "||" | "|" | ";" | "&")
}

fn shell_program(invocation: &[String]) -> Option<&str> {
    shell_program_with_index(invocation).map(|(program, _)| program)
}

fn shell_program_with_index(invocation: &[String]) -> Option<(&str, usize)> {
    shell_program_with_context(invocation, None).ok().flatten()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellOptionMode {
    Flag,
    Value,
    OptionalAttached,
    Query,
}

#[derive(Clone, Copy)]
struct ShellOptionSpec {
    short: Option<char>,
    long: Option<&'static str>,
    mode: ShellOptionMode,
}

#[derive(Clone, Copy)]
struct ShellOptionScan<'a> {
    next: usize,
    query_only: bool,
    changes_directory: bool,
    entrypoint: Option<&'a str>,
}

const fn shell_option(
    short: Option<char>,
    long: Option<&'static str>,
    mode: ShellOptionMode,
) -> ShellOptionSpec {
    ShellOptionSpec { short, long, mode }
}

const COMMAND_OPTIONS: &[ShellOptionSpec] = &[
    shell_option(Some('p'), None, ShellOptionMode::Flag),
    shell_option(Some('v'), None, ShellOptionMode::Query),
    shell_option(Some('V'), None, ShellOptionMode::Query),
];

const ENV_OPTIONS: &[ShellOptionSpec] = &[
    shell_option(
        Some('i'),
        Some("--ignore-environment"),
        ShellOptionMode::Flag,
    ),
    shell_option(Some('0'), Some("--null"), ShellOptionMode::Flag),
    shell_option(Some('v'), Some("--debug"), ShellOptionMode::Flag),
    shell_option(Some('u'), Some("--unset"), ShellOptionMode::Value),
    shell_option(Some('C'), Some("--chdir"), ShellOptionMode::Value),
    shell_option(None, Some("--help"), ShellOptionMode::Query),
    shell_option(None, Some("--version"), ShellOptionMode::Query),
];

const SUDO_OPTIONS: &[ShellOptionSpec] = &[
    shell_option(Some('A'), Some("--askpass"), ShellOptionMode::Flag),
    shell_option(Some('B'), Some("--bell"), ShellOptionMode::Flag),
    shell_option(Some('b'), Some("--background"), ShellOptionMode::Flag),
    shell_option(Some('E'), None, ShellOptionMode::Flag),
    shell_option(Some('H'), Some("--set-home"), ShellOptionMode::Flag),
    shell_option(Some('n'), Some("--non-interactive"), ShellOptionMode::Flag),
    shell_option(Some('P'), Some("--preserve-groups"), ShellOptionMode::Flag),
    shell_option(Some('S'), Some("--stdin"), ShellOptionMode::Flag),
    shell_option(
        None,
        Some("--preserve-env"),
        ShellOptionMode::OptionalAttached,
    ),
    shell_option(Some('a'), Some("--auth-type"), ShellOptionMode::Value),
    shell_option(Some('C'), Some("--close-from"), ShellOptionMode::Value),
    shell_option(Some('c'), Some("--login-class"), ShellOptionMode::Value),
    shell_option(Some('D'), Some("--chdir"), ShellOptionMode::Value),
    shell_option(Some('g'), Some("--group"), ShellOptionMode::Value),
    shell_option(Some('h'), Some("--host"), ShellOptionMode::Value),
    shell_option(Some('p'), Some("--prompt"), ShellOptionMode::Value),
    shell_option(Some('R'), Some("--chroot"), ShellOptionMode::Value),
    shell_option(Some('r'), Some("--role"), ShellOptionMode::Value),
    shell_option(Some('T'), Some("--command-timeout"), ShellOptionMode::Value),
    shell_option(Some('t'), Some("--type"), ShellOptionMode::Value),
    shell_option(Some('u'), Some("--user"), ShellOptionMode::Value),
    shell_option(Some('e'), Some("--edit"), ShellOptionMode::Query),
    shell_option(
        Some('K'),
        Some("--remove-timestamp"),
        ShellOptionMode::Query,
    ),
    shell_option(Some('k'), Some("--reset-timestamp"), ShellOptionMode::Flag),
    shell_option(Some('l'), Some("--list"), ShellOptionMode::Query),
    shell_option(Some('v'), Some("--validate"), ShellOptionMode::Query),
    shell_option(Some('V'), Some("--version"), ShellOptionMode::Query),
    shell_option(None, Some("--help"), ShellOptionMode::Query),
];

const TIMEOUT_OPTIONS: &[ShellOptionSpec] = &[
    shell_option(Some('f'), Some("--foreground"), ShellOptionMode::Flag),
    shell_option(Some('p'), Some("--preserve-status"), ShellOptionMode::Flag),
    shell_option(Some('v'), Some("--verbose"), ShellOptionMode::Flag),
    shell_option(Some('k'), Some("--kill-after"), ShellOptionMode::Value),
    shell_option(Some('s'), Some("--signal"), ShellOptionMode::Value),
    shell_option(None, Some("--help"), ShellOptionMode::Query),
    shell_option(None, Some("--version"), ShellOptionMode::Query),
];

const DOCKER_GLOBAL_OPTIONS: &[ShellOptionSpec] = &[
    shell_option(Some('D'), Some("--debug"), ShellOptionMode::Flag),
    shell_option(None, Some("--tls"), ShellOptionMode::Flag),
    shell_option(None, Some("--tlsverify"), ShellOptionMode::Flag),
    shell_option(Some('c'), Some("--context"), ShellOptionMode::Value),
    shell_option(None, Some("--config"), ShellOptionMode::Value),
    shell_option(Some('H'), Some("--host"), ShellOptionMode::Value),
    shell_option(Some('l'), Some("--log-level"), ShellOptionMode::Value),
    shell_option(None, Some("--tlscacert"), ShellOptionMode::Value),
    shell_option(None, Some("--tlscert"), ShellOptionMode::Value),
    shell_option(None, Some("--tlskey"), ShellOptionMode::Value),
    shell_option(Some('v'), Some("--version"), ShellOptionMode::Query),
    shell_option(None, Some("--help"), ShellOptionMode::Query),
];

const DOCKER_RUN_OPTIONS: &[ShellOptionSpec] = &[
    shell_option(Some('d'), Some("--detach"), ShellOptionMode::Flag),
    shell_option(Some('i'), Some("--interactive"), ShellOptionMode::Flag),
    shell_option(Some('P'), Some("--publish-all"), ShellOptionMode::Flag),
    shell_option(Some('t'), Some("--tty"), ShellOptionMode::Flag),
    shell_option(None, Some("--init"), ShellOptionMode::Flag),
    shell_option(None, Some("--privileged"), ShellOptionMode::Flag),
    shell_option(None, Some("--read-only"), ShellOptionMode::Flag),
    shell_option(None, Some("--rm"), ShellOptionMode::Flag),
    shell_option(Some('a'), Some("--attach"), ShellOptionMode::Value),
    shell_option(Some('c'), Some("--cpu-shares"), ShellOptionMode::Value),
    shell_option(Some('e'), Some("--env"), ShellOptionMode::Value),
    shell_option(Some('h'), Some("--hostname"), ShellOptionMode::Value),
    shell_option(Some('l'), Some("--label"), ShellOptionMode::Value),
    shell_option(Some('m'), Some("--memory"), ShellOptionMode::Value),
    shell_option(Some('p'), Some("--publish"), ShellOptionMode::Value),
    shell_option(Some('u'), Some("--user"), ShellOptionMode::Value),
    shell_option(Some('v'), Some("--volume"), ShellOptionMode::Value),
    shell_option(Some('w'), Some("--workdir"), ShellOptionMode::Value),
    shell_option(None, Some("--add-host"), ShellOptionMode::Value),
    shell_option(None, Some("--annotation"), ShellOptionMode::Value),
    shell_option(None, Some("--cap-add"), ShellOptionMode::Value),
    shell_option(None, Some("--cap-drop"), ShellOptionMode::Value),
    shell_option(None, Some("--cgroup-parent"), ShellOptionMode::Value),
    shell_option(None, Some("--cgroupns"), ShellOptionMode::Value),
    shell_option(None, Some("--cidfile"), ShellOptionMode::Value),
    shell_option(None, Some("--cpus"), ShellOptionMode::Value),
    shell_option(None, Some("--cpuset-cpus"), ShellOptionMode::Value),
    shell_option(None, Some("--cpuset-mems"), ShellOptionMode::Value),
    shell_option(None, Some("--detach-keys"), ShellOptionMode::Value),
    shell_option(None, Some("--device"), ShellOptionMode::Value),
    shell_option(None, Some("--dns"), ShellOptionMode::Value),
    shell_option(None, Some("--dns-option"), ShellOptionMode::Value),
    shell_option(None, Some("--dns-search"), ShellOptionMode::Value),
    shell_option(None, Some("--domainname"), ShellOptionMode::Value),
    shell_option(None, Some("--entrypoint"), ShellOptionMode::Value),
    shell_option(None, Some("--env-file"), ShellOptionMode::Value),
    shell_option(None, Some("--expose"), ShellOptionMode::Value),
    shell_option(None, Some("--gpus"), ShellOptionMode::Value),
    shell_option(None, Some("--group-add"), ShellOptionMode::Value),
    shell_option(None, Some("--ipc"), ShellOptionMode::Value),
    shell_option(None, Some("--isolation"), ShellOptionMode::Value),
    shell_option(None, Some("--label-file"), ShellOptionMode::Value),
    shell_option(None, Some("--link"), ShellOptionMode::Value),
    shell_option(None, Some("--log-driver"), ShellOptionMode::Value),
    shell_option(None, Some("--log-opt"), ShellOptionMode::Value),
    shell_option(None, Some("--mac-address"), ShellOptionMode::Value),
    shell_option(None, Some("--memory-reservation"), ShellOptionMode::Value),
    shell_option(None, Some("--memory-swap"), ShellOptionMode::Value),
    shell_option(None, Some("--mount"), ShellOptionMode::Value),
    shell_option(None, Some("--name"), ShellOptionMode::Value),
    shell_option(None, Some("--net"), ShellOptionMode::Value),
    shell_option(None, Some("--network"), ShellOptionMode::Value),
    shell_option(None, Some("--network-alias"), ShellOptionMode::Value),
    shell_option(None, Some("--oom-score-adj"), ShellOptionMode::Value),
    shell_option(None, Some("--pid"), ShellOptionMode::Value),
    shell_option(None, Some("--pids-limit"), ShellOptionMode::Value),
    shell_option(None, Some("--platform"), ShellOptionMode::Value),
    shell_option(None, Some("--pull"), ShellOptionMode::Value),
    shell_option(None, Some("--restart"), ShellOptionMode::Value),
    shell_option(None, Some("--runtime"), ShellOptionMode::Value),
    shell_option(None, Some("--security-opt"), ShellOptionMode::Value),
    shell_option(None, Some("--shm-size"), ShellOptionMode::Value),
    shell_option(None, Some("--stop-signal"), ShellOptionMode::Value),
    shell_option(None, Some("--stop-timeout"), ShellOptionMode::Value),
    shell_option(None, Some("--storage-opt"), ShellOptionMode::Value),
    shell_option(None, Some("--sysctl"), ShellOptionMode::Value),
    shell_option(None, Some("--tmpfs"), ShellOptionMode::Value),
    shell_option(None, Some("--ulimit"), ShellOptionMode::Value),
    shell_option(None, Some("--userns"), ShellOptionMode::Value),
    shell_option(None, Some("--uts"), ShellOptionMode::Value),
    shell_option(None, Some("--volume-driver"), ShellOptionMode::Value),
    shell_option(None, Some("--volumes-from"), ShellOptionMode::Value),
    shell_option(None, Some("--help"), ShellOptionMode::Query),
];

fn shell_program_with_context<'a>(
    invocation: &'a [String],
    expansions: Option<&[bool]>,
) -> Result<Option<(&'a str, usize)>, ()> {
    let mut index = 0;
    loop {
        while invocation.get(index).is_some_and(|token| {
            shell_word(token)
                .split_once('=')
                .is_some_and(|(name, _)| !name.is_empty())
        }) {
            index += 1;
        }
        if expansions.is_some() {
            let Some(token) = invocation.get(index) else {
                return Ok(None);
            };
            match token.as_str() {
                "!" | "{" | "if" | "then" | "while" | "until" | "do" | "else" | "elif" => {
                    index += 1;
                    continue;
                }
                "case" => {
                    let Some(pattern) = invocation[index + 1..]
                        .iter()
                        .position(|token| token.ends_with(')'))
                    else {
                        return Ok(None);
                    };
                    index += pattern + 2;
                    continue;
                }
                "for" | "fi" | "done" | "esac" | "}" => return Ok(None),
                _ if token.ends_with(')') => {
                    index += 1;
                    continue;
                }
                _ => {}
            }
        }
        let Some(program) = invocation.get(index).map(|token| shell_word(token)) else {
            return Ok(None);
        };
        match program.rsplit('/').next().unwrap_or(program) {
            "command" => {
                let scan = scan_shell_options(
                    invocation,
                    expansions,
                    index + 1,
                    COMMAND_OPTIONS,
                    true,
                    None,
                )?;
                if scan.query_only {
                    return Ok(None);
                }
                index = scan.next;
            }
            "env" => {
                if invocation.get(index + 1).is_some_and(|token| token == "-") {
                    index += 2;
                } else {
                    let scan = scan_shell_options(
                        invocation,
                        expansions,
                        index + 1,
                        ENV_OPTIONS,
                        true,
                        None,
                    )?;
                    if expansions.is_none() && scan.changes_directory {
                        return Err(());
                    }
                    if scan.query_only {
                        return Ok(None);
                    }
                    index = scan.next;
                }
                while invocation
                    .get(index)
                    .is_some_and(|token| assignment(token).is_some())
                {
                    index += 1;
                }
            }
            "sudo" => {
                let scan = scan_shell_options(
                    invocation,
                    expansions,
                    index + 1,
                    SUDO_OPTIONS,
                    true,
                    None,
                )?;
                if expansions.is_none() && scan.changes_directory {
                    return Err(());
                }
                if scan.query_only {
                    return Ok(None);
                }
                index = scan.next;
            }
            "timeout" => {
                let scan = scan_shell_options(
                    invocation,
                    expansions,
                    index + 1,
                    TIMEOUT_OPTIONS,
                    true,
                    None,
                )?;
                if scan.query_only || invocation.get(scan.next).is_none() {
                    return Ok(None);
                }
                index = scan.next + 1;
            }
            _ => {
                if expansions.is_some_and(|values| {
                    values.get(index).copied().unwrap_or(true)
                        && !statically_classifiable_program(invocation, values, index)
                        && invocation[index + 1..]
                            .iter()
                            .any(|token| shell_command_string_option(token))
                }) {
                    return Err(());
                }
                return Ok(program.rsplit('/').next().map(|program| (program, index)));
            }
        }
    }
}

fn scan_shell_options<'a>(
    invocation: &'a [String],
    expansions: Option<&[bool]>,
    mut index: usize,
    specs: &[ShellOptionSpec],
    reject_expanded_boundary: bool,
    fixed_operands: Option<&[bool]>,
) -> Result<ShellOptionScan<'a>, ()> {
    let missing_or_variable = |index, spec: &ShellOptionSpec| {
        invocation.get(index).is_none()
            || expansions.is_some_and(|values| values.get(index).copied().unwrap_or(true))
                && !(matches!(spec.long, Some("--user" | "--mount"))
                    && fixed_operands
                        .is_some_and(|values| values.get(index).copied().unwrap_or(false)))
    };
    let mut query_only = false;
    let mut changes_directory = false;
    let mut entrypoint = None;
    while let Some(token) = invocation.get(index).map(|token| shell_word(token)) {
        if token == "--" {
            return Ok(ShellOptionScan {
                next: index + 1,
                query_only,
                changes_directory,
                entrypoint,
            });
        }
        if query_only && (!token.starts_with('-') || token == "-") {
            break;
        }
        if assignment(token).is_none()
            && reject_expanded_boundary
            && expansions.is_some_and(|values| values.get(index).copied().unwrap_or(true))
        {
            return Err(());
        }
        if !token.starts_with('-') || token == "-" {
            break;
        }
        if expansions.is_some_and(|values| values.get(index).copied().unwrap_or(true)) {
            return Err(());
        }
        if token.starts_with("--") {
            let (name, operand) = token
                .split_once('=')
                .map_or((token, None), |(name, operand)| (name, Some(operand)));
            let spec = specs
                .iter()
                .find(|spec| spec.long == Some(name))
                .ok_or(())?;
            match spec.mode {
                ShellOptionMode::Flag | ShellOptionMode::Query if operand.is_some() => {
                    return Err(());
                }
                ShellOptionMode::OptionalAttached | ShellOptionMode::Flag => {}
                ShellOptionMode::Query => query_only = true,
                ShellOptionMode::Value => {
                    let operand = if let Some(operand) = operand {
                        operand
                    } else {
                        index += 1;
                        if missing_or_variable(index, spec) {
                            return Err(());
                        }
                        invocation[index].as_str()
                    };
                    changes_directory |= matches!(name, "--chdir" | "--chroot");
                    if name == "--entrypoint" {
                        entrypoint = Some(operand);
                    }
                }
            }
            index += 1;
            continue;
        }
        let mut characters = token[1..].char_indices().peekable();
        while let Some((_, option)) = characters.next() {
            let spec = specs
                .iter()
                .find(|spec| spec.short == Some(option))
                .ok_or(())?;
            match spec.mode {
                ShellOptionMode::Flag => {}
                ShellOptionMode::Query => query_only = true,
                ShellOptionMode::OptionalAttached => return Err(()),
                ShellOptionMode::Value => {
                    changes_directory |= matches!(spec.long, Some("--chdir" | "--chroot"));
                    if characters.peek().is_none() {
                        index += 1;
                        if missing_or_variable(index, spec) {
                            return Err(());
                        }
                    }
                    break;
                }
            }
        }
        index += 1;
    }
    Ok(ShellOptionScan {
        next: index,
        query_only,
        changes_directory,
        entrypoint,
    })
}

struct ShellToken {
    value: String,
    runtime_expansion: bool,
    variable_arity: bool,
    separator: bool,
}

#[derive(Default)]
struct ShellWord {
    value: String,
    runtime_expansion: bool,
    variable_arity: bool,
    quoted_or_escaped: bool,
}

impl ShellWord {
    fn flush(&mut self, tokens: &mut Vec<ShellToken>) {
        if self.quoted_or_escaped || !self.value.is_empty() {
            tokens.push(ShellToken {
                value: std::mem::take(&mut self.value),
                runtime_expansion: self.runtime_expansion,
                variable_arity: self.variable_arity,
                separator: false,
            });
        }
        self.runtime_expansion = false;
        self.variable_arity = false;
        self.quoted_or_escaped = false;
    }

    fn take_redirection_prefix(&mut self) -> String {
        if !self.quoted_or_escaped && self.value.bytes().all(|byte| byte.is_ascii_digit()) {
            std::mem::take(&mut self.value)
        } else {
            String::new()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quote {
    Single,
    Double,
    AnsiC,
}

fn shell_tokens(command: &str) -> Vec<String> {
    shell_tokens_with_context(command)
        .into_iter()
        .map(|token| token.value)
        .collect()
}

fn shell_tokens_with_context(command: &str) -> Vec<ShellToken> {
    let mut tokens = Vec::new();
    let mut word = ShellWord::default();
    let mut quote = None;
    let mut characters = command.chars().peekable();
    while let Some(character) = characters.next() {
        if let Some(delimiter) = quote {
            let closing = match delimiter {
                Quote::Single | Quote::AnsiC => '\'',
                Quote::Double => '"',
            };
            if character == closing {
                quote = None;
            } else if character == '\\' && delimiter != Quote::Single {
                if let Some(escaped) = characters.next() {
                    if delimiter == Quote::AnsiC {
                        if !push_ansi_c_quoted_escape(escaped, &mut characters, &mut word.value) {
                            word.runtime_expansion = true;
                            word.variable_arity = true;
                            word.value.push('$');
                        }
                    } else {
                        push_double_quoted_escape(escaped, &mut word.value);
                    }
                } else {
                    word.value.push('\\');
                }
            } else {
                if delimiter == Quote::Double && matches!(character, '$' | '`') {
                    word.runtime_expansion = true;
                    // Admit simple quoted scalar substitutions as one argument.
                    // Other substitutions may splice words and are not proved here.
                    word.variable_arity |= character != '$'
                        || !characters
                            .peek()
                            .is_some_and(|next| next.is_ascii_alphabetic() || *next == '_');
                }
                word.value.push(character);
            }
            continue;
        }
        match character {
            '$' if characters.peek() == Some(&'\'') => {
                characters.next();
                quote = Some(Quote::AnsiC);
                word.quoted_or_escaped = true;
            }
            '\'' | '"' => {
                quote = Some(if character == '\'' {
                    Quote::Single
                } else {
                    Quote::Double
                });
                word.quoted_or_escaped = true;
            }
            '\\' => {
                if let Some(escaped) = characters.next()
                    && escaped != '\n'
                {
                    word.value.push(escaped);
                    word.quoted_or_escaped = true;
                }
            }
            character if character.is_whitespace() => {
                word.flush(&mut tokens);
            }
            ';' | '|' | '&' => {
                word.flush(&mut tokens);
                let mut operator = character.to_string();
                if characters.peek().is_some_and(|next| *next == character) {
                    operator.push(character);
                    characters.next();
                }
                tokens.push(ShellToken {
                    separator: shell_separator(&operator),
                    value: operator,
                    runtime_expansion: false,
                    variable_arity: false,
                });
            }
            '>' => {
                let prefix = word.take_redirection_prefix();
                word.flush(&mut tokens);
                let mut operator = format!("{prefix}>");
                if characters.peek().is_some_and(|next| *next == '>') {
                    operator.push('>');
                    characters.next();
                }
                tokens.push(ShellToken {
                    separator: false,
                    value: operator,
                    runtime_expansion: false,
                    variable_arity: false,
                });
            }
            _ => {
                word.runtime_expansion |= matches!(character, '$' | '`');
                word.variable_arity |= matches!(character, '$' | '`' | '*' | '?' | '[' | '{');
                word.value.push(character);
            }
        }
    }
    word.flush(&mut tokens);
    tokens
}

fn shell_context_at_end(command: &str) -> (Option<Quote>, bool, usize) {
    let mut quote = None;
    let mut line_continuation = false;
    let mut at_word_start = true;
    let mut characters = command.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        match quote {
            None => match character {
                '#' if at_word_start => return (None, false, index),
                ' ' | '\t' | '\n' | ';' | '|' | '&' | '(' | ')' | '<' | '>' => {
                    at_word_start = true;
                }
                '$' if characters.peek().is_some_and(|(_, next)| *next == '\'') => {
                    characters.next();
                    quote = Some(Quote::AnsiC);
                    at_word_start = false;
                }
                '\'' => {
                    quote = Some(Quote::Single);
                    at_word_start = false;
                }
                '"' => {
                    quote = Some(Quote::Double);
                    at_word_start = false;
                }
                '\\' => {
                    if characters.next().is_none() {
                        line_continuation = true;
                    } else {
                        at_word_start = false;
                    }
                }
                _ => at_word_start = false,
            },
            Some(Quote::Single) => {
                if character == '\'' {
                    quote = None;
                }
            }
            Some(Quote::Double) => {
                if character == '"' {
                    quote = None;
                } else if character == '\\'
                    && characters
                        .peek()
                        .is_some_and(|(_, next)| matches!(next, '$' | '`' | '"' | '\\' | '\n'))
                {
                    characters.next();
                } else if character == '\\' && characters.peek().is_none() {
                    line_continuation = true;
                }
            }
            Some(Quote::AnsiC) => {
                if character == '\'' {
                    quote = None;
                } else if character == '\\' {
                    characters.next();
                }
            }
        }
    }
    (quote, line_continuation, command.len())
}

fn push_double_quoted_escape(escaped: char, output: &mut String) {
    if escaped == '\n' {
        return;
    }
    if !matches!(escaped, '$' | '`' | '"' | '\\') {
        output.push('\\');
    }
    output.push(escaped);
}

fn push_ansi_c_quoted_escape(
    escaped: char,
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
    output: &mut String,
) -> bool {
    let decoded = match escaped {
        'a' => '\u{7}',
        'b' => '\u{8}',
        'e' | 'E' => '\u{1b}',
        'f' => '\u{c}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\u{b}',
        '\\' | '\'' | '"' | '?' => escaped,
        'c' => {
            let Some(control) = characters.next() else {
                output.push('\\');
                output.push(escaped);
                return true;
            };
            let value = if control == '?' {
                0x7f
            } else {
                u32::from(control.to_ascii_uppercase()) & 0x1f
            };
            let Some(decoded) = char::from_u32(value).filter(|character| *character != '\0') else {
                return false;
            };
            decoded
        }
        'x' | 'u' | 'U' => {
            let maximum = if escaped == 'x' {
                2
            } else if escaped == 'u' {
                4
            } else {
                8
            };
            let Some(value) = ansi_c_digits(characters, 16, maximum) else {
                output.push('\\');
                output.push(escaped);
                return true;
            };
            let Some(decoded) = char::from_u32(value).filter(|character| *character != '\0') else {
                return false;
            };
            decoded
        }
        '0'..='7' => {
            let Some(mut value) = escaped.to_digit(8) else {
                return false;
            };
            for _ in 1..3 {
                let Some(digit) = characters.peek().and_then(|next| next.to_digit(8)) else {
                    break;
                };
                characters.next();
                value = value * 8 + digit;
            }
            let Some(decoded) = char::from_u32(value).filter(|character| *character != '\0') else {
                return false;
            };
            decoded
        }
        other => {
            output.push('\\');
            output.push(other);
            return true;
        }
    };
    output.push(decoded);
    true
}

fn ansi_c_digits(
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
    radix: u32,
    maximum: usize,
) -> Option<u32> {
    let mut value = None;
    for _ in 0..maximum {
        let Some(digit) = characters.peek().and_then(|next| next.to_digit(radix)) else {
            break;
        };
        characters.next();
        value = Some(value.unwrap_or(0) * radix + digit);
    }
    value
}

fn shell_variable_name(value: &str) -> Option<&str> {
    value
        .strip_prefix("${")
        .and_then(|value| value.strip_suffix('}'))
        .or_else(|| value.strip_prefix('$'))
        .filter(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|character| character == '_' || character.is_ascii_alphanumeric())
        })
}

fn assignment(token: &str) -> Option<(&str, &str)> {
    let (name, value) = shell_word(token).split_once('=')?;
    (!name.is_empty()
        && name
            .chars()
            .all(|character| character == '_' || character.is_ascii_alphanumeric()))
    .then_some((name, value))
}

fn latest_assignment(
    commands: &[(usize, String)],
    end: usize,
    name: &str,
) -> Option<(usize, String)> {
    commands[..end]
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, (_, command))| {
            ParsedShell::new(shell_code(command))
                .invocations
                .iter()
                .rev()
                .filter(|invocation| !invocation.is_empty())
                .filter(|invocation| invocation.iter().all(|token| assignment(token).is_some()))
                .find_map(|invocation| {
                    invocation.iter().rev().find_map(|token| {
                        assignment(token)
                            .filter(|(candidate, _)| *candidate == name)
                            .map(|(_, value)| (index, value.to_owned()))
                    })
                })
        })
}

fn lockfile_proof(commands: &[(usize, String)], acquisition: usize, lockfile: &str) -> bool {
    let command = shell_code(&commands[acquisition].1);
    let name = Path::new(lockfile)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(lockfile);
    let reviewed = commands[..acquisition].iter().any(|(_, candidate)| {
        !is_comment(candidate)
            && (candidate.trim_start().starts_with("test -f ")
                || candidate.trim_start().starts_with("test -r "))
            && (candidate.contains(lockfile) || candidate.contains(name))
    });
    if let Some(invocation) = cargo_package_invocation(command) {
        let manifest_options = invocation
            .iter()
            .filter(|token| {
                let token = shell_word(token);
                token == "--manifest-path" || token.starts_with("--manifest-path=")
            })
            .count();
        let root_manifest = match manifest_options {
            0 => bound_root_manifest_array(commands, acquisition, &invocation),
            1 => option_value_from_tokens(&invocation, "--manifest-path")
                .is_some_and(|path| path == "Cargo.toml"),
            _ => false,
        };
        let prior: Vec<_> = commands[..acquisition]
            .iter()
            .rev()
            .map(|(_, candidate)| shell_code(candidate))
            .filter(|candidate| !candidate.is_empty())
            .collect();
        let workspace_lock = prior
            .first()
            .is_some_and(|candidate| exact_file_test(candidate, "Cargo.lock"));
        let root_reset = prior
            .get(1)
            .is_some_and(|candidate| canonical_root_cd(candidate));
        return lockfile == "Cargo.lock"
            && workspace_lock
            && root_reset
            && root_manifest
            && invocation
                .iter()
                .any(|token| shell_word(token) == "--locked");
    }
    command.contains(lockfile)
        || (reviewed
            && (command.contains("--locked")
                || npm_ci(command)
                || command.contains("make wasm-pkg")
                || command.contains("scripts/publish-release-crates.sh")))
}

fn cargo_package_command(command: &str) -> bool {
    cargo_package_invocation(command).is_some()
}

fn cargo_package_invocation(command: &str) -> Option<Vec<String>> {
    let parsed = ParsedShell::new(command);
    (parsed.separators.is_empty() && parsed.invocations.len() == 1)
        .then(|| parsed.invocations.into_iter().next())
        .flatten()
        .filter(|invocation| {
            shell_program_with_index(invocation).is_some_and(|(program, index)| {
                program == "cargo"
                    && invocation
                        .get(index + 1)
                        .is_some_and(|argument| shell_word(argument) == "package")
            })
        })
}

fn canonical_root_cd(command: &str) -> bool {
    let parsed = ParsedShell::new(command);
    parsed.separators.is_empty()
        && parsed.invocations.len() == 1
        && shell_program_with_index(&parsed.invocations[0]).is_some_and(|(program, index)| {
            program == "cd"
                && parsed.invocations[0][index + 1..]
                    .iter()
                    .map(|token| shell_word(token))
                    .eq(["${{ github.workspace }}"])
        })
}

fn bound_root_manifest_array(
    commands: &[(usize, String)],
    acquisition: usize,
    invocation: &[String],
) -> bool {
    if !invocation
        .iter()
        .any(|token| shell_word(token) == "${package_args[@]}")
    {
        return false;
    }
    let prior: Vec<_> = commands[..acquisition]
        .iter()
        .rev()
        .map(|(_, command)| shell_code(command))
        .filter(|command| !command.is_empty())
        .collect();
    prior
        .first()
        .is_some_and(|command| exact_file_test(command, "Cargo.lock"))
        && prior
            .get(1)
            .is_some_and(|command| canonical_root_cd(command))
        && prior
            .get(2)
            .is_some_and(|command| root_manifest_array_declaration(command))
}

fn root_manifest_array_declaration(command: &str) -> bool {
    matches!(
        shell_code(command)
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .as_str(),
        "package_args=(\"--manifest-path\" \"Cargo.toml\")"
            | "package_args=(\"--manifest-path\" \"Cargo.toml\" \"${package_args[@]}\")"
    )
}

fn option_value_from_tokens(tokens: &[String], option: &str) -> Option<String> {
    tokens
        .windows(2)
        .find_map(|pair| (shell_word(&pair[0]) == option).then(|| shell_word(&pair[1]).to_owned()))
        .or_else(|| {
            tokens.iter().find_map(|token| {
                shell_word(token)
                    .strip_prefix(option)
                    .and_then(|value| value.strip_prefix('='))
                    .map(ToOwned::to_owned)
            })
        })
}

fn exact_file_test(command: &str, path: &str) -> bool {
    let parsed = ParsedShell::new(shell_code(command));
    parsed.separators.is_empty()
        && parsed.invocations.len() == 1
        && shell_program_with_index(&parsed.invocations[0]).is_some_and(|(program, index)| {
            program == "test"
                && (parsed.invocations[0][index + 1..]
                    .iter()
                    .map(|token| shell_word(token))
                    .eq(["-f", path])
                    || parsed.invocations[0][index + 1..]
                        .iter()
                        .map(|token| shell_word(token))
                        .eq(["-r", path]))
        })
}

fn digest_lock_proof(
    commands: &[(usize, String)],
    acquisition: usize,
    lockfile: &str,
    selector: &str,
) -> bool {
    let expected = format!(
        "jq -e --arg image \"{selector}\" '.include | any(.image == $image and (.image | test(\"@sha256:[a-f0-9]{{64}}$\")))' {lockfile}"
    );
    let expected = expected
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    commands[..acquisition].iter().any(|(_, candidate)| {
        shell_code(candidate)
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            == expected
    })
}

fn archive_lock_proof(
    commands: &[(usize, String)],
    acquisition: usize,
    verification: &str,
) -> bool {
    let proof: Vec<_> = verification.split('|').collect();
    if proof.len() != 3 {
        return false;
    }
    let digest = proof[0];
    let archive = proof[1];
    let source = proof[2];
    let checksum = commands[..acquisition].iter().any(|(_, command)| {
        executes_tool(command, "sha256sum") && command.contains(digest) && command.contains(archive)
    });
    let extracted = commands[..acquisition].iter().any(|(_, command)| {
        command.contains("tar ") && command.contains(archive) && command.contains(source)
    });
    let command = &commands[acquisition].1;
    checksum
        && extracted
        && command.contains("--locked")
        && command.contains(&format!("{source}/Cargo.toml"))
}

fn source_lock_proof(commands: &[(usize, String)], acquisition: usize, verification: &str) -> bool {
    let Some((lockfile, source)) = verification.split_once('|') else {
        return false;
    };
    let reviewed = commands[..acquisition].iter().any(|(_, candidate)| {
        !is_comment(candidate)
            && (candidate.trim_start().starts_with("test -f ")
                || candidate.trim_start().starts_with("test -r "))
            && candidate.contains(&format!("{source}/{lockfile}"))
    });
    let command = &commands[acquisition].1;
    reviewed && command.contains("--locked") && command.contains(&format!("{source}/Cargo.toml"))
}

fn is_comment(command: &str) -> bool {
    command.trim_start().starts_with('#')
}

fn shell_code(command: &str) -> &str {
    let (_, _, code_end) = shell_context_at_end(command);
    command[..code_end].trim_end()
}

fn npm_ci(command: &str) -> bool {
    let normalized = command
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    normalized.contains("npm ") && (normalized.contains(" ci ") || normalized.ends_with(" ci"))
}

fn executes_tool(command: &str, tool: &str) -> bool {
    if is_comment(command) {
        return false;
    }
    let command = command.trim_start();
    command.starts_with(&format!("{tool} "))
        || command.contains(&format!("| {tool} "))
        || command.contains(&format!("&& {tool} "))
        || command.contains(&format!("; {tool} "))
        || command.contains(&format!("$({tool} "))
        || (command.starts_with("timeout ")
            && command
                .split_ascii_whitespace()
                .nth(2)
                .is_some_and(|candidate| candidate == tool))
}

fn acquisition_marker(line: &str) -> Option<&str> {
    let key = line.trim().strip_prefix("# release-download:")?.trim();
    valid_acquisition_key(key).then_some(key)
}

fn valid_acquisition_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn acquires_code(line: &str) -> bool {
    let normalized = line
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let line = normalized.trim();
    if line.starts_with('#') || line.contains("cargo install --list") {
        return false;
    }
    if line.contains("npm install")
        && !line.contains("file:${runner_temp}/")
        && !line.contains("file:$archive")
    {
        return true;
    }
    if line.contains("cargo install") && !line.contains(" --path ") {
        return true;
    }
    if line.contains("pip install")
        && !line.contains("$wheel_tools/")
        && !line.contains("$wheel_tools\"/")
        && !line.contains("$uv_wheel")
    {
        return true;
    }
    [
        "curl ",
        "wget ",
        "gh release download",
        "git clone",
        "pip download",
        "cargo package",
        "cargo fetch",
        "docker run",
        "invoke-webrequest",
        "invoke-restmethod",
        "uv pip sync",
        "make wasm-pkg",
        "bash scripts/publish-release-crates.sh",
    ]
    .iter()
    .any(|needle| line.contains(needle))
        || npm_ci(line)
        || (executes_tool(line, "go") && line.contains("go install"))
        || (line.contains("uv build")
            && (!line.contains("--offline")
                || !line.contains("--no-python-downloads")
                || !line.contains("--no-build-isolation")))
        || ((line.contains("python -c") || line.contains("python3 -c"))
            && ["urlopen", "urllib", "requests", "http://", "https://"]
                .iter()
                .any(|needle| line.contains(needle)))
        || (line.contains("node -e")
            && ["fetch(", "https.get", "http.get"]
                .iter()
                .any(|needle| line.contains(needle)))
        || (line.contains("ruby -e")
            && ["open-uri", "uri.open"]
                .iter()
                .any(|needle| line.contains(needle)))
}

fn yaml_files(directory: &Path) -> Result<Vec<PathBuf>, WorkflowSecurityError> {
    let mut files = Vec::new();
    let entries = fs::read_dir(directory).map_err(|error| io_error(directory, error))?;
    for entry in entries {
        let path = entry.map_err(|error| io_error(directory, error))?.path();
        if path.is_dir() {
            files.extend(yaml_files(&path)?);
        } else if matches!(
            path.extension().and_then(|value| value.to_str()),
            Some("yml" | "yaml")
        ) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn read(path: &Path) -> Result<String, WorkflowSecurityError> {
    fs::read_to_string(path).map_err(|error| io_error(path, error))
}

fn display<'a>(root: &'a Path, path: &'a Path) -> &'a Path {
    path.strip_prefix(root).unwrap_or(path)
}

fn check_action_pins(root: &Path, path: &Path, text: &str, findings: &mut Vec<String>) {
    let document = match yaml::read(text) {
        Ok(document) => document,
        Err(error) => {
            findings.push(format!(
                "{}:{}: workflow YAML cannot be parsed: {error}",
                display(root, path).display(),
                error.line()
            ));
            return;
        }
    };
    let uses = uses_values(&document);
    let mut cursors: Vec<(&str, usize)> = Vec::new();
    for value in uses {
        let Some(action) = value else {
            findings.push(format!(
                "{}: a `uses` mapping value is not a string",
                display(root, path).display()
            ));
            continue;
        };
        let cursor = if let Some((_, cursor)) = cursors
            .iter_mut()
            .find(|(candidate, _)| *candidate == action)
        {
            cursor
        } else {
            cursors.push((action, 0));
            &mut cursors.last_mut().expect("just appended").1
        };
        let Some((line, suffix, next)) = locate_action(text, action, *cursor) else {
            findings.push(format!(
                "{}: cannot locate parsed action `{action}` in the YAML source",
                display(root, path).display()
            ));
            continue;
        };
        *cursor = next;
        if action.starts_with("./") {
            continue;
        }
        if !action.contains('@') {
            findings.push(format!(
                "{}:{}: third-party action has no revision",
                display(root, path).display(),
                line
            ));
            continue;
        }
        if !action_is_pinned(action) {
            findings.push(format!(
                "{}:{}: third-party action `{action}` is not pinned to a full commit SHA",
                display(root, path).display(),
                line
            ));
        }
        if !readable_version_comment(suffix) {
            findings.push(format!(
                "{}:{}: third-party action `{action}` needs a `# vN[.N...]` version comment",
                display(root, path).display(),
                line
            ));
        }
    }
}

fn check_selected_source_actions(root: &Path, path: &Path, text: &str, findings: &mut Vec<String>) {
    let Ok(document) = yaml::read(text) else {
        return;
    };
    let Some(jobs) = object_value(&document, "jobs").and_then(Value::as_object) else {
        return;
    };
    for (_, job) in jobs.iter() {
        let Some(steps) = object_value(job, "steps").and_then(Value::as_array) else {
            continue;
        };
        let mut selected_source = false;
        for step in steps {
            let uses = object_value(step, "uses").and_then(Value::as_str);
            if uses.is_some_and(|action| action.starts_with("actions/checkout@")) {
                let with = object_value(step, "with");
                let reference = with
                    .and_then(|value| object_value(value, "ref"))
                    .and_then(Value::as_str);
                let repository = with
                    .and_then(|value| object_value(value, "repository"))
                    .and_then(Value::as_str);
                let root_checkout = with.and_then(|value| object_value(value, "path")).is_none();
                let source_safe = repository
                    .is_none_or(|value| value == "${{ github.repository }}")
                    && reference.is_none_or(|value| {
                        matches!(value, "${{ github.sha }}" | "${{ github.workflow_sha }}")
                    });
                if root_checkout {
                    selected_source = !source_safe;
                }
                continue;
            }
            let working_directory = object_value(step, "working-directory").and_then(Value::as_str);
            if working_directory.is_none_or(directory_targets_repository_source)
                && object_value(step, "run")
                    .and_then(Value::as_str)
                    .is_some_and(|script| {
                        logical_lines(script)
                            .iter()
                            .any(|(_, command)| git_mutates_root_source(command))
                    })
            {
                selected_source = true;
            }
            let Some(action) = uses else {
                continue;
            };
            if selected_source && action.starts_with("./.github/actions/") {
                findings.push(format!(
                    "{}:{}: local action `{action}` resolves from selected source instead of workflow tooling",
                    display(root, path).display(),
                    source_line(text, action)
                ));
            }
        }
    }
}

fn git_mutates_root_source(command: &str) -> bool {
    let code = shell_code(command);
    ParsedShell::new(code)
        .invocations
        .iter()
        .any(|invocation| git_invocation_mutates_root_source(invocation))
}

fn git_invocation_mutates_root_source(invocation: &[String]) -> bool {
    let Some(("git", mut index)) = shell_program_with_index(invocation) else {
        return false;
    };
    index += 1;
    let mut directory = None;
    while let Some(argument) = invocation.get(index).map(|token| shell_word(token)) {
        if argument == "-C" {
            let Some(value) = invocation.get(index + 1).map(|token| shell_word(token)) else {
                return false;
            };
            directory = Some(value);
            index += 2;
        } else if matches!(
            argument,
            "-c" | "--config-env" | "--git-dir" | "--work-tree"
        ) {
            if invocation.get(index + 1).is_none() {
                return false;
            }
            index += 2;
        } else if argument.starts_with('-') {
            index += 1;
        } else {
            return matches!(argument, "checkout" | "switch" | "reset")
                && directory.is_none_or(directory_targets_repository_source);
        }
    }
    false
}

fn directory_targets_repository_source(directory: &str) -> bool {
    let directory = directory.trim_end_matches('/');
    ![
        "workflow-tooling",
        "./workflow-tooling",
        "$RUNNER_TEMP",
        "${{ runner.temp }}",
    ]
    .iter()
    .any(|root| lexically_within(directory, root))
}

fn lexically_within(path: &str, root: &str) -> bool {
    if path == root {
        return true;
    }
    path.strip_prefix(root)
        .and_then(|suffix| suffix.strip_prefix('/'))
        .is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .split('/')
                    .all(|component| !matches!(component, "" | "." | ".."))
        })
}

fn uses_values(document: &Value) -> Vec<Option<&str>> {
    let mut values = Vec::new();
    let mut pending = vec![document];
    while let Some(value) = pending.pop() {
        if let Some(object) = value.as_object() {
            let members: Vec<_> = object.iter().collect();
            for (name, child) in &members {
                if name.as_str() == "uses" {
                    values.push(child.as_str());
                }
            }
            pending.extend(members.into_iter().rev().map(|(_, child)| child));
        } else if let Some(items) = value.as_array() {
            pending.extend(items.iter().rev());
        }
    }
    values
}

fn locate_action<'a>(
    source: &'a str,
    action: &str,
    mut from: usize,
) -> Option<(usize, &'a str, usize)> {
    loop {
        let relative = source.get(from..)?.find(action)?;
        let start = from + relative;
        let end = start + action.len();
        let line_start = source[..start].rfind('\n').map_or(0, |index| index + 1);
        let prefix = &source[line_start..start];
        if !prefix.trim_start().starts_with('#') && has_uses_key(prefix) {
            let line = source[..start]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count()
                + 1;
            let line_end = source[end..]
                .find('\n')
                .map_or(source.len(), |relative| end + relative);
            return Some((line, &source[end..line_end], end));
        }
        from = end;
    }
}

fn has_uses_key(prefix: &str) -> bool {
    prefix.match_indices("uses").any(|(index, _)| {
        let boundary = index == 0
            || prefix[..index]
                .chars()
                .next_back()
                .is_some_and(|character| !character.is_ascii_alphanumeric() && character != '_');
        let rest = prefix[index + "uses".len()..]
            .trim_start_matches(['\'', '"'])
            .trim_start();
        boundary && rest.starts_with(':')
    })
}

fn readable_version_comment(suffix: &str) -> bool {
    let Some(comment) = suffix.split_once('#').map(|(_, comment)| comment.trim()) else {
        return false;
    };
    let Some(version) = comment.split_ascii_whitespace().next() else {
        return false;
    };
    let Some(numeric) = version.strip_prefix('v') else {
        return false;
    };
    let parts: Vec<_> = numeric.split('.').collect();
    (1..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn check_package_selectors(root: &Path, path: &Path, text: &str, findings: &mut Vec<String>) {
    let Ok(document) = yaml::read(text) else {
        return;
    };
    for script in values_named(&document, "run").into_iter().flatten() {
        for (line, command) in logical_lines(script) {
            if is_comment(&command) {
                continue;
            }
            if let Some(reason) = moving_selector(&command, script) {
                findings.push(format!(
                    "{}:{line}: workflow code uses {reason}",
                    display(root, path).display()
                ));
            }
        }
    }
}

fn values_named<'a>(document: &'a Value, wanted: &str) -> Vec<Option<&'a str>> {
    let mut values = Vec::new();
    let mut pending = vec![document];
    while let Some(value) = pending.pop() {
        if let Some(object) = value.as_object() {
            let members: Vec<_> = object.iter().collect();
            for (name, child) in &members {
                if name.as_str() == wanted {
                    values.push(child.as_str());
                }
            }
            pending.extend(members.into_iter().rev().map(|(_, child)| child));
        } else if let Some(items) = value.as_array() {
            pending.extend(items.iter().rev());
        }
    }
    values
}

fn logical_lines(text: &str) -> Vec<(usize, String)> {
    let mut logical = Vec::new();
    let mut start = 0;
    let mut command = String::new();
    let mut follows_shell_line_continuation = false;
    for (index, line) in text.lines().enumerate() {
        let follows_quoted_or_escaped_newline =
            command.ends_with('\n') || follows_shell_line_continuation;
        if command.is_empty() {
            start = index + 1;
        } else if !follows_quoted_or_escaped_newline {
            command.push(' ');
        }
        let trimmed = if follows_quoted_or_escaped_newline {
            line.trim_end()
        } else {
            line.trim()
        };
        command.push_str(trimmed);
        if is_comment(&command) {
            logical.push((start, std::mem::take(&mut command)));
            follows_shell_line_continuation = false;
            continue;
        }
        let (quote, shell_line_continuation, code_end) = shell_context_at_end(&command);
        if code_end < command.len() {
            command.truncate(command[..code_end].trim_end().len());
        }
        follows_shell_line_continuation = shell_line_continuation;
        if shell_line_continuation {
            command.pop();
            continue;
        }
        if quote.is_some() {
            command.push('\n');
            continue;
        }
        if !command.ends_with('|') && !command.ends_with("&&") {
            logical.push((start, std::mem::take(&mut command)));
        }
    }
    if !command.is_empty() {
        logical.push((start, command));
    }
    logical
}

fn is_release_workflow(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.starts_with("release-")
                || name.starts_with("qualify-")
                || name.starts_with("published-")
        })
}

fn check_privileged_runtime_selectors(
    root: &Path,
    path: &Path,
    text: &str,
    findings: &mut Vec<String>,
) {
    let Ok(document) = yaml::read(text) else {
        return;
    };
    let workflow_privileged = object_value(&document, "permissions").is_some_and(privileged_value)
        || object_value(&document, "env").is_some_and(contains_secret_reference);
    let Some(jobs) = object_value(&document, "jobs").and_then(Value::as_object) else {
        return;
    };
    for (_, job) in jobs.iter() {
        if workflow_privileged || privileged_value(job) {
            check_runtime_value(root, path, job, text, findings);
        }
    }
}

fn workflow_has_privilege(text: &str) -> bool {
    let Ok(document) = yaml::read(text) else {
        return false;
    };
    object_value(&document, "permissions").is_some_and(privileged_value)
        || object_value(&document, "env").is_some_and(contains_secret_reference)
        || object_value(&document, "jobs")
            .and_then(Value::as_object)
            .is_some_and(|jobs| jobs.iter().any(|(_, job)| privileged_value(job)))
}

fn contains_secret_reference(value: &Value) -> bool {
    if let Some(string) = value.as_str() {
        return string.to_ascii_lowercase().contains("${{ secrets.");
    }
    if let Some(object) = value.as_object() {
        return object
            .iter()
            .any(|(_, child)| contains_secret_reference(child));
    }
    value
        .as_array()
        .is_some_and(|items| items.iter().any(contains_secret_reference))
}

fn check_runtime_selectors(root: &Path, path: &Path, text: &str, findings: &mut Vec<String>) {
    let Ok(document) = yaml::read(text) else {
        return;
    };
    check_runtime_value(root, path, &document, text, findings);
}

fn check_runtime_value(
    root: &Path,
    path: &Path,
    value: &Value,
    source_text: &str,
    findings: &mut Vec<String>,
) {
    if let Some(object) = value.as_object() {
        let members: Vec<_> = object.iter().collect();
        if let Some(container) = object_value(value, "container") {
            check_runner_image(root, path, container, source_text, "container", findings);
        }
        if let Some(services) = object_value(value, "services").and_then(Value::as_object) {
            for (name, service) in services.iter() {
                check_runner_image(root, path, service, source_text, name.as_str(), findings);
            }
        }
        if let Some(action) = object_value(value, "uses").and_then(Value::as_str)
            && [
                "actions/setup-node@",
                "actions/setup-python@",
                "actions-rs/toolchain@",
                "anchore/sbom-action@",
                "astral-sh/setup-uv@",
                "dtolnay/rust-toolchain@",
            ]
            .iter()
            .any(|prefix| action.starts_with(prefix))
        {
            findings.push(format!(
                "{}:{}: release or privileged job delegates runtime acquisition to `{action}` instead of a repository-digest-verified artifact",
                display(root, path).display(),
                source_line(source_text, action)
            ));
        }
        for (key, child) in &members {
            if matches!(
                key.as_str(),
                "node-version" | "python-version" | "toolchain" | "RUSTUP_TOOLCHAIN"
            ) {
                let Some(selector) = child.as_str() else {
                    if child.as_object().is_some() || child.as_array().is_some() {
                        continue;
                    }
                    findings.push(format!(
                        "{}: runtime selector `{}` is not a string",
                        display(root, path).display(),
                        key.as_str()
                    ));
                    continue;
                };
                if !exact_version(selector) {
                    findings.push(format!(
                        "{}:{}: release or privileged job uses moving runtime selector `{selector}`",
                        display(root, path).display(),
                        source_line(source_text, selector)
                    ));
                }
            }
        }
        for (_, child) in members {
            check_runtime_value(root, path, child, source_text, findings);
        }
    } else if let Some(items) = value.as_array() {
        for child in items {
            check_runtime_value(root, path, child, source_text, findings);
        }
    }
}

fn check_runner_image(
    root: &Path,
    path: &Path,
    value: &Value,
    source_text: &str,
    owner: &str,
    findings: &mut Vec<String>,
) {
    let image = value
        .as_str()
        .or_else(|| object_value(value, "image").and_then(Value::as_str));
    let Some(image) = image else {
        findings.push(format!(
            "{}: release or privileged `{owner}` image is not a string",
            display(root, path).display()
        ));
        return;
    };
    if !exact_digest_image(image) {
        findings.push(format!(
            "{}:{}: release or privileged `{owner}` image `{image}` is not pinned to an exact digest",
            display(root, path).display(),
            source_line(source_text, image)
        ));
    }
}

fn exact_version(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn object_value<'a>(value: &'a Value, wanted: &str) -> Option<&'a Value> {
    value
        .as_object()?
        .iter()
        .find_map(|(name, child)| (name.as_str() == wanted).then_some(child))
}

fn source_line(source: &str, needle: &str) -> usize {
    source
        .lines()
        .position(|line| line.contains(needle))
        .map_or(1, |index| index + 1)
}

fn privileged_value(value: &Value) -> bool {
    if let Some(string) = value.as_str() {
        let lower = string.to_ascii_lowercase();
        return lower == "write-all"
            || lower == "write"
            || lower.contains("${{ secrets.")
            || [
                "npm publish",
                "cargo publish",
                "maturin publish",
                "twine upload",
                "gh release create",
            ]
            .iter()
            .any(|needle| lower.contains(needle));
    }
    if let Some(object) = value.as_object() {
        return object.iter().any(|(name, child)| {
            name.as_str() == "environment"
                || (name.as_str() == "permissions" && privileged_value(child))
                || privileged_value(child)
        });
    }
    value
        .as_array()
        .is_some_and(|items| items.iter().any(privileged_value))
}

fn moving_selector(line: &str, source: &str) -> Option<&'static str> {
    moving_selector_in_context(line, source, false)
}

fn moving_selector_in_context(
    line: &str,
    source: &str,
    nested_script: bool,
) -> Option<&'static str> {
    if nested_script && (opaque_command_source(line) || opaque_stateful_command_source(line)) {
        return Some("an opaque or stateful nested shell command source");
    }
    let Ok((outer, nested)) = split_nested_shell_scripts(line) else {
        return Some("an opaque nested shell script");
    };
    if nested.is_empty() {
        return moving_selector_command(line, source);
    }
    if let Some(reason) = moving_selector_command(&outer, source) {
        return Some(reason);
    }
    nested.into_iter().find_map(|script| {
        logical_lines(&script)
            .into_iter()
            .find_map(|(_, command)| moving_selector_in_context(&command, &script, true))
    })
}

fn split_nested_shell_scripts(command: &str) -> Result<(String, Vec<String>), ()> {
    let parsed = ParsedShell::new(command);
    let mut scripts = Vec::new();
    let mut script_indices = Vec::new();
    for (invocation_index, ((invocation, expansions), fixed_operands)) in parsed
        .invocations
        .iter()
        .zip(&parsed.runtime_expansions)
        .zip(&parsed.fixed_operands)
        .enumerate()
    {
        let Some(arguments) = nested_shell_arguments(invocation, expansions, fixed_operands)?
        else {
            continue;
        };
        let script_index = shell_script_index(invocation, expansions, arguments)?;
        if let Some(script_index) = script_index
            && let Some(script) = invocation.get(script_index)
        {
            if expansions.get(script_index).copied().unwrap_or(true) {
                return Err(());
            }
            scripts.push(script.clone());
            script_indices.push((invocation_index, script_index));
        }
    }
    let mut outer = String::new();
    for (invocation_index, invocation) in parsed.invocations.iter().enumerate() {
        for (token_index, token) in invocation.iter().enumerate() {
            if script_indices.contains(&(invocation_index, token_index)) {
                continue;
            }
            if !outer.is_empty() {
                outer.push(' ');
            }
            outer.push_str(token);
        }
        if let Some(separator) = parsed.separators.get(invocation_index) {
            outer.push(' ');
            outer.push_str(separator);
        }
    }
    Ok((outer, scripts))
}

fn nested_shell_arguments(
    invocation: &[String],
    expansions: &[bool],
    fixed_operands: &[bool],
) -> Result<Option<usize>, ()> {
    let Some((program, index)) = shell_program_with_context(invocation, Some(expansions))? else {
        return Ok(None);
    };
    if matches!(program, "bash" | "sh") {
        return Ok(Some(index + 1));
    }
    if program != "docker" {
        return Ok(None);
    }
    let global = scan_shell_options(
        invocation,
        Some(expansions),
        index + 1,
        DOCKER_GLOBAL_OPTIONS,
        true,
        None,
    )?;
    if global.query_only {
        return Ok(None);
    }
    let Some(subcommand) = invocation.get(global.next).map(|token| shell_word(token)) else {
        return Ok(None);
    };
    let run = if subcommand == "run" {
        global.next
    } else if subcommand == "container"
        && invocation
            .get(global.next + 1)
            .is_some_and(|token| shell_word(token) == "run")
    {
        global.next + 1
    } else {
        return Ok(None);
    };
    let options = scan_shell_options(
        invocation,
        Some(expansions),
        run + 1,
        DOCKER_RUN_OPTIONS,
        false,
        Some(fixed_operands),
    )?;
    if options.query_only {
        return Ok(None);
    }
    let image = options.next;
    let Some(image_operand) = invocation.get(image) else {
        return Err(());
    };
    if expansions.get(image).copied().unwrap_or(true)
        && !matches!(
            shell_word(image_operand),
            "$POLICY_IMAGE" | "${POLICY_IMAGE}"
        )
    {
        return Err(());
    }
    let command = image + 1;
    if let Some(entrypoint) = options.entrypoint.filter(|value| !value.is_empty()) {
        let actual: Vec<_> = std::iter::once(entrypoint.to_owned())
            .chain(invocation[command..].iter().cloned())
            .collect();
        let actual_expansions: Vec<_> = std::iter::once(false)
            .chain(expansions[command..].iter().copied())
            .collect();
        return shell_program_with_context(&actual, Some(&actual_expansions)).map(|shell| {
            shell.and_then(|(program, index)| is_shell_program(program).then_some(command + index))
        });
    }
    let Some((program, nested_index)) =
        shell_program_with_context(&invocation[command..], Some(&expansions[command..]))?
    else {
        return Ok(None);
    };
    Ok(is_shell_program(program).then_some(command + nested_index + 1))
}

fn is_shell_program(program: &str) -> bool {
    matches!(program.rsplit('/').next(), Some("bash" | "sh"))
}

fn shell_script_index(
    invocation: &[String],
    expansions: &[bool],
    mut cursor: usize,
) -> Result<Option<usize>, ()> {
    loop {
        let Some(option) = invocation.get(cursor).map(|token| shell_word(token)) else {
            return Ok(None);
        };
        if expansions.get(cursor).copied().unwrap_or(true) {
            return Err(());
        }
        if option == "--" || !option.starts_with(['-', '+']) {
            return Ok(None);
        }
        if shell_command_string_option(option) {
            return Ok(Some(cursor + 1));
        }
        cursor += 1;
        if matches!(
            option,
            "-o" | "+o" | "-O" | "+O" | "--init-file" | "--rcfile"
        ) {
            cursor += 1;
        }
    }
}

fn shell_command_string_option(option: &str) -> bool {
    option.starts_with('-') && !option.starts_with("--") && option.contains('c')
}

fn opaque_command_source(command: &str) -> bool {
    let parsed = ParsedShell::new(shell_code(command));
    parsed
        .invocations
        .iter()
        .zip(&parsed.runtime_expansions)
        .any(|(invocation, expansions)| {
            let Some((_, program)) = shell_program_with_index(invocation) else {
                return false;
            };
            expansions.get(program).copied().unwrap_or(false)
                && !statically_classifiable_program(invocation, expansions, program)
        })
}

fn opaque_stateful_command_source(command: &str) -> bool {
    if !persistent_shell_state_change(command) {
        return false;
    }
    let parsed = ParsedShell::new(shell_code(command));
    parsed.invocations.iter().any(|invocation| {
        let Some((mut program, index)) = shell_program_with_index(invocation) else {
            return false;
        };
        if program == "builtin" {
            let Some(next) = invocation.get(index + 1) else {
                return false;
            };
            program = shell_word(next);
        }
        matches!(program, "." | "source" | "eval" | "exec")
    })
}

fn statically_classifiable_program(
    invocation: &[String],
    expansions: &[bool],
    program: usize,
) -> bool {
    let basename = shell_word(&invocation[program])
        .rsplit('/')
        .next()
        .unwrap_or(&invocation[program]);
    if !basename.is_empty() && !basename.contains(['$', '`']) {
        return true;
    }
    invocation
        .get(program + 1)
        .is_some_and(|argument| argument == "-m")
        && invocation.get(program + 2).is_some_and(|module| {
            !module.is_empty()
                && !expansions.get(program + 2).copied().unwrap_or(true)
                && module
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
        })
}

fn moving_selector_command(line: &str, source: &str) -> Option<&'static str> {
    let lower = line.to_ascii_lowercase();
    let normalized = lower.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
    let lower = normalized.as_str();
    if ["@latest", ":latest", "@main", "@master"]
        .iter()
        .any(|selector| lower.contains(selector))
    {
        return Some("a moving package selector");
    }
    if let Some(command) = lower
        .split("npm install ")
        .nth(1)
        .or_else(|| lower.split("npm i ").nth(1))
    {
        let mut packages = Vec::new();
        let mut skip_value = false;
        for token in command.split_ascii_whitespace() {
            let token = token.trim_matches(['\'', '"']);
            if skip_value {
                skip_value = false;
                continue;
            }
            if matches!(token, "--prefix" | "--cache") {
                skip_value = true;
            } else if !token.starts_with('-') {
                packages.push(token);
            }
        }
        if packages.is_empty()
            || packages
                .iter()
                .any(|package| !exact_npm_package(package, source))
        {
            return Some("an unpinned npm package");
        }
    }
    if lower.contains("cargo install ") && !lower.contains("cargo install --list") {
        let command = lower.split("cargo install ").nth(1).unwrap_or_default();
        let tokens: Vec<_> = command
            .split_ascii_whitespace()
            .map(|token| token.trim_matches(['\'', '"']))
            .collect();
        let version = tokens
            .windows(2)
            .find_map(|pair| (pair[0] == "--version").then_some(pair[1]))
            .or_else(|| {
                tokens
                    .iter()
                    .find_map(|token| token.strip_prefix("--version="))
            });
        let package = tokens
            .iter()
            .take_while(|token| !token.starts_with('-'))
            .next()
            .copied();
        let exact_registry = package.is_some_and(exact_cargo_identity)
            && version.is_some_and(exact_package_version)
            && tokens.contains(&"--locked");
        let exact_local = lower.contains(" --path \"$source\"")
            && lower.contains(" --locked")
            && verified_local_archive(source, "$archive", "$source", line);
        let exact = exact_registry || exact_local;
        if !exact {
            return Some("a cargo install without an exact version and lockfile");
        }
    }
    if let Some(command) = lower.split("pip install ").nth(1) {
        let tokens: Vec<_> = command.split_ascii_whitespace().collect();
        let hash_lock = tokens.contains(&"--require-hashes") && requirement_lock(&tokens);
        let verified_wheel = lower.contains("\"$uv_wheel\"")
            && verified_local_archive(source, "$uv_wheel", "$uv_wheel", "pip install");
        let mut packages = Vec::new();
        let mut skip_value = false;
        for token in tokens {
            let token = token.trim_matches(['\'', '"']);
            if skip_value {
                skip_value = false;
                continue;
            }
            if matches!(
                token,
                "-r" | "--requirement"
                    | "-c"
                    | "--constraint"
                    | "--index-url"
                    | "--extra-index-url"
                    | "--only-binary"
                    | "--python"
            ) {
                skip_value = true;
            } else if !token.starts_with('-') {
                packages.push(token);
            }
        }
        let exact_packages = !packages.is_empty()
            && packages.iter().all(|package| {
                package.split_once("==").is_some_and(|(name, version)| {
                    exact_pip_identity(name) && exact_package_version(version)
                })
            });
        let exact = hash_lock || verified_wheel || exact_packages;
        if !exact {
            return Some("a pip install without an exact version or hash lock");
        }
    }
    None
}

fn requirement_lock(tokens: &[&str]) -> bool {
    tokens
        .windows(2)
        .find_map(|pair| matches!(pair[0], "-r" | "--requirement").then_some(pair[1]))
        .or_else(|| {
            tokens
                .iter()
                .find_map(|token| token.strip_prefix("--requirement="))
        })
        .is_some_and(|path| {
            let path = path.trim_matches(['\'', '"']);
            !path.is_empty()
                && !path
                    .chars()
                    .any(|character| matches!(character, '$' | '*' | '?' | '[' | ']'))
                && matches!(
                    Path::new(path).extension().and_then(|value| value.to_str()),
                    Some("txt" | "lock")
                )
        })
}

fn exact_package_version(version: &str) -> bool {
    let (without_build, build) = version
        .split_once('+')
        .map_or((version, None), |(base, suffix)| (base, Some(suffix)));
    let (core, prerelease) = without_build
        .split_once('-')
        .map_or((without_build, None), |(base, suffix)| (base, Some(suffix)));
    exact_version(core) && prerelease.is_none_or(version_suffix) && build.is_none_or(version_suffix)
}

fn version_suffix(suffix: &str) -> bool {
    !suffix.is_empty()
        && suffix.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn exact_cargo_identity(name: &str) -> bool {
    exact_unscoped_identity(name, &['-', '_'])
}

fn exact_pip_identity(name: &str) -> bool {
    exact_unscoped_identity(name, &['-', '_', '.'])
}

fn exact_unscoped_identity(name: &str, punctuation: &[char]) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || punctuation.contains(&character))
}

fn exact_npm_package(package: &str, source: &str) -> bool {
    if package == "file:$archive" {
        return verified_local_archive(source, "$archive", "$archive", "npm install");
    }
    package
        .rsplit_once('@')
        .is_some_and(|(name, version)| exact_npm_identity(name) && exact_version(version))
}

fn exact_npm_identity(name: &str) -> bool {
    if let Some(scoped) = name.strip_prefix('@') {
        return scoped.split_once('/').is_some_and(|(scope, package)| {
            exact_unscoped_identity(scope, &['-', '_'])
                && exact_unscoped_identity(package, &['-', '_'])
        });
    }
    exact_unscoped_identity(name, &['-', '_'])
}

fn verified_local_archive(source: &str, archive: &str, installed: &str, install: &str) -> bool {
    let commands = logical_lines(source);
    let Some(install_index) = commands.iter().position(|(_, command)| {
        let code = shell_code(command);
        code.contains(install) && code.contains(installed)
    }) else {
        return false;
    };
    let Some(acquired) = commands[..install_index].iter().position(|(_, command)| {
        let code = shell_code(command);
        acquires_code(code) && code.contains(archive)
    }) else {
        return false;
    };
    let integrity_approved =
        latest_assignment(&commands, acquired, "integrity").is_some_and(|(assignment, value)| {
            value.starts_with("sha512-")
                && value.len() > 20
                && binding_is_fresh(&commands, assignment, acquired)
        });
    let mut state = SriProofState {
        decoded: false,
        hashed: false,
        verified: false,
        integrity_approved,
        fail_stop: true,
        environment_sealed: true,
        interpreter_hooks: InterpreterHooks::sealed(),
    };
    let mut case = None;
    let mut used = false;
    for (index, (_, command)) in commands
        .iter()
        .enumerate()
        .take(install_index + 1)
        .skip(acquired + 1)
    {
        let code = shell_code(command);
        if code.is_empty() {
            continue;
        }
        if case_start(code) {
            if case.is_some() {
                return false;
            }
            case = Some(CasePaths::new(state));
            continue;
        }
        if case_branch(code) && case.as_ref().is_some_and(CasePaths::expects_branch) {
            let Some(paths) = case.as_mut() else {
                return false;
            };
            state = paths.begin_branch(state, code);
            continue;
        }
        if code.trim() == ";;" {
            let Some(paths) = case.as_mut() else {
                return false;
            };
            paths.close_branch(state);
            continue;
        }
        if case_end(code) {
            let Some(paths) = case.take() else {
                return false;
            };
            state = paths.finish(state, merge_sri_states);
            continue;
        }
        if let Some(enabled) = errexit_transition(code) {
            state.fail_stop = enabled;
            if !enabled {
                state.verified = false;
            }
            continue;
        }
        if persistent_shell_state_change(code) {
            state.environment_sealed = false;
            state.verified = false;
            state.decoded = false;
            state.hashed = false;
            continue;
        }
        update_interpreter_hooks(code, &mut state.interpreter_hooks);
        if let Some(value) = exact_assignment(code, "integrity") {
            state.integrity_approved = value.starts_with("sha512-") && value.len() > 20;
            state.decoded = false;
            state.hashed = false;
            state.verified = false;
            continue;
        }
        if canonical_local_sha256_proof(&commands, acquired, code, archive) {
            state.verified = true;
            continue;
        }
        let decoded_step = code.contains("${integrity#sha512-}")
            && canonical_sri_decode(code)
            && state.integrity_approved;
        state.decoded |= decoded_step;
        let hashed_step = canonical_sri_hash(code, archive);
        state.hashed |= hashed_step;
        if state.decoded
            && state.hashed
            && state.fail_stop
            && state.environment_sealed
            && canonical_sri_comparison(code)
        {
            state.verified = true;
            continue;
        }
        if decoded_step || hashed_step {
            continue;
        }
        let uses_archive = if archive == installed && index == install_index {
            canonical_artifact_use(code, archive)
        } else {
            code.contains(archive)
                && code.contains(installed)
                && (executes_tool(code, "tar") || executes_tool(code, "unzip"))
        };
        if uses_archive {
            if !state.verified
                || !state.environment_sealed
                || (archive == installed
                    && !artifact_use_environment_is_data(state.interpreter_hooks, code))
            {
                return false;
            }
            used = true;
            state.verified = false;
        } else if !(state.verified && canonical_epoch_transition(code, archive)) {
            state.verified = false;
            state.decoded = false;
            state.hashed = false;
        }
    }
    case.is_none() && used
}

fn parse_inventory<'a>(inventory: &'a str, findings: &mut Vec<String>) -> Vec<InventoryRecord<'a>> {
    let mut records = Vec::new();
    for (index, line) in inventory.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() != 6 {
            findings.push(format!(
                "{INVENTORY}:{}: expected six tab-separated fields",
                index + 1
            ));
            continue;
        }
        let [name, key, source, selector, kind, verification] = fields.as_slice() else {
            unreachable!("field count checked")
        };
        if !valid_acquisition_key(key) {
            findings.push(format!(
                "{INVENTORY}:{}: {name} has invalid acquisition key `{key}`",
                index + 1
            ));
        }
        records.push(InventoryRecord {
            line: index + 1,
            name,
            key,
            source,
            selector,
            kind,
            verification,
        });
    }
    if records.is_empty() {
        findings.push(format!("{INVENTORY}: release-download inventory is empty"));
    }
    records
}

fn check_inventory_records(
    records: &[InventoryRecord<'_>],
    mut lookup: impl FnMut(&str) -> Result<Option<String>, WorkflowSecurityError>,
    findings: &mut Vec<String>,
) -> Result<(), WorkflowSecurityError> {
    for record in records {
        let InventoryRecord {
            line,
            name,
            key,
            source,
            selector,
            kind,
            verification,
        } = *record;
        let Some(source_text) = lookup(source)? else {
            findings.push(format!(
                "{INVENTORY}:{line}: {name} source `{source}` is missing"
            ));
            continue;
        };
        let selector_present = source_text.contains(selector)
            || (kind == "lockfile"
                && selector == "cargo package --locked"
                && yaml::read(&source_text).is_ok_and(|document| {
                    values_named(&document, "run")
                        .into_iter()
                        .flatten()
                        .flat_map(logical_lines)
                        .any(|(_, command)| {
                            let code = shell_code(&command);
                            cargo_package_command(code)
                                && contains_exact_shell_word(code, "--locked")
                        })
                }));
        if !selector_present {
            findings.push(format!(
                "{INVENTORY}:{line}: {name} selector `{selector}` is absent from {source}"
            ));
        }
        if key == WASM_BINDGEN_KEY {
            let refusal = match lookup("Cargo.lock")? {
                Some(lock) => wasm_bindgen_release::check_archive_record(selector, &lock).err(),
                None => Some("Cargo.lock is missing".to_owned()),
            };
            if let Some(refusal) = refusal {
                findings.push(format!("{INVENTORY}:{line}: {name}: {refusal}"));
            }
        }
        match kind {
            "sha256" => {
                let digest_is_valid = verification.len() == 64
                    && verification.bytes().all(|byte| byte.is_ascii_hexdigit());
                if !digest_is_valid || !source_text.contains(verification) {
                    findings.push(format!(
                        "{INVENTORY}:{line}: {name} has no matching pinned SHA-256 in {source}"
                    ));
                }
            }
            "sha512-sri" => {
                if !verification.starts_with("sha512-") || !source_text.contains(verification) {
                    findings.push(format!(
                        "{INVENTORY}:{line}: {name} has no matching pinned SHA-512 SRI in {source}"
                    ));
                }
            }
            "lockfile" => {
                if lookup(verification)?.is_none() {
                    findings.push(format!(
                        "{INVENTORY}:{line}: {name} lockfile `{verification}` is missing"
                    ));
                }
            }
            "digest-lock" => {
                let valid = lookup(verification)?
                    .and_then(|contents| json::read(&contents).ok())
                    .is_some_and(|lock| {
                        object_value(&lock, "include")
                            .and_then(Value::as_array)
                            .is_some_and(|items| {
                                let images: Vec<_> = items
                                    .iter()
                                    .filter_map(|item| {
                                        object_value(item, "image").and_then(Value::as_str)
                                    })
                                    .collect();
                                !images.is_empty()
                                    && images.iter().all(|image| exact_digest_image(image))
                            })
                    });
                if !valid {
                    findings.push(format!(
                        "{INVENTORY}:{line}: {name} digest lock `{verification}` is missing or contains a moving image"
                    ));
                }
            }
            "archive-lock" => {
                let proof: Vec<_> = verification.split('|').collect();
                let valid = proof.len() == 3
                    && proof[0].len() == 64
                    && proof[0].bytes().all(|byte| byte.is_ascii_hexdigit())
                    && proof.iter().all(|required| source_text.contains(required));
                if !valid {
                    findings.push(format!(
                        "{INVENTORY}:{line}: {name} lacks a digest-bound extracted lock in {source}"
                    ));
                }
            }
            "source-lock" => {
                let valid = if let Some((lockfile, source_root)) = verification.split_once('|') {
                    lookup(lockfile)?.is_some()
                        && !source_root.is_empty()
                        && source_text.contains(source_root)
                } else {
                    false
                };
                if !valid {
                    findings.push(format!(
                        "{INVENTORY}:{line}: {name} lacks a selected source lock in {source}"
                    ));
                }
            }
            "registry-metadata" => {
                if !REGISTRY_METADATA_PREFIXES.contains(&verification)
                    || !selector.starts_with(verification)
                    || !source_text.contains(verification)
                {
                    findings.push(format!(
                        "{INVENTORY}:{line}: {name} names no allowed registry metadata endpoint prefix selecting its fetch in {source}"
                    ));
                }
            }
            "registry-attestation" => {
                let proof: Vec<&str> = verification.split('|').collect();
                if proof.len() < 4 || proof.iter().any(|required| !source_text.contains(required)) {
                    findings.push(format!(
                        "{INVENTORY}:{line}: {name} lacks the independent registry and attestation proof in {source}"
                    ));
                }
            }
            other => findings.push(format!(
                "{INVENTORY}:{line}: {name} has unknown verification kind `{other}`"
            )),
        }
    }
    for (index, record) in records.iter().enumerate() {
        if records[..index]
            .iter()
            .any(|seen| seen.source == record.source && seen.key == record.key)
        {
            continue;
        }
        let Some(source_text) = lookup(record.source)? else {
            continue;
        };
        let marker = format!("# release-download: {}", record.key);
        let markers = source_text
            .lines()
            .filter(|line| line.trim() == marker)
            .count();
        if markers != 1 {
            findings.push(format!(
                "{INVENTORY}:{}: acquisition key `{}` must have exactly one marker in {}; found {markers}",
                record.line, record.key, record.source
            ));
        }
    }
    Ok(())
}

fn exact_digest_image(image: &str) -> bool {
    image.rsplit_once("@sha256:").is_some_and(|(name, digest)| {
        !name.is_empty()
            && digest.len() == 64
            && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

fn action_is_pinned(action: &str) -> bool {
    action.rsplit_once('@').is_some_and(|(_, revision)| {
        revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}
