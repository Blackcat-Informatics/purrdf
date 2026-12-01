// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Supply-chain policy for GitHub Actions workflows and release downloads.

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use purrdf_lex::{
    json::{self, Value},
    yaml,
};

mod proof_grammar;

use proof_grammar::{
    CasePaths, DigestProofState, InterpreterHooks, ProofEnvironment, RunStep, SriProofState,
    artifact_use_environment_is_data, case_branch, case_end, case_start, errexit_transition,
    merge_sri_states, nested_shell_execution, persistent_shell_state_change, proof_environment_at,
    run_steps, update_interpreter_hooks,
};

const INVENTORY: &str = ".github/release-downloads.tsv";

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
    separators: Vec<String>,
}

impl ParsedShell {
    fn new(command: &str) -> Self {
        let mut invocations = vec![Vec::new()];
        let mut separators = Vec::new();
        for token in shell_tokens(command) {
            if shell_separator(&token) {
                separators.push(token);
                invocations.push(Vec::new());
            } else {
                invocations
                    .last_mut()
                    .expect("initial invocation")
                    .push(token);
            }
        }
        Self {
            invocations,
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
    let Some(first) = parsed.invocations.first() else {
        return false;
    };
    canonical_artifact_invocation(first, artifact)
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

fn canonical_artifact_invocation(invocation: &[String], artifact: &str) -> bool {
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
            (arguments.first().is_some_and(|value| *value == artifact)
                && !invocation_has_redirection(invocation))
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
        "$cargo_c_source/",
        "${cargo_c_source}/",
        "$PURRDF_RELEASE_SOURCE/",
        "${PURRDF_RELEASE_SOURCE}/",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
        || matches!(path, "$source" | "$cargo_c_source")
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
    let mut index = 0;
    loop {
        while invocation.get(index).is_some_and(|token| {
            shell_word(token)
                .split_once('=')
                .is_some_and(|(name, _)| !name.is_empty())
        }) {
            index += 1;
        }
        let program = shell_word(invocation.get(index)?);
        match program.rsplit('/').next().unwrap_or(program) {
            "command" => index += 1,
            "env" => {
                index += 1;
                while invocation
                    .get(index)
                    .is_some_and(|token| shell_word(token).starts_with('-'))
                {
                    index += 1;
                }
                while invocation
                    .get(index)
                    .is_some_and(|token| assignment(token).is_some())
                {
                    index += 1;
                }
            }
            "sudo" => {
                index += 1;
                while invocation
                    .get(index)
                    .is_some_and(|token| shell_word(token).starts_with('-'))
                {
                    let option = shell_word(&invocation[index]);
                    index += 1;
                    if matches!(option, "-u" | "--user" | "-g" | "--group") {
                        index += 1;
                    }
                }
            }
            "timeout" => {
                index += 1;
                while invocation
                    .get(index)
                    .is_some_and(|token| shell_word(token).starts_with('-'))
                {
                    index += 1;
                }
                index += 1;
            }
            _ => return program.rsplit('/').next().map(|program| (program, index)),
        }
    }
}

fn shell_tokens(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut characters = command.chars().peekable();
    while let Some(character) = characters.next() {
        if let Some(delimiter) = quote {
            if character == delimiter {
                quote = None;
            } else if character == '\\' && delimiter == '"' {
                if let Some(escaped) = characters.next() {
                    current.push(escaped);
                }
            } else {
                current.push(character);
            }
            continue;
        }
        match character {
            '\'' | '"' => quote = Some(character),
            '\\' => {
                if let Some(escaped) = characters.next() {
                    current.push(escaped);
                }
            }
            character if character.is_whitespace() => push_shell_token(&mut tokens, &mut current),
            ';' | '|' | '&' => {
                push_shell_token(&mut tokens, &mut current);
                let mut operator = character.to_string();
                if characters.peek().is_some_and(|next| *next == character) {
                    operator.push(character);
                    characters.next();
                }
                tokens.push(operator);
            }
            '>' => {
                let prefix = if current.bytes().all(|byte| byte.is_ascii_digit()) {
                    std::mem::take(&mut current)
                } else {
                    String::new()
                };
                push_shell_token(&mut tokens, &mut current);
                let mut operator = format!("{prefix}>");
                if characters.peek().is_some_and(|next| *next == '>') {
                    operator.push('>');
                    characters.next();
                }
                tokens.push(operator);
            }
            _ => current.push(character),
        }
    }
    push_shell_token(&mut tokens, &mut current);
    tokens
}

fn push_shell_token(tokens: &mut Vec<String>, current: &mut String) {
    if !current.is_empty() {
        tokens.push(std::mem::take(current));
    }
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
    let mut single_quoted = false;
    let mut double_quoted = false;
    let mut escaped = false;
    let mut previous = None;
    for (index, character) in command.char_indices() {
        if escaped {
            escaped = false;
            previous = Some(character);
            continue;
        }
        if character == '\\' && !single_quoted {
            escaped = true;
            previous = Some(character);
            continue;
        }
        match character {
            '\'' if !double_quoted => single_quoted = !single_quoted,
            '"' if !single_quoted => double_quoted = !double_quoted,
            '#' if !single_quoted && !double_quoted && previous.is_none_or(char::is_whitespace) => {
                return command[..index].trim_end();
            }
            _ => {}
        }
        previous = Some(character);
    }
    command.trim_end()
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
    for (index, line) in text.lines().enumerate() {
        if command.is_empty() {
            start = index + 1;
        } else {
            command.push(' ');
        }
        let trimmed = line.trim();
        command.push_str(trimmed.strip_suffix('\\').unwrap_or(trimmed));
        if !trimmed.ends_with('\\')
            && !trimmed.ends_with('|')
            && !trimmed.ends_with("||")
            && !trimmed.ends_with("&&")
        {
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
        let exact_local = [
            ("$cargo_c_archive", "$cargo_c_source"),
            ("$archive", "$source"),
        ]
        .iter()
        .any(|(archive, extracted)| {
            lower.contains(&format!(" --path \"{extracted}\""))
                && lower.contains(" --locked")
                && verified_local_archive(source, archive, extracted, line)
        });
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
            key: _,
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

fn package_fixture_findings(path: &str, source: &str) -> Vec<String> {
    let mut findings = Vec::new();
    check_package_selectors(Path::new("."), Path::new(path), source, &mut findings);
    findings
}

fn action_fixture_findings(source: &str) -> Vec<String> {
    let mut findings = Vec::new();
    check_action_pins(
        Path::new("."),
        Path::new(".github/workflows/fixture.yaml"),
        source,
        &mut findings,
    );
    findings
}

fn selected_source_action_fixture_findings(source: &str) -> Vec<String> {
    let mut findings = Vec::new();
    check_selected_source_actions(
        Path::new("."),
        Path::new(".github/workflows/fixture.yaml"),
        source,
        &mut findings,
    );
    findings
}

fn runtime_fixture_findings(path: &str, source: &str) -> Vec<String> {
    let mut findings = Vec::new();
    check_runtime_selectors(Path::new("."), Path::new(path), source, &mut findings);
    findings
}

fn privileged_runtime_fixture_findings(source: &str) -> Vec<String> {
    let mut findings = Vec::new();
    check_privileged_runtime_selectors(
        Path::new("."),
        Path::new(".github/workflows/fixture.yaml"),
        source,
        &mut findings,
    );
    findings
}

fn conditional_acquisition_fixture_findings(path: &str, source: &str) -> Vec<String> {
    let mut findings = Vec::new();
    let records = Vec::new();
    if should_scan_acquisitions(Path::new(path), false, path, &records, source) {
        check_acquisition_inventory(
            Path::new("."),
            Path::new(path),
            source,
            &records,
            &mut findings,
        );
    }
    findings
}

fn inventory_fixture_findings(inventory: &str, files: &[(&str, &str)]) -> Vec<String> {
    let mut findings = Vec::new();
    let records = parse_inventory(inventory, &mut findings);
    let result = check_inventory_records(
        &records,
        |path| {
            Ok(files
                .iter()
                .find_map(|(name, contents)| (*name == path).then(|| (*contents).to_owned())))
        },
        &mut findings,
    );
    if let Err(error) = result {
        findings.push(error.to_string());
    }
    findings
}

fn acquisition_fixture_findings(inventory: &str, source: &str) -> Vec<String> {
    acquisition_fixture_findings_with_files(inventory, source, &[])
}

fn acquisition_fixture_findings_with_files(
    inventory: &str,
    source: &str,
    files: &[(&str, &str)],
) -> Vec<String> {
    let mut findings = Vec::new();
    let records = parse_inventory(inventory, &mut findings);
    let result = check_inventory_records(
        &records,
        |path| {
            Ok(if path == "workflow.yaml" {
                Some(source.to_owned())
            } else {
                files
                    .iter()
                    .find_map(|(name, contents)| (*name == path).then(|| (*contents).to_owned()))
            })
        },
        &mut findings,
    );
    if let Err(error) = result {
        findings.push(error.to_string());
    }
    check_acquisition_inventory(
        Path::new("."),
        Path::new("workflow.yaml"),
        source,
        &records,
        &mut findings,
    );
    findings
}

pub(crate) fn self_test_cases() -> Vec<(&'static str, bool)> {
    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SRI: &str = "sha512-012345678901234567890";
    let invalid_action = action_fixture_findings("steps:\n  - uses: actions/checkout@v4 # v4\n");
    let valid_action =
        action_fixture_findings(&format!("steps:\n  - uses: actions/checkout@{SHA} # v4\n"));
    let uncommented_action =
        action_fixture_findings(&format!("steps:\n  - uses: actions/checkout@{SHA}\n"));
    let unreadable_action = action_fixture_findings(&format!(
        "steps:\n  - uses: actions/checkout@{SHA} # pinned\n"
    ));
    let comment_decoy_action = action_fixture_findings(&format!(
        "# uses: actions/checkout@{SHA} # v4\nsteps:\n  - uses: actions/checkout@{SHA}\n"
    ));
    let spaced_action = action_fixture_findings("steps:\n  - uses : actions/checkout@v4 # v4\n");
    let flow_action = action_fixture_findings("steps: [{uses: actions/checkout@v4}] # v4\n");
    let valid_flow_action =
        action_fixture_findings(&format!("steps: [{{uses: actions/checkout@{SHA}}}] # v4\n"));
    let selected_source_action = selected_source_action_fixture_findings(&format!(
        "jobs:\n  build:\n    steps:\n      - uses: actions/checkout@{SHA}\n        with: {{ref: '${{{{ needs.source.outputs.sha }}}}'}}\n      - uses: ./.github/actions/verified-syft\n"
    ));
    let selected_source_tooling_action = selected_source_action_fixture_findings(&format!(
        "jobs:\n  build:\n    steps:\n      - uses: actions/checkout@{SHA}\n        with: {{ref: '${{{{ needs.source.outputs.sha }}}}'}}\n      - uses: actions/checkout@{SHA}\n        with: {{ref: '${{{{ github.workflow_sha }}}}', path: workflow-tooling}}\n      - uses: ./workflow-tooling/.github/actions/verified-syft\n"
    ));
    let external_default_source_action = selected_source_action_fixture_findings(&format!(
        "jobs:\n  build:\n    steps:\n      - uses: actions/checkout@{SHA}\n        with: {{repository: example/tooling}}\n      - uses: ./.github/actions/verified-syft\n"
    ));
    let default_source_action = selected_source_action_fixture_findings(&format!(
        "jobs:\n  build:\n    steps:\n      - uses: actions/checkout@{SHA}\n      - uses: ./.github/actions/verified-syft\n"
    ));
    let run_checkout_source_action = selected_source_action_fixture_findings(
        "jobs:\n  build:\n    steps:\n      - run: git checkout selected-source\n      - uses: ./.github/actions/verified-syft\n",
    );
    let run_checkout_tooling_action = selected_source_action_fixture_findings(
        "jobs:\n  build:\n    steps:\n      - run: git checkout selected-source\n      - uses: ./workflow-tooling/.github/actions/verified-syft\n",
    );
    let subdirectory_checkout_source_action = selected_source_action_fixture_findings(
        "jobs:\n  build:\n    steps:\n      - working-directory: crates/rdf\n        run: git checkout selected-source\n      - uses: ./.github/actions/verified-syft\n",
    );
    let tooling_checkout_source_action = selected_source_action_fixture_findings(
        "jobs:\n  build:\n    steps:\n      - working-directory: workflow-tooling\n        run: git checkout selected-source\n      - uses: ./.github/actions/verified-syft\n",
    );
    let traversal_checkout_source_action = selected_source_action_fixture_findings(
        "jobs:\n  build:\n    steps:\n      - working-directory: workflow-tooling/..\n        run: git checkout selected-source\n      - uses: ./.github/actions/verified-syft\n",
    );
    let tooling_subdirectory_checkout_action = selected_source_action_fixture_findings(
        "jobs:\n  build:\n    steps:\n      - working-directory: workflow-tooling/cache\n        run: git checkout selected-source\n      - uses: ./.github/actions/verified-syft\n",
    );
    let cross_invocation_git_decoy = selected_source_action_fixture_findings(
        "jobs:\n  build:\n    steps:\n      - run: echo checkout; git status\n      - uses: ./.github/actions/verified-syft\n",
    );
    let git_directory_traversal_action = selected_source_action_fixture_findings(
        "jobs:\n  build:\n    steps:\n      - run: git -C workflow-tooling/.. checkout selected-source\n      - uses: ./.github/actions/verified-syft\n",
    );
    let git_tooling_subdirectory_action = selected_source_action_fixture_findings(
        "jobs:\n  build:\n    steps:\n      - run: git -C workflow-tooling/cache checkout selected-source\n      - uses: ./.github/actions/verified-syft\n",
    );
    let variable_npm = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: npm install -g \"$PACKAGE\"\n",
    );
    let local_npm = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  archive=\"$RUNNER_TEMP/npm-1.2.3.tgz\"\n  integrity='sha512-012345678901234567890'\n  curl https://example.org/npm-1.2.3.tgz -o \"$archive\"\n  printf '%s' \"${integrity#sha512-}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n  npm install -g file:$archive\n",
    );
    let unbound_local_npm = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  archive=\"$RUNNER_TEMP/npm-1.2.3.tgz\"\n  integrity='sha512-012345678901234567890'\n  curl https://example.org/npm-1.2.3.tgz -o \"$archive\"\n  printf '%s' \"${integrity#sha512-}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$other\"\n  cmp \"$expected\" \"$actual\"\n  npm install -g file:$archive\n",
    );
    let late_local_npm = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  archive=\"$RUNNER_TEMP/npm-1.2.3.tgz\"\n  integrity='sha512-012345678901234567890'\n  curl https://example.org/npm-1.2.3.tgz -o \"$archive\"\n  npm install -g file:$archive\n  printf '%s' \"${integrity#sha512-}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n",
    );
    let overwritten_local_npm = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  archive=\"$RUNNER_TEMP/npm-1.2.3.tgz\"\n  curl https://example.org/npm-1.2.3.tgz -o \"$archive\"\n  echo \"$digest  $archive\" | sha256sum --strict --check -\n  cp \"$replacement\" \"$archive\"\n  npm install -g file:$archive\n",
    );
    let sudo_overwritten_local_npm = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  archive=\"$RUNNER_TEMP/npm-1.2.3.tgz\"\n  curl https://example.org/npm-1.2.3.tgz -o \"$archive\"\n  echo \"$digest  $archive\" | sha256sum --strict --check -\n  sudo cp \"$replacement\" \"$archive\"\n  npm install -g file:$archive\n",
    );
    let dd_overwritten_local_npm = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  archive=\"$RUNNER_TEMP/npm-1.2.3.tgz\"\n  curl https://example.org/npm-1.2.3.tgz -o \"$archive\"\n  echo \"$digest  $archive\" | sha256sum --strict --check -\n  dd if=\"$replacement\" of=\"$archive\"\n  npm install -g file:$archive\n",
    );
    let reverified_local_npm = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  digest=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n  archive=\"$RUNNER_TEMP/npm-1.2.3.tgz\"\n  curl https://example.org/npm-1.2.3.tgz -o \"$archive\"\n  echo \"$digest  $archive\" | sha256sum --strict --check -\n  sudo cp \"$replacement\" \"$archive\"\n  echo \"$digest  $archive\" | sha256sum --strict --check -\n  npm install -g file:$archive\n",
    );
    let install_overwritten_local_npm = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  archive=\"$RUNNER_TEMP/npm-1.2.3.tgz\"\n  curl https://example.org/npm-1.2.3.tgz -o \"$archive\"\n  echo \"$digest  $archive\" | sha256sum --strict --check -\n  install \"$replacement\" \"$archive\"\n  npm install -g file:$archive\n",
    );
    let harmless_cp_word_local_npm = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  digest=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n  archive=\"$RUNNER_TEMP/npm-1.2.3.tgz\"\n  curl https://example.org/npm-1.2.3.tgz -o \"$archive\"\n  echo cp \"$replacement\" \"$other_archive\"\n  echo \"$digest  $archive\" | sha256sum --strict --check -\n  npm install -g file:$archive\n",
    );
    let variable_npm_identity = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: npm install \"$PACKAGE@1.2.3\"\n",
    );
    let literal_npm_identity = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: npm install @example/package@1.2.3\n",
    );
    let spaced_variable_npm_identity = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: npm  install \"$PACKAGE@1.2.3\"\n",
    );
    let invalid_cargo = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install cargo-c\n",
    );
    let valid_cargo = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install cargo-c --version 0.10.23+cargo-0.97.1 --locked\n",
    );
    let moving_cargo_version = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install cargo-c --version latest --locked\n",
    );
    let wildcard_cargo_version = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install cargo-c --version '*' --locked\n",
    );
    let variable_cargo_version = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install cargo-c --version \"$VERSION\" --locked\n",
    );
    let variable_cargo_identity = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install \"$CRATE\" --version 1.2.3 --locked\n",
    );
    let literal_cargo_identity = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install cargo-example --version 1.2.3 --locked\n",
    );
    let spaced_variable_cargo_identity = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo  install \"$CRATE\" --version 1.2.3 --locked\n",
    );
    let local_cargo = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  digest=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n  archive=$RUNNER_TEMP/tool.crate\n  source=$RUNNER_TEMP/tool\n  curl https://example.org/tool.crate -o \"$archive\"\n  echo \"$digest  $archive\" | sha256sum --strict --check -\n  mkdir -p \"$source\"\n  tar -xzf \"$archive\" -C \"$source\"\n  cargo install --path \"$source\" --locked\n",
    );
    let late_local_cargo = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  archive=$RUNNER_TEMP/tool.crate\n  source=$RUNNER_TEMP/tool\n  curl https://example.org/tool.crate -o \"$archive\"\n  mkdir -p \"$source\"\n  tar -xzf \"$archive\" -C \"$source\"\n  echo \"$digest  $archive\" | sha256sum --strict --check -\n  cargo install --path \"$source\" --locked\n",
    );
    let invalid_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: python -m pip install publisher\n",
    );
    let valid_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: python -m pip install --require-hashes -r requirements.txt\n",
    );
    let empty_hash_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: python -m pip install --require-hashes publisher\n",
    );
    let variable_hash_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: python -m pip install --require-hashes -r \"$REQUIREMENTS\"\n",
    );
    let wildcard_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: python -m pip install 'publisher==*'\n",
    );
    let variable_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: python -m pip install \"publisher==$VERSION\"\n",
    );
    let exact_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: python -m pip install publisher==1.2.3\n",
    );
    let variable_pip_identity = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: python -m pip install \"$PACKAGE==1.2.3\"\n",
    );
    let spaced_variable_pip_identity = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: python -m pip  install \"$PACKAGE==1.2.3\"\n",
    );
    let local_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  digest=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n  uv_wheel=$RUNNER_TEMP/uv.whl\n  curl https://example.org/uv.whl -o \"$uv_wheel\"\n  echo \"$digest  $uv_wheel\" | sha256sum --strict --check -\n  python -m pip install \"$uv_wheel\"\n",
    );
    let unbound_local_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  uv_wheel=$RUNNER_TEMP/uv.whl\n  curl https://example.org/uv.whl -o \"$uv_wheel\"\n  echo \"$digest  $other\" | sha256sum --strict --check -\n  python -m pip install \"$uv_wheel\"\n",
    );
    let late_local_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  uv_wheel=$RUNNER_TEMP/uv.whl\n  curl https://example.org/uv.whl -o \"$uv_wheel\"\n  python -m pip install \"$uv_wheel\"\n  echo \"$digest  $uv_wheel\" | sha256sum --strict --check -\n",
    );
    let composite_moving = package_fixture_findings(
        ".github/actions/fixture/action.yml",
        "runs:\n  using: composite\n  steps:\n    - shell: bash\n      run: npm install -g npm@latest\n",
    );
    let moving_runtime = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        "steps:\n  - with:\n      node-version: 24\n",
    );
    let exact_runtime = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        "steps:\n  - with:\n      node-version: 24.22.3\n",
    );
    let flow_runtime = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        "jobs: {release: {steps: [{with: {node-version : 24}}]}}\n",
    );
    let exact_flow_runtime = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        "jobs: {release: {steps: [{with: {node-version : 24.22.3}}]}}\n",
    );
    let privileged_flow_runtime = privileged_runtime_fixture_findings(
        "jobs: {release: {permissions: {packages : write}, steps: [{with: {node-version : 24}}]}}\n",
    );
    let privileged_flow_runtime_valid = privileged_runtime_fixture_findings(
        "jobs: {release: {permissions: {packages : write}, steps: [{with: {node-version : 24.22.3}}]}}\n",
    );
    let inherited_secret_runtime = privileged_runtime_fixture_findings(
        "env: {TOKEN: '${{ secrets.RELEASE_TOKEN }}'}\njobs: {build: {steps: [{with: {node-version: 24}}]}}\n",
    );
    let inherited_secret_runtime_valid = privileged_runtime_fixture_findings(
        "env: {TOKEN: '${{ secrets.RELEASE_TOKEN }}'}\njobs: {build: {steps: [{with: {node-version: 24.22.3}}]}}\n",
    );
    let moving_container = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        "jobs: {release: {container: example.org/build:latest, services: {db: {image: example.org/db:1.0.0}}}}\n",
    );
    let pinned_container = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        &format!(
            "jobs:\n  release:\n    container: example.org/build@sha256:{DIGEST}\n    services:\n      db:\n        image: example.org/db@sha256:{DIGEST}\n"
        ),
    );
    let unvalidated_output = runtime_fixture_findings(
        ".github/workflows/release-cargo.yaml",
        "steps:\n  - with:\n      toolchain: ${{ needs.source.outputs.toolchain }}\n",
    );
    let moving_uv = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        &format!("steps:\n  - uses: astral-sh/setup-uv@{SHA} # v10.4.0\n"),
    );
    let exact_uv = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        &format!(
            "steps:\n  - uses: astral-sh/setup-uv@{SHA} # v10.4.0\n    with:\n      version: \"0.13.10\"\n      require-checksums: true\n"
        ),
    );
    let flow_uv = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        &format!(
            "steps: [{{uses : astral-sh/setup-uv@{SHA}, with: {{version : latest, require-checksums : true}}}}]\n"
        ),
    );
    let exact_flow_uv = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        &format!(
            "steps: [{{uses : astral-sh/setup-uv@{SHA}, with: {{version : 0.13.10, require-checksums : true}}}}]\n"
        ),
    );
    let local_runtime_action = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        "steps: [{uses : ./.github/actions/verified-uv-standalone, with: {target: x86_64-apple-darwin}}]\n",
    );
    let delegated_python = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        &format!(
            "steps: [{{uses : actions/setup-python@{SHA}, with: {{python-version : 3.13.17}}}}]\n"
        ),
    );
    let delegated_sbom = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        &format!("steps: [{{uses : anchore/sbom-action@{SHA}}}]\n"),
    );
    let local_syft = runtime_fixture_findings(
        ".github/workflows/release-fixture.yaml",
        "steps: [{uses : ./.github/actions/verified-syft}]\n",
    );
    let malformed_inventory = inventory_fixture_findings("broken\trow\n", &[]);
    let missing_digest_inventory = inventory_fixture_findings(
        &format!("tool\ttool-download\tworkflow.yaml\ttool-v1\tsha256\t{DIGEST}\n"),
        &[(
            "workflow.yaml",
            "# release-download: tool-download\ndownload tool-v1\n",
        )],
    );
    let valid_digest_inventory = inventory_fixture_findings(
        &format!("tool\ttool-download\tworkflow.yaml\ttool-v1\tsha256\t{DIGEST}\n"),
        &[(
            "workflow.yaml",
            &format!("# release-download: tool-download\ndownload tool-v1\nverify {DIGEST}\n"),
        )],
    );
    let weak_registry_inventory = inventory_fixture_findings(
        "crate\tcrate-download\tworkflow.yaml\tdownload\tregistry-attestation\tchecksum|index|attestation|source-digest\n",
        &[(
            "workflow.yaml",
            "# release-download: crate-download\ndownload\nindex\nattestation\n",
        )],
    );
    let valid_registry_inventory = inventory_fixture_findings(
        "crate\tcrate-download\tworkflow.yaml\tdownload\tregistry-attestation\tchecksum|index|attestation|source-digest\n",
        &[(
            "workflow.yaml",
            "# release-download: crate-download\ndownload\nchecksum\nindex\nattestation\nsource-digest\n",
        )],
    );
    let acquisition_inventory =
        format!("tool\ttool-download\tworkflow.yaml\ttool-v1\tsha256\t{DIGEST}\n");
    let uninventoryed_acquisition = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  curl https://example.org/other -o other\n"
        ),
    );
    let inventoried_acquisition = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n"
        ),
    );
    let reused_acquisition_key = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  # release-download: tool-download\n  curl https://example.org/other -o other\n"
        ),
    );
    let late_acquisition_proof = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  tar -xf tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n"
        ),
    );
    let spaced_late_acquisition_proof = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  tar  -xf tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n"
        ),
    );
    let unrelated_acquisition_proof = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # {DIGEST}\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  tar -xf tool\n"
        ),
    );
    let unrelated_acquisition_artifact = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  other' | sha256sum --strict --check -\n  tar -xf tool\n"
        ),
    );
    let comment_digest_proof = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  # echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -xf tool\n"
        ),
    );
    let echo_digest_decoy = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo \"sha256sum {DIGEST} tool\"\n  tar -xf tool\n"
        ),
    );
    let quoted_digest_decoy = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  printf '%s\\n' 'x | sha256sum --strict --check -  {DIGEST} tool'\n  tar -xf tool\n"
        ),
    );
    let non_enforcing_digest = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  sha256sum tool\n  echo '{DIGEST}'\n  tar -xf tool\n"
        ),
    );
    let comment_bound_digest = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '$bogus  other' | sha256sum --strict --check - # {DIGEST} tool\n  tar -xf tool\n"
        ),
    );
    let substring_artifact_digest = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool.untrusted' | sha256sum --strict --check -\n  tar -xf tool\n"
        ),
    );
    let overwritten_acquisition = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  cp replacement tool\n  tar -xf tool\n"
        ),
    );
    let reverified_acquisition = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  cp replacement tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -xf tool\n"
        ),
    );
    let prebound_alias_overwrite = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  artifact=tool\n  target=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  cp replacement \"$target\"\n  tar -xf \"$artifact\"\n"
        ),
    );
    let opaque_overwrite = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  artifact=tool\n  target=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  rewrite-artifact \"$target\"\n  tar -xf \"$artifact\"\n"
        ),
    );
    let opaque_second_download = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  artifact=tool\n  target=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  acquire-replacement \"$target\"\n  tar -xf \"$artifact\"\n"
        ),
    );
    let opaque_reverified_acquisition = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  artifact=tool\n  target=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  rewrite-artifact \"$target\"\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  tar -xf \"$artifact\"\n"
        ),
    );
    let tar_read_use = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -xf tool\n"
        ),
    );
    let tar_output_use = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -cf tool replacement\n"
        ),
    );
    let install_source_use = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  install tool installed-tool\n"
        ),
    );
    let install_destination_use = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  install replacement tool\n"
        ),
    );
    let second_use_without_reproof = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -tf tool\n  cp replacement tool\n  tar -xf tool\n"
        ),
    );
    let second_use_after_reproof = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -tf tool\n  cp replacement tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -xf tool\n"
        ),
    );
    let digest_unused_artifact = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  printf '{DIGEST}  other\\n' tool | sha256sum --strict --check -\n  tar -xf tool\n"
        ),
    );
    let exact_printf_digest = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  printf '%s  %s\\n' '{DIGEST}' tool | sha256sum --strict --check -\n  tar -xf tool\n"
        ),
    );
    let wrong_openssl_rhs = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  malicious=ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  approved={DIGEST} test \"$(openssl dgst -sha256 -r tool | awk '{{print $1}}')\" = \"$malicious\"\n  tar -xf tool\n"
        ),
    );
    let exact_openssl_rhs = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  expected={DIGEST}\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  test \"$(openssl dgst -sha256 -r tool | awk '{{print $1}}')\" = \"$expected\"\n  tar -xf tool\n"
        ),
    );
    let opaque_tail_after_use = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -tf tool\n  opaque-helper\n"
        ),
    );
    let opaque_tail_before_reproof = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -tf tool\n  opaque-helper\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -xf tool\n"
        ),
    );
    let safe_tail_after_use = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -tf tool\n  echo verified-tool-consumed\n"
        ),
    );
    let npm_read_role = canonical_artifact_use("npm install -g file:tool --ignore-scripts", "tool");
    let npm_write_role = canonical_artifact_use("npm install --prefix tool safe-package", "tool");
    let pip_read_role = canonical_artifact_use(
        "python -m pip install --no-cache-dir --only-binary :all: tool",
        "tool",
    );
    let pip_write_role = canonical_artifact_use("pip install --target tool safe-package", "tool");
    let cargo_read_role = canonical_artifact_use("cargo install --path tool --locked", "tool");
    let cargo_write_role = canonical_artifact_use("cargo package --target-dir tool", "tool");
    let swallowed_digest_failure = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check - || true\n  tar -xf tool\n"
        ),
    );
    let paired_selector_comment = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # artifact=tool-v1 digest={DIGEST}\n  artifact=other\n  # release-download: tool-download\n  curl https://example.org/$artifact -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n"
        ),
    );
    let sri_inventory = format!("tool\ttool-download\tworkflow.yaml\ttool-v1\tsha512-sri\t{SRI}\n");
    let comment_sri_completion = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  # cmp \"$expected\" \"$actual\"\n  npm install -g file:$archive\n"
        ),
    );
    let valid_sri_completion = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n  npm install -g file:$archive\n"
        ),
    );
    let overwritten_sri_assignment = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  integrity='sha512-maliciousdigestvalue000000000'\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n  npm install -g file:$archive\n"
        ),
    );
    let restored_sri_assignment = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  integrity='sha512-maliciousdigestvalue000000000'\n  integrity='{SRI}'\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n  npm install -g file:$archive\n"
        ),
    );
    let swallowed_sri_completion = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\" || true\n  npm install -g file:$archive\n"
        ),
    );
    let substring_artifact_sri = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive.untrusted\"\n  cmp \"$expected\" \"$actual\"\n  npm install -g file:$archive\n"
        ),
    );
    let overwritten_sri_completion = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n  cp replacement \"$archive\"\n  npm install -g file:$archive\n"
        ),
    );
    let attached_output_sri_completion = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n  printf replacement 1>\"$archive\"\n  npm install -g file:$archive\n"
        ),
    );
    let appended_sri_completion = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n  printf replacement >>\"$archive\"\n  npm install -g file:$archive\n"
        ),
    );
    let attached_separator_sri_completion = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n  echo safe;cp replacement \"$archive\"\n  npm install -g file:$archive\n"
        ),
    );
    let reverified_sri_completion = acquisition_fixture_findings(
        &sri_inventory,
        &format!(
            "run: |\n  archive=tool\n  integrity='{SRI}'\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n  cp replacement \"$archive\"\n  printf '%s' \"${{integrity#sha512-}}\" | base64 --decode > \"$expected\"\n  openssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\n  cmp \"$expected\" \"$actual\"\n  npm install -g file:$archive\n"
        ),
    );
    let lock_inventory =
        "tool\ttool-package\tworkflow.yaml\tcargo package --locked\tlockfile\tworkflow.yaml\n";
    let comment_lock_proof = acquisition_fixture_findings(
        lock_inventory,
        "run: |\n  # workflow.yaml\n  # release-download: tool-package\n  cargo package --locked\n",
    );
    let unrelated_lock_proof = acquisition_fixture_findings(
        lock_inventory,
        "run: |\n  test -f workflow.yaml\n  # release-download: tool-package\n  cargo package --locked\n",
    );
    let cargo_lock_inventory =
        "tool\ttool-package\tworkflow.yaml\tcargo package --locked\tlockfile\tCargo.lock\n";
    let valid_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --manifest-path Cargo.toml --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let implicit_manifest_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let unlinked_manifest_array_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  package_args=(\"--manifest-path\" \"Cargo.toml\")\n  package_args=()\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let overwritten_manifest_array_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  package_args=(\"--manifest-path\" \"Cargo.toml\")\n  package_args=()\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --locked \"${package_args[@]}\"\n",
        &[("Cargo.lock", "reviewed")],
    );
    let unexpanded_manifest_array_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  package_args=(\"--manifest-path\" \"Cargo.toml\")\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let bound_manifest_array_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  package_args=(\"--manifest-path\" \"Cargo.toml\")\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --locked \"${package_args[@]}\"\n",
        &[("Cargo.lock", "reviewed")],
    );
    let sourced_manifest_array_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  package_args=(\"--manifest-path\" \"Cargo.toml\")\n  source mutate.sh\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --locked \"${package_args[@]}\"\n",
        &[("Cargo.lock", "reviewed")],
    );
    let spaced_package_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo  package --manifest-path Cargo.toml --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let nested_cargo_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  cd \"${{ github.workspace }}\"\n  test -f nested/Cargo.lock\n  # release-download: tool-package\n  cargo package --manifest-path Cargo.toml --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let nested_manifest_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --locked --manifest-path nested/Cargo.toml\n",
        &[("Cargo.lock", "reviewed")],
    );
    let root_manifest_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --locked --manifest-path Cargo.toml\n",
        &[("Cargo.lock", "reviewed")],
    );
    let changed_directory_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cd nested && cargo package --manifest-path Cargo.toml --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let prior_changed_directory_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  pushd nested\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --manifest-path Cargo.toml --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let reset_after_pushd_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  pushd nested\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --manifest-path Cargo.toml --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let harmless_cd_word_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "run: |\n  echo cd nested\n  cd \"${{ github.workspace }}\"\n  test -f Cargo.lock\n  # release-download: tool-package\n  cargo package --manifest-path Cargo.toml --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let nested_working_directory_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "steps:\n  - working-directory: nested\n    run: |\n      cd \"${{ github.workspace }}\"\n      test -f Cargo.lock\n      # release-download: tool-package\n      cargo package --manifest-path Cargo.toml --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let root_working_directory_lock_proof = acquisition_fixture_findings_with_files(
        cargo_lock_inventory,
        "steps:\n  - working-directory: .\n    run: |\n      cd \"${{ github.workspace }}\"\n      test -f Cargo.lock\n      # release-download: tool-package\n      cargo package --manifest-path Cargo.toml --locked\n",
        &[("Cargo.lock", "reviewed")],
    );
    let bare_npm_inventory =
        "npm\tnpm-dependencies\tworkflow.yaml\tnpm ci\tlockfile\tpackage-lock.json\n";
    let bare_npm_ci = acquisition_fixture_findings_with_files(
        bare_npm_inventory,
        "run: |\n  test -f package-lock.json\n  # release-download: npm-dependencies\n  npm ci\n",
        &[("package-lock.json", "reviewed")],
    );
    let alternate_python_acquisition = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  python3 -c \"import urllib.request; urllib.request.urlopen('https://example.org/other')\"\n"
        ),
    );
    let powershell_acquisition = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  Invoke-WebRequest https://example.org/other -OutFile other\n"
        ),
    );
    let isolated_uv_build = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  uv build --project package\n"
        ),
    );
    let offline_uv_build = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -xf tool\n  uv build --offline --no-python-downloads --no-build-isolation --project package\n"
        ),
    );
    let image_inventory =
        "image\tpolicy-image\tworkflow.yaml\t$POLICY_IMAGE\tdigest-lock\timages.json\n";
    let image_lock =
        format!("{{\"include\":[{{\"image\":\"example.org/policy@sha256:{DIGEST}\"}}]}}");
    let unbound_policy_image = acquisition_fixture_findings_with_files(
        image_inventory,
        "run: |\n  test -f images.json\n  # release-download: policy-image\n  docker run $POLICY_IMAGE\n",
        &[("images.json", &image_lock)],
    );
    let bound_policy_image = acquisition_fixture_findings_with_files(
        image_inventory,
        "run: |\n  jq -e --arg image \"$POLICY_IMAGE\" '.include | any(.image == $image and (.image | test(\"@sha256:[a-f0-9]{64}$\")))' images.json\n  # release-download: policy-image\n  docker run $POLICY_IMAGE\n",
        &[("images.json", &image_lock)],
    );
    let decoy_policy_image = acquisition_fixture_findings_with_files(
        image_inventory,
        "run: |\n  jq -e --arg image \"$POLICY_IMAGE\" 'select(test(\"@sha256:[a-f0-9]{64}$\"))' images.json\n  # release-download: policy-image\n  docker run $POLICY_IMAGE\n",
        &[("images.json", &image_lock)],
    );
    let always_true_policy_image = acquisition_fixture_findings_with_files(
        image_inventory,
        "run: |\n  jq -e --arg image \"$POLICY_IMAGE\" 'true or (.include | any(.image == $image and (.image | test(\"@sha256:[a-f0-9]{64}$\"))))' images.json\n  # release-download: policy-image\n  docker run $POLICY_IMAGE\n",
        &[("images.json", &image_lock)],
    );
    let moving_image_lock = inventory_fixture_findings(
        image_inventory,
        &[
            (
                "workflow.yaml",
                "# release-download: policy-image\ndocker run $POLICY_IMAGE\n",
            ),
            (
                "images.json",
                "{\"include\":[{\"image\":\"example.org/policy:latest\"}]}",
            ),
        ],
    );
    let archive_lock_inventory = format!(
        "tool\ttool-download\tworkflow.yaml\ttool-v1\tsha256\t{DIGEST}\n\
         deps\ttool-dependencies\tworkflow.yaml\tcargo fetch --locked --manifest-path \"$source/Cargo.toml\"\tarchive-lock\t{DIGEST}|$archive|$source\n"
    );
    let bound_archive_lock = acquisition_fixture_findings(
        &archive_lock_inventory,
        &format!(
            "run: |\n  archive=tool.crate\n  source=tool-source\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  echo \"{DIGEST}  $archive\" | sha256sum --strict --check -\n  tar -xzf \"$archive\" -C \"$source\"\n  # release-download: tool-dependencies\n  cargo fetch --locked --manifest-path \"$source/Cargo.toml\"\n"
        ),
    );
    let unbound_archive_lock = acquisition_fixture_findings(
        &archive_lock_inventory,
        &format!(
            "run: |\n  archive=tool.crate\n  source=tool-source\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  echo \"{DIGEST}  $archive\" | sha256sum --strict --check -\n  tar -xzf \"$other\" -C \"$source\"\n  # release-download: tool-dependencies\n  cargo fetch --locked --manifest-path \"$source/Cargo.toml\"\n"
        ),
    );
    let source_lock_inventory = "deps\tselected-dependencies\tworkflow.yaml\tcargo fetch --locked --manifest-path \"$SOURCE/Cargo.toml\"\tsource-lock\tCargo.lock|$SOURCE\n";
    let bound_source_lock = acquisition_fixture_findings_with_files(
        source_lock_inventory,
        "run: |\n  test -f \"$SOURCE/Cargo.lock\"\n  # release-download: selected-dependencies\n  cargo fetch --locked --manifest-path \"$SOURCE/Cargo.toml\"\n",
        &[("Cargo.lock", "reviewed")],
    );
    let unbound_source_lock = acquisition_fixture_findings_with_files(
        source_lock_inventory,
        "run: |\n  test -f Cargo.lock\n  # release-download: selected-dependencies\n  cargo fetch --locked --manifest-path \"$SOURCE/Cargo.toml\"\n",
        &[("Cargo.lock", "reviewed")],
    );
    let unrelated_acquisition_selector = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/other -o other\n  echo '{DIGEST}  other' | sha256sum --strict --check -\n  echo tool-v1\n"
        ),
    );
    let privileged_arbitrary_workflow = conditional_acquisition_fixture_findings(
        ".github/workflows/audit.yaml",
        "jobs:\n  audit:\n    permissions: {contents: write}\n    steps:\n      - run: curl https://example.org/tool -o tool\n",
    );
    let unprivileged_arbitrary_workflow = conditional_acquisition_fixture_findings(
        ".github/workflows/audit.yaml",
        "jobs:\n  audit:\n    permissions: {contents: read}\n    steps:\n      - run: curl https://example.org/tool -o tool\n",
    );
    let comment_selector = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: |\n  # npm install package@latest\n  npm install package@1.2.3\n",
    );
    let typed_io = io_error(
        Path::new("fixture"),
        io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
    );
    let preserves_io_source = typed_io
        .source()
        .and_then(|source| source.downcast_ref::<io::Error>())
        .is_some_and(|source| source.kind() == io::ErrorKind::PermissionDenied);
    let sha_epoch = |body: &str| {
        acquisition_fixture_findings(
            &acquisition_inventory,
            &format!(
                "run: |\n  artifact=tool\n  target=tool\n  runtime=/verified\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  {}",
                body.replace('\n', "\n  ")
            ),
        )
    };
    let sri_epoch = |prefix: &str, body: &str| {
        acquisition_fixture_findings(
            &sri_inventory,
            &format!(
                "run: |\n  archive=tool\n  integrity='{SRI}'\n  {}  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  {}",
                prefix.replace('\n', "\n  "),
                body.replace('\n', "\n  ")
            ),
        )
    };
    let sha_unproved_epoch = |body: &str| {
        acquisition_fixture_findings(
            &acquisition_inventory,
            &format!(
                "run: |\n  artifact=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  {}",
                body.replace('\n', "\n  ")
            ),
        )
    };
    let review_seven_cases = [
        (
            "workflow security rejects command-capable artifact pipeline tails",
            !sha_epoch("tar -xOf \"$artifact\" payload | awk 'BEGIN { system(\"cp replacement tool\") }'").is_empty(),
        ),
        (
            "workflow security accepts an exact read-only artifact pipeline tail",
            sha_epoch("tar -xOf \"$artifact\" payload | head -n 1").is_empty(),
        ),
        (
            "workflow security rejects tar execution callback options",
            !sha_epoch("tar -xf \"$artifact\" --to-command='cp replacement tool'").is_empty(),
        ),
        (
            "workflow security accepts tar extraction without callback options",
            sha_epoch("tar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security rejects nested execution in a safe transition",
            !sha_epoch("echo $(cp replacement \"$target\")\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security accepts the adjacent literal safe transition",
            sha_epoch("echo verified\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security rejects compound version assignments",
            !sha_epoch("found=\"$(printf '%s' --version; cp replacement \"$target\")\"\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security accepts the exact version assignment pipeline",
            sha_epoch("found=\"$(wasm-opt --version | grep -oE '[0-9]+' | head -1)\"\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security rejects command-capable safe pipeline tails",
            !sha_epoch("printf '%s\\n' x | awk 'BEGIN { system(\"cp replacement tool\") }'\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security accepts an exact derived version pipeline",
            sha_epoch("\"$runtime/tool\" --version | grep -Fx v1\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security rejects SRI proof split across case arms",
            !sri_epoch("", "case \"$MODE\" in\ndecode)\nprintf '%s' \"${integrity#sha512-}\" | base64 --decode > \"$expected\"\n;;\nuse)\nopenssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\ncmp \"$expected\" \"$actual\"\ntar -xf \"$archive\"\n;;\nesac").is_empty(),
        ),
        (
            "workflow security accepts complete SRI proof in one case arm",
            sri_epoch("", "case \"$MODE\" in\nuse)\nprintf '%s' \"${integrity#sha512-}\" | base64 --decode > \"$expected\"\nopenssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\ncmp \"$expected\" \"$actual\"\ntar -xf \"$archive\"\n;;\n*) exit 1 ;;\nesac").is_empty(),
        ),
        (
            "workflow security rejects a digest assignment from another case arm",
            !sha_unproved_epoch("case \"$MODE\" in\napproved)\ndigest=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n;;\nuse)\necho \"$digest  $artifact\" | sha256sum --strict --check -\ntar -xf \"$artifact\"\n;;\nesac").is_empty(),
        ),
        (
            "workflow security accepts a literal digest proof inside one case arm",
            sha_unproved_epoch("case \"$MODE\" in\nuse)\necho '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  $artifact' | sha256sum --strict --check -\ntar -xf \"$artifact\"\n;;\n*) exit 1 ;;\nesac").is_empty(),
        ),
        (
            "workflow security rejects an SRI assignment before a sourced helper",
            !sri_epoch("  source mutate.sh\n", "printf '%s' \"${integrity#sha512-}\" | base64 --decode > \"$expected\"\nopenssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\ncmp \"$expected\" \"$actual\"\ntar -xf \"$archive\"").is_empty(),
        ),
        (
            "workflow security keeps sourced shell-state taint after later assignments",
            !sri_epoch("  source inspect.sh\n  integrity='sha512-012345678901234567890'\n", "printf '%s' \"${integrity#sha512-}\" | base64 --decode > \"$expected\"\nopenssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\ncmp \"$expected\" \"$actual\"\ntar -xf \"$archive\"").is_empty(),
        ),
    ];
    let mut cases = vec![
        (
            "workflow security rejects a mutable action reference",
            invalid_action.len() == 1,
        ),
        (
            "workflow security accepts the adjacent full action SHA with version comment",
            valid_action.is_empty(),
        ),
        (
            "workflow security rejects a pinned action without a readable version comment",
            uncommented_action.len() == 1,
        ),
        (
            "workflow security rejects a non-version action comment",
            unreadable_action.len() == 1,
        ),
        (
            "workflow security ignores an action-comment decoy",
            comment_decoy_action.len() == 1,
        ),
        (
            "workflow security finds a spaced mutable uses key",
            spaced_action.len() == 1,
        ),
        (
            "workflow security finds a flow-mapping mutable uses key",
            flow_action.len() == 1,
        ),
        (
            "workflow security accepts the adjacent pinned flow-mapping action",
            valid_flow_action.is_empty(),
        ),
        (
            "workflow security rejects a local action resolved from selected historical source",
            selected_source_action.len() == 1,
        ),
        (
            "workflow security accepts the adjacent workflow-revision tooling action",
            selected_source_tooling_action.is_empty(),
        ),
        (
            "workflow security rejects a root local action after an external default checkout",
            external_default_source_action.len() == 1,
        ),
        (
            "workflow security accepts a root local action after the source-safe default checkout",
            default_source_action.is_empty(),
        ),
        (
            "workflow security rejects a root local action after a run-step checkout",
            run_checkout_source_action.len() == 1,
        ),
        (
            "workflow security accepts workflow tooling after a run-step checkout",
            run_checkout_tooling_action.is_empty(),
        ),
        (
            "workflow security rejects a root local action after an in-repository subdirectory checkout",
            subdirectory_checkout_source_action.len() == 1,
        ),
        (
            "workflow security accepts a root local action after an isolated tooling checkout",
            tooling_checkout_source_action.is_empty(),
        ),
        (
            "workflow security rejects parent traversal from an isolated tooling checkout",
            traversal_checkout_source_action.len() == 1,
        ),
        (
            "workflow security accepts a lexically contained tooling subdirectory checkout",
            tooling_subdirectory_checkout_action.is_empty(),
        ),
        (
            "workflow security does not correlate Git with another invocation's checkout word",
            cross_invocation_git_decoy.is_empty(),
        ),
        (
            "workflow security rejects Git parent traversal from isolated tooling",
            git_directory_traversal_action.len() == 1,
        ),
        (
            "workflow security accepts Git mutation inside a contained tooling subdirectory",
            git_tooling_subdirectory_action.is_empty(),
        ),
        (
            "workflow security rejects an npm package selected through an arbitrary variable",
            variable_npm.len() == 1,
        ),
        (
            "workflow security accepts the adjacent verified local npm archive",
            local_npm.is_empty(),
        ),
        (
            "workflow security rejects npm proof for a different local archive",
            unbound_local_npm.len() == 1,
        ),
        (
            "workflow security rejects npm proof after local archive installation",
            late_local_npm.len() == 1,
        ),
        (
            "workflow security rejects a local npm archive replaced after verification",
            overwritten_local_npm.len() == 1,
        ),
        (
            "workflow security rejects a sudo-prefixed archive replacement after verification",
            sudo_overwritten_local_npm.len() == 1,
        ),
        (
            "workflow security rejects a dd archive replacement after verification",
            dd_overwritten_local_npm.len() == 1,
        ),
        (
            "workflow security accepts an archive reverified after its final replacement",
            reverified_local_npm.is_empty(),
        ),
        (
            "workflow security rejects an install-command archive replacement",
            install_overwritten_local_npm.len() == 1,
        ),
        (
            "workflow security accepts an echoed cp word for another path",
            harmless_cp_word_local_npm.is_empty(),
        ),
        (
            "workflow security rejects a variable npm package identity",
            variable_npm_identity.len() == 1,
        ),
        (
            "workflow security accepts the adjacent literal npm package identity",
            literal_npm_identity.is_empty(),
        ),
        (
            "workflow security rejects a spaced variable npm package identity",
            spaced_variable_npm_identity.len() == 1,
        ),
        (
            "workflow security rejects an unpinned Cargo install",
            invalid_cargo.len() == 1,
        ),
        (
            "workflow security accepts the adjacent exact locked Cargo install",
            valid_cargo.is_empty(),
        ),
        (
            "workflow security rejects a moving Cargo version value",
            moving_cargo_version.len() == 1,
        ),
        (
            "workflow security rejects a wildcard Cargo version value",
            wildcard_cargo_version.len() == 1,
        ),
        (
            "workflow security rejects a variable Cargo version value",
            variable_cargo_version.len() == 1,
        ),
        (
            "workflow security rejects a variable Cargo package identity",
            variable_cargo_identity.len() == 1,
        ),
        (
            "workflow security accepts the adjacent literal Cargo package identity",
            literal_cargo_identity.is_empty(),
        ),
        (
            "workflow security rejects a spaced variable Cargo package identity",
            spaced_variable_cargo_identity.len() == 1,
        ),
        (
            "workflow security accepts a digest-bound local Cargo archive",
            local_cargo.is_empty(),
        ),
        (
            "workflow security rejects local Cargo proof after archive extraction",
            late_local_cargo.len() == 1,
        ),
        (
            "workflow security rejects an unpinned pip install",
            invalid_pip.len() == 1,
        ),
        (
            "workflow security accepts the adjacent hash-locked pip install",
            valid_pip.is_empty(),
        ),
        (
            "workflow security rejects require-hashes without a requirements lock",
            empty_hash_pip.len() == 1,
        ),
        (
            "workflow security rejects require-hashes with a variable requirements path",
            variable_hash_pip.len() == 1,
        ),
        (
            "workflow security rejects a wildcard pip version",
            wildcard_pip.len() == 1,
        ),
        (
            "workflow security rejects a variable pip version",
            variable_pip.len() == 1,
        ),
        (
            "workflow security accepts the adjacent exact pip version",
            exact_pip.is_empty(),
        ),
        (
            "workflow security rejects a variable pip package identity",
            variable_pip_identity.len() == 1,
        ),
        (
            "workflow security rejects a spaced variable pip package identity",
            spaced_variable_pip_identity.len() == 1,
        ),
        (
            "workflow security accepts a digest-bound local pip wheel",
            local_pip.is_empty(),
        ),
        (
            "workflow security rejects pip proof for a different local wheel",
            unbound_local_pip.len() == 1,
        ),
        (
            "workflow security rejects pip proof after local wheel installation",
            late_local_pip.len() == 1,
        ),
        (
            "workflow security rejects a moving selector inside a composite action",
            composite_moving.len() == 1,
        ),
        (
            "workflow security rejects a moving runtime selector",
            moving_runtime.len() == 1,
        ),
        (
            "workflow security accepts the adjacent exact runtime selector",
            exact_runtime.is_empty(),
        ),
        (
            "workflow security rejects a moving runtime in a flow mapping",
            flow_runtime.len() == 1,
        ),
        (
            "workflow security accepts the adjacent exact runtime in a flow mapping",
            exact_flow_runtime.is_empty(),
        ),
        (
            "workflow security structurally identifies a privileged flow-mapping job",
            privileged_flow_runtime.len() == 1,
        ),
        (
            "workflow security accepts an exact runtime in a privileged flow-mapping job",
            privileged_flow_runtime_valid.is_empty(),
        ),
        (
            "workflow security applies inherited workflow secret privilege to every job",
            inherited_secret_runtime.len() == 1,
        ),
        (
            "workflow security accepts an exact runtime under inherited secret privilege",
            inherited_secret_runtime_valid.is_empty(),
        ),
        (
            "workflow security rejects moving container and service images",
            moving_container.len() == 2,
        ),
        (
            "workflow security accepts adjacent digest-pinned container and service images",
            pinned_container.is_empty(),
        ),
        (
            "workflow security rejects an output selector without its exact-value proof",
            unvalidated_output.len() == 1,
        ),
        (
            "workflow security rejects setup-uv without an exact checksum-verified version",
            moving_uv.len() == 1,
        ),
        (
            "workflow security rejects setup-uv runtime indirection even with exact inputs",
            exact_uv.len() == 1,
        ),
        (
            "workflow security rejects moving setup-uv input in a flow mapping",
            flow_uv.len() == 1,
        ),
        (
            "workflow security rejects exact setup-uv indirection in a flow mapping",
            exact_flow_uv.len() == 1,
        ),
        (
            "workflow security accepts the adjacent local digest-verified runtime action",
            local_runtime_action.is_empty(),
        ),
        (
            "workflow security rejects setup-python indirection in a flow mapping",
            delegated_python.len() == 1,
        ),
        (
            "workflow security rejects SBOM action runtime indirection",
            delegated_sbom.len() == 1,
        ),
        (
            "workflow security accepts the adjacent local verified Syft action",
            local_syft.is_empty(),
        ),
        (
            "workflow security rejects a malformed inventory row",
            malformed_inventory.len() == 2,
        ),
        (
            "workflow security rejects an inventory digest absent from its source",
            missing_digest_inventory.len() == 1,
        ),
        (
            "workflow security accepts the adjacent source-pinned inventory digest",
            valid_digest_inventory.is_empty(),
        ),
        (
            "workflow security rejects incomplete registry and attestation evidence",
            weak_registry_inventory.len() == 1,
        ),
        (
            "workflow security accepts complete registry and attestation evidence",
            valid_registry_inventory.is_empty(),
        ),
        (
            "workflow security rejects an uninventoryed code acquisition",
            !uninventoryed_acquisition.is_empty(),
        ),
        (
            "workflow security accepts the adjacent inventoried code acquisition",
            inventoried_acquisition.is_empty(),
        ),
        (
            "workflow security rejects reusing an acquisition key for another download",
            !reused_acquisition_key.is_empty(),
        ),
        (
            "workflow security rejects verification after archive execution",
            late_acquisition_proof.len() == 1,
        ),
        (
            "workflow security rejects verification after a spaced archive execution",
            spaced_late_acquisition_proof.len() == 1,
        ),
        (
            "workflow security rejects an unrelated digest comment",
            unrelated_acquisition_proof.len() == 1,
        ),
        (
            "workflow security rejects a digest proof for another artifact",
            unrelated_acquisition_artifact.len() == 1,
        ),
        (
            "workflow security rejects a commented digest proof",
            comment_digest_proof.len() == 1,
        ),
        (
            "workflow security rejects an echoed digest-proof decoy",
            echo_digest_decoy.len() == 1,
        ),
        (
            "workflow security rejects a quoted non-executed digest-proof decoy",
            quoted_digest_decoy.len() == 1,
        ),
        (
            "workflow security rejects a digest calculation that does not enforce comparison",
            non_enforcing_digest.len() == 1,
        ),
        (
            "workflow security rejects digest and artifact bindings supplied only by a comment",
            comment_bound_digest.len() == 1,
        ),
        (
            "workflow security rejects a checksum for an artifact with a longer name",
            substring_artifact_digest.len() == 1,
        ),
        (
            "workflow security rejects artifact use after a post-proof replacement",
            overwritten_acquisition.len() == 1,
        ),
        (
            "workflow security accepts artifact use after replacement and reverification",
            reverified_acquisition.is_empty(),
        ),
        (
            "workflow security rejects an overwrite through a pre-bound artifact alias",
            prebound_alias_overwrite.len() == 1,
        ),
        (
            "workflow security rejects an opaque command after artifact verification",
            opaque_overwrite.len() == 1,
        ),
        (
            "workflow security rejects an opaque second download after verification",
            opaque_second_download.len() == 1,
        ),
        (
            "workflow security rejects an opaque replacement despite later reverification",
            opaque_reverified_acquisition.len() == 1,
        ),
        (
            "workflow security accepts tar only when the artifact is its read-only input",
            tar_read_use.is_empty(),
        ),
        (
            "workflow security rejects tar when the artifact is its output archive",
            tar_output_use.len() == 1,
        ),
        (
            "workflow security accepts install only when the artifact is its source",
            install_source_use.is_empty(),
        ),
        (
            "workflow security rejects install when the artifact is its destination",
            install_destination_use.len() == 1,
        ),
        (
            "workflow security rejects a later artifact use without a current proof",
            second_use_without_reproof.len() == 1,
        ),
        (
            "workflow security accepts a later artifact use after final reverification",
            second_use_after_reproof.is_empty(),
        ),
        (
            "workflow security rejects an ignored artifact argument in a checksum record",
            digest_unused_artifact.len() == 1,
        ),
        (
            "workflow security accepts an exact printf checksum record",
            exact_printf_digest.is_empty(),
        ),
        (
            "workflow security rejects an OpenSSL comparison against another digest",
            wrong_openssl_rhs.len() == 1,
        ),
        (
            "workflow security accepts an OpenSSL comparison against the inventory digest",
            exact_openssl_rhs.is_empty(),
        ),
        (
            "workflow security rejects an opaque no-argument tail after consumption",
            opaque_tail_after_use.len() == 1,
        ),
        (
            "workflow security rejects an opaque tail despite later reverification",
            opaque_tail_before_reproof.len() == 1,
        ),
        (
            "workflow security accepts a known-safe tail after consumption",
            safe_tail_after_use.is_empty(),
        ),
        (
            "workflow security binds npm artifacts to package input rather than prefix output",
            npm_read_role && !npm_write_role,
        ),
        (
            "workflow security binds pip artifacts to package input rather than target output",
            pip_read_role && !pip_write_role,
        ),
        (
            "workflow security binds Cargo artifacts to path input rather than target output",
            cargo_read_role && !cargo_write_role,
        ),
        (
            "workflow security rejects a swallowed digest-comparison failure",
            swallowed_digest_failure.len() == 1,
        ),
        (
            "workflow security rejects a paired selector present only in a comment",
            paired_selector_comment.len() == 1,
        ),
        (
            "workflow security rejects commented SRI comparison completion",
            comment_sri_completion.len() == 1,
        ),
        (
            "workflow security accepts the adjacent executed SRI comparison",
            valid_sri_completion.is_empty(),
        ),
        (
            "workflow security rejects an overwritten SRI assignment reaching decode",
            overwritten_sri_assignment.len() == 1,
        ),
        (
            "workflow security accepts an exact SRI assignment restored before decode",
            restored_sri_assignment.is_empty(),
        ),
        (
            "workflow security rejects a swallowed SRI comparison failure",
            swallowed_sri_completion.len() == 1,
        ),
        (
            "workflow security rejects SRI hashing for an artifact with a longer name",
            substring_artifact_sri.len() == 1,
        ),
        (
            "workflow security rejects SRI-bound use after a post-proof replacement",
            overwritten_sri_completion.len() == 1,
        ),
        (
            "workflow security rejects SRI-bound use after an attached output replacement",
            attached_output_sri_completion.len() == 1,
        ),
        (
            "workflow security rejects SRI-bound use after an appended replacement",
            appended_sri_completion.len() == 1,
        ),
        (
            "workflow security rejects SRI-bound use after an attached separator replacement",
            attached_separator_sri_completion.len() == 1,
        ),
        (
            "workflow security accepts SRI-bound use after the final replacement is reverified",
            reverified_sri_completion.is_empty(),
        ),
        (
            "workflow security rejects a comment-only lockfile proof",
            comment_lock_proof.len() == 1,
        ),
        (
            "workflow security rejects Cargo packaging bound to an unrelated lockfile",
            unrelated_lock_proof.len() == 1,
        ),
        (
            "workflow security accepts Cargo packaging bound to the workspace lockfile",
            valid_lock_proof.is_empty(),
        ),
        (
            "workflow security rejects Cargo packaging without an explicit root manifest",
            implicit_manifest_lock_proof.len() == 1,
        ),
        (
            "workflow security rejects a root manifest array not linked to the Cargo invocation",
            unlinked_manifest_array_lock_proof.len() == 1,
        ),
        (
            "workflow security rejects an overwritten root manifest array",
            overwritten_manifest_array_lock_proof.len() == 1,
        ),
        (
            "workflow security rejects an unexpanded root manifest array",
            unexpanded_manifest_array_lock_proof.len() == 1,
        ),
        (
            "workflow security accepts the adjacent bound root manifest array",
            bound_manifest_array_lock_proof.is_empty(),
        ),
        (
            "workflow security rejects a sourced helper inside the Cargo array seal",
            sourced_manifest_array_lock_proof.len() == 1,
        ),
        (
            "workflow security structurally recognizes spaced Cargo packaging",
            spaced_package_lock_proof.is_empty(),
        ),
        (
            "workflow security rejects Cargo packaging bound to a different checkout lock",
            nested_cargo_lock_proof.len() == 1,
        ),
        (
            "workflow security rejects a root lock for a nested Cargo manifest",
            nested_manifest_lock_proof.len() == 1,
        ),
        (
            "workflow security accepts the adjacent explicit root Cargo manifest",
            root_manifest_lock_proof.is_empty(),
        ),
        (
            "workflow security rejects root-lock packaging after changing directories",
            !changed_directory_lock_proof.is_empty(),
        ),
        (
            "workflow security rejects root-lock packaging after pushd without a root reset",
            prior_changed_directory_lock_proof.len() == 1,
        ),
        (
            "workflow security accepts root-lock packaging after an explicit post-pushd root reset",
            reset_after_pushd_lock_proof.is_empty(),
        ),
        (
            "workflow security accepts an echoed cd word before root packaging",
            harmless_cd_word_lock_proof.is_empty(),
        ),
        (
            "workflow security accepts nested step packaging after an explicit root reset",
            nested_working_directory_lock_proof.is_empty(),
        ),
        (
            "workflow security accepts root-lock packaging from an explicit root step directory",
            root_working_directory_lock_proof.is_empty(),
        ),
        (
            "workflow security inventories a bare npm ci command",
            bare_npm_ci.is_empty(),
        ),
        (
            "workflow security rejects an uninventoryed Python URL acquisition",
            !alternate_python_acquisition.is_empty(),
        ),
        (
            "workflow security rejects a mixed-case PowerShell acquisition",
            !powershell_acquisition.is_empty(),
        ),
        (
            "workflow security rejects an isolated uv build acquisition",
            !isolated_uv_build.is_empty(),
        ),
        (
            "workflow security accepts an offline non-isolated uv build",
            offline_uv_build.is_empty(),
        ),
        (
            "workflow security rejects an executed image not bound to its digest lock",
            unbound_policy_image.len() == 1,
        ),
        (
            "workflow security accepts the adjacent digest-lock-bound image",
            bound_policy_image.is_empty(),
        ),
        (
            "workflow security rejects a digest regex that does not prove lock membership",
            decoy_policy_image.len() == 1,
        ),
        (
            "workflow security rejects an always-true digest-lock membership expression",
            always_true_policy_image.len() == 1,
        ),
        (
            "workflow security rejects a moving image in a digest lock",
            moving_image_lock.len() == 1,
        ),
        (
            "workflow security accepts dependencies from a digest-bound extracted lock",
            bound_archive_lock.is_empty(),
        ),
        (
            "workflow security rejects dependencies from an unbound extracted lock",
            !unbound_archive_lock.is_empty(),
        ),
        (
            "workflow security accepts dependencies from the selected source lock",
            bound_source_lock.is_empty(),
        ),
        (
            "workflow security rejects a lock from another source checkout",
            unbound_source_lock.len() == 1,
        ),
        (
            "workflow security rejects an unrelated selector elsewhere in the step",
            unrelated_acquisition_selector.len() == 1,
        ),
        (
            "workflow security inventories acquisitions in privileged arbitrary workflows",
            privileged_arbitrary_workflow.len() == 1,
        ),
        (
            "workflow security does not expand acquisition policy to an unprivileged arbitrary workflow",
            unprivileged_arbitrary_workflow.is_empty(),
        ),
        (
            "workflow security ignores full-line selector comments",
            comment_selector.is_empty(),
        ),
        (
            "workflow security preserves the typed I/O source at the command boundary",
            preserves_io_source,
        ),
    ];
    cases.extend(review_seven_cases);
    cases.extend(proof_grammar::self_test_cases());
    cases
}
