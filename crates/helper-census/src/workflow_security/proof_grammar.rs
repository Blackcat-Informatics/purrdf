// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shell control state admitted by the workflow proof language.

use super::{ParsedShell, shell_code, shell_program, shell_program_with_index, shell_word};
use purrdf_lex::json::Value;

pub(super) fn nested_shell_execution(command: &str) -> bool {
    shell_expansion_is_opaque(command, ExpansionScan::Executable)
}

fn opaque_parameter_expansion(command: &str) -> bool {
    shell_expansion_is_opaque(command, ExpansionScan::OpaqueParameter)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpansionScan {
    Executable,
    OpaqueParameter,
}

fn shell_expansion_is_opaque(command: &str, scan: ExpansionScan) -> bool {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        Unquoted,
        Single,
        Double,
    }

    let bytes = command.as_bytes();
    if bytes.windows(3).any(|window| window == b"${{") {
        // GitHub interpolates expressions before Bash sees any quotes. Shell quote
        // state therefore cannot make an inline expression inert.
        return true;
    }
    let mut quote = Quote::Unquoted;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' if quote != Quote::Single => index = index.saturating_add(2),
            b'\'' if quote != Quote::Double => {
                quote = if quote == Quote::Single {
                    Quote::Unquoted
                } else {
                    Quote::Single
                };
                index += 1;
            }
            b'"' if quote != Quote::Single => {
                quote = if quote == Quote::Double {
                    Quote::Unquoted
                } else {
                    Quote::Double
                };
                index += 1;
            }
            b'`' if scan == ExpansionScan::Executable && quote != Quote::Single => {
                return true;
            }
            b'<' | b'>'
                if scan == ExpansionScan::Executable
                    && quote != Quote::Single
                    && bytes.get(index + 1) == Some(&b'(') =>
            {
                return true;
            }
            b'$' if quote != Quote::Single => {
                let Some(next) = bytes.get(index + 1) else {
                    index += 1;
                    continue;
                };
                if scan == ExpansionScan::Executable && matches!(next, b'(' | b'[') {
                    return true;
                }
                if *next == b'{' {
                    let Some(end) = parameter_expansion_end(command, index + 2) else {
                        return true;
                    };
                    let body = &command[index + 2..end];
                    if !parameter_expansion_is_data(body) {
                        return true;
                    }
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    false
}

fn parameter_expansion_is_data(body: &str) -> bool {
    if body.starts_with('{') {
        // GitHub substitutes `${{ ... }}` before the runner parses the script.
        // Its value is shell source, not a Bash data expansion.
        return false;
    }
    !body.starts_with('!')
        && body.match_indices('@').all(|(index, _)| {
            body.as_bytes().get(index.wrapping_sub(1)) == Some(&b'[')
                && body.as_bytes().get(index + 1) == Some(&b']')
        })
        && parameter_context_is_data(body)
}

fn parameter_context_is_data(body: &str) -> bool {
    if body == "#" {
        return true;
    }
    let reference = body.strip_prefix('#').unwrap_or(body);
    let Some(name_end) = parameter_name_end(reference) else {
        return false;
    };
    let mut suffix = &reference[name_end..];
    if let Some(subscript) = suffix.strip_prefix('[') {
        let Some(close) = subscript.find(']') else {
            return false;
        };
        if !literal_parameter_subscript(&subscript[..close]) {
            return false;
        }
        suffix = &subscript[close + 1..];
    }
    if matches!(suffix.as_bytes(), [b'=', ..] | [b':', b'=', ..]) {
        return false;
    }
    let Some(arithmetic) = suffix.strip_prefix(':') else {
        return true;
    };
    if arithmetic.starts_with(['-', '=', '?', '+']) {
        return true;
    }
    let (offset, length) = arithmetic
        .split_once(':')
        .map_or((arithmetic, None), |(offset, length)| {
            (offset, Some(length))
        });
    literal_arithmetic_operand(offset) && length.is_none_or(literal_arithmetic_operand)
}

fn parameter_name_end(reference: &str) -> Option<usize> {
    let first = reference.chars().next()?;
    if matches!(first, '@' | '*' | '#' | '?' | '-' | '$' | '!' | '0'..='9') {
        return Some(first.len_utf8());
    }
    let end = reference
        .char_indices()
        .take_while(|(_, character)| character.is_ascii_alphanumeric() || *character == '_')
        .map(|(index, character)| index + character.len_utf8())
        .last()
        .unwrap_or(0);
    (end != 0).then_some(end)
}

fn literal_parameter_subscript(subscript: &str) -> bool {
    let subscript = subscript.trim();
    if matches!(subscript, "@" | "*") {
        return true;
    }
    literal_arithmetic_operand(subscript)
}

fn literal_arithmetic_operand(operand: &str) -> bool {
    let operand = operand.trim();
    let digits = operand
        .strip_prefix('-')
        .or_else(|| operand.strip_prefix('+'))
        .unwrap_or(operand);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn parameter_expansion_end(command: &str, start: usize) -> Option<usize> {
    if command.as_bytes().get(start) == Some(&b'{') {
        return command[start + 1..]
            .find("}}")
            .map(|offset| start + 1 + offset);
    }
    command[start..].find('}').map(|offset| start + offset)
}

#[derive(Clone, Copy)]
pub(super) struct DigestProofState {
    pub(super) verified: bool,
    pub(super) fail_stop: bool,
    pub(super) environment_sealed: bool,
    pub(super) interpreter_hooks: InterpreterHooks,
}

#[derive(Clone, Copy)]
// These independent facts are intersected when mutually exclusive shell paths rejoin.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct SriProofState {
    pub(super) decoded: bool,
    pub(super) hashed: bool,
    pub(super) verified: bool,
    pub(super) integrity_approved: bool,
    pub(super) fail_stop: bool,
    pub(super) environment_sealed: bool,
    pub(super) interpreter_hooks: InterpreterHooks,
}

pub(super) fn merge_sri_states(states: &[SriProofState]) -> SriProofState {
    SriProofState {
        decoded: states.iter().all(|branch| branch.decoded),
        hashed: states.iter().all(|branch| branch.hashed),
        verified: states.iter().all(|branch| branch.verified),
        integrity_approved: states.iter().all(|branch| branch.integrity_approved),
        fail_stop: states.iter().all(|branch| branch.fail_stop),
        environment_sealed: states.iter().all(|branch| branch.environment_sealed),
        interpreter_hooks: InterpreterHooks {
            node: states.iter().all(|branch| branch.interpreter_hooks.node),
            python: states.iter().all(|branch| branch.interpreter_hooks.python),
            rust: states.iter().all(|branch| branch.interpreter_hooks.rust),
        },
    }
}

#[derive(Clone)]
pub(super) struct RunStep<'a> {
    pub(super) script: &'a str,
    pub(super) shell: Option<&'a str>,
    shell_known: bool,
    environment_known: bool,
    environment: Vec<EnvironmentBinding<'a>>,
}

pub(super) fn run_steps(document: &Value) -> Vec<RunStep<'_>> {
    if super::object_value(document, "run").is_some() {
        return direct_step(document);
    }
    if let Some(jobs) = super::object_value(document, "jobs") {
        return workflow_steps(document, jobs);
    }
    if let Some(runs) = super::object_value(document, "runs")
        && let Some(steps) = super::object_value(runs, "steps")
    {
        return composite_steps(steps);
    }
    opaque_run_steps(document)
}

#[derive(Clone, Copy)]
struct EnvironmentBinding<'a> {
    name: &'a str,
    value: &'a Value,
}

#[derive(Clone)]
struct StepContext<'a> {
    shell: ShellContext<'a>,
    environment_known: bool,
    environment: Vec<EnvironmentBinding<'a>>,
}

#[derive(Clone, Copy)]
enum ShellContext<'a> {
    Missing,
    DefaultFailStop,
    Template(&'a str),
    Unknown,
}

impl StepContext<'_> {
    fn default_runner() -> Self {
        Self {
            shell: ShellContext::DefaultFailStop,
            environment_known: true,
            environment: Vec::new(),
        }
    }

    fn unresolved_runner() -> Self {
        Self {
            shell: ShellContext::Missing,
            environment_known: true,
            environment: Vec::new(),
        }
    }
}

fn direct_step(document: &Value) -> Vec<RunStep<'_>> {
    let mut context = StepContext::default_runner();
    apply_step_shell(document, &mut context);
    apply_environment(document, &mut context);
    step_from_value(document, context).into_iter().collect()
}

fn workflow_steps<'a>(document: &'a Value, jobs: &'a Value) -> Vec<RunStep<'a>> {
    let Some(jobs) = jobs.as_object() else {
        return opaque_run_steps(document);
    };
    let mut workflow = StepContext::unresolved_runner();
    apply_default_shell(document, &mut workflow);
    apply_environment(document, &mut workflow);
    let mut steps = Vec::new();
    for (_, job) in jobs.iter() {
        let Some(job_object) = job.as_object() else {
            steps.extend(opaque_run_steps(job));
            continue;
        };
        let mut job_context = workflow.clone();
        apply_default_shell(job, &mut job_context);
        apply_environment(job, &mut job_context);
        let Some(job_steps) = job_object
            .iter()
            .find_map(|(name, value)| (name.as_str() == "steps").then_some(value))
        else {
            continue;
        };
        let Some(job_steps) = job_steps.as_array() else {
            steps.extend(opaque_run_steps(job_steps));
            continue;
        };
        for step in job_steps {
            let mut context = job_context.clone();
            apply_step_shell(step, &mut context);
            apply_runner_default(job, &mut context);
            apply_environment(step, &mut context);
            if let Some(step) = step_from_value(step, context) {
                steps.push(step);
            }
        }
    }
    steps
}

fn composite_steps(steps: &Value) -> Vec<RunStep<'_>> {
    let Some(steps) = steps.as_array() else {
        return opaque_run_steps(steps);
    };
    let mut found = Vec::new();
    for step in steps {
        let mut context = StepContext::unresolved_runner();
        apply_step_shell(step, &mut context);
        apply_environment(step, &mut context);
        if let Some(step) = step_from_value(step, context) {
            found.push(step);
        }
    }
    found
}

fn step_from_value<'a>(value: &'a Value, context: StepContext<'a>) -> Option<RunStep<'a>> {
    let script = super::object_value(value, "run")?.as_str()?;
    let (shell, shell_known) = match context.shell {
        ShellContext::DefaultFailStop => (None, true),
        ShellContext::Template(shell) => (Some(shell), true),
        ShellContext::Missing | ShellContext::Unknown => (None, false),
    };
    Some(RunStep {
        script,
        shell,
        shell_known,
        environment_known: context.environment_known,
        environment: context.environment,
    })
}

fn apply_default_shell<'a>(value: &'a Value, context: &mut StepContext<'a>) {
    if matches!(context.shell, ShellContext::Unknown) {
        return;
    }
    let Some(defaults) = super::object_value(value, "defaults") else {
        return;
    };
    let Some(run) = super::object_value(defaults, "run") else {
        if defaults.as_object().is_none() {
            context.shell = ShellContext::Unknown;
        }
        return;
    };
    let Some(shell) = super::object_value(run, "shell") else {
        if run.as_object().is_none() {
            context.shell = ShellContext::Unknown;
        }
        return;
    };
    if let Some(shell) = shell.as_str() {
        context.shell = ShellContext::Template(shell);
    } else {
        context.shell = ShellContext::Unknown;
    }
}

fn apply_step_shell<'a>(value: &'a Value, context: &mut StepContext<'a>) {
    if matches!(context.shell, ShellContext::Unknown) {
        return;
    }
    let Some(shell) = super::object_value(value, "shell") else {
        if value.as_object().is_none() {
            context.shell = ShellContext::Unknown;
        }
        return;
    };
    if let Some(shell) = shell.as_str() {
        context.shell = ShellContext::Template(shell);
    } else {
        context.shell = ShellContext::Unknown;
    }
}

fn apply_runner_default(value: &Value, context: &mut StepContext<'_>) {
    if !matches!(context.shell, ShellContext::Missing) {
        return;
    }
    context.shell =
        if super::object_value(value, "runs-on").is_some_and(runner_default_is_fail_stop) {
            ShellContext::DefaultFailStop
        } else {
            ShellContext::Unknown
        };
}

fn runner_default_is_fail_stop(runner: &Value) -> bool {
    runner.as_str().is_some_and(github_hosted_unix_runner)
        || runner.as_array().is_some_and(|labels| {
            matches!(labels.as_slice(), [label] if label.as_str().is_some_and(github_hosted_unix_runner))
        })
}

fn github_hosted_unix_runner(runner: &str) -> bool {
    matches!(
        runner,
        "ubuntu-slim"
            | "ubuntu-latest"
            | "ubuntu-22.04"
            | "ubuntu-22.04-arm"
            | "ubuntu-24.04"
            | "ubuntu-24.04-arm"
            | "ubuntu-26.04"
            | "ubuntu-26.04-arm"
            | "macos-latest"
            | "macos-15"
            | "macos-15-intel"
            | "macos-26"
            | "macos-26-intel"
            | "xcode-27"
    )
}

fn apply_environment<'a>(value: &'a Value, context: &mut StepContext<'a>) {
    let Some(environment) = super::object_value(value, "env") else {
        context.environment_known &= value.as_object().is_some();
        return;
    };
    let Some(environment) = environment.as_object() else {
        context.environment_known = false;
        return;
    };
    for (name, value) in environment.iter() {
        let name = name.as_str();
        context.environment_known &= shell_identifier(name);
        if value.as_object().is_some() || value.as_array().is_some() {
            context.environment_known = false;
        }
        if let Some(binding) = context
            .environment
            .iter_mut()
            .find(|binding| binding.name == name)
        {
            binding.value = value;
        } else {
            context.environment.push(EnvironmentBinding { name, value });
        }
    }
}

fn opaque_run_steps(document: &Value) -> Vec<RunStep<'_>> {
    let mut steps = Vec::new();
    let mut pending = vec![document];
    while let Some(value) = pending.pop() {
        if let Some(object) = value.as_object() {
            let members: Vec<_> = object.iter().collect();
            if let Some(script) = members.iter().find_map(|(name, value)| {
                (name.as_str() == "run").then(|| value.as_str()).flatten()
            }) {
                steps.push(RunStep {
                    script,
                    shell: None,
                    shell_known: false,
                    environment_known: false,
                    environment: Vec::new(),
                });
            }
            pending.extend(members.into_iter().rev().map(|(_, child)| child));
        } else if let Some(items) = value.as_array() {
            pending.extend(items.iter().rev());
        }
    }
    steps
}

#[derive(Clone, Copy)]
pub(super) struct ProofEnvironment {
    pub(super) fail_stop: bool,
    pub(super) sealed: bool,
    pub(super) interpreter_hooks: InterpreterHooks,
}

#[derive(Clone, Copy)]
pub(super) struct InterpreterHooks {
    pub(super) node: bool,
    pub(super) python: bool,
    pub(super) rust: bool,
}

impl InterpreterHooks {
    pub(super) const fn sealed() -> Self {
        Self {
            node: true,
            python: true,
            rust: true,
        }
    }
}

pub(super) fn proof_environment_at(
    step: &RunStep<'_>,
    commands: &[(usize, String)],
    acquisition: usize,
) -> ProofEnvironment {
    let mut environment = ProofEnvironment {
        fail_stop: step.shell_known && shell_template_is_fail_stop(step.shell),
        sealed: step.shell_known
            && step.environment_known
            && step
                .environment
                .iter()
                .all(environment_binding_preserves_proof),
        interpreter_hooks: InterpreterHooks {
            node: step.environment_known
                && step.environment.iter().all(|binding| {
                    binding.value.as_str() == Some("") || !node_environment_hook(binding.name)
                }),
            python: step.environment_known
                && step.environment.iter().all(|binding| {
                    binding.value.as_str() == Some("") || !python_environment_hook(binding.name)
                }),
            rust: step.environment_known
                && step.environment.iter().all(|binding| {
                    binding.value.as_str() == Some("") || !rust_environment_hook(binding.name)
                }),
        },
    };
    for (_, command) in &commands[..acquisition] {
        let code = shell_code(command);
        if let Some(enabled) = errexit_transition(code) {
            environment.fail_stop = enabled;
            continue;
        }
        if persistent_shell_state_change(code) {
            environment.sealed = false;
        }
        update_interpreter_hooks(code, &mut environment.interpreter_hooks);
    }
    environment
}

fn shell_template_is_fail_stop(shell: Option<&str>) -> bool {
    let Some(template) = shell.map(str::trim) else {
        return true;
    };
    if template == "bash" {
        return true;
    }
    if nested_shell_execution(template) {
        return false;
    }
    let parsed = ParsedShell::new(template);
    if !parsed.separators.is_empty() || parsed.invocations.len() != 1 {
        return false;
    }
    let invocation = &parsed.invocations[0];
    shell_program_with_index(invocation).is_some_and(|(program, index)| {
        program == "bash" && bash_template_enables_errexit(&invocation[index + 1..])
    })
}

fn bash_template_enables_errexit(arguments: &[String]) -> bool {
    let Some(script) = arguments
        .iter()
        .position(|token| shell_word(token) == "{0}")
    else {
        return false;
    };
    if script + 1 != arguments.len() {
        return false;
    }
    let mut enabled = false;
    let mut options = arguments[..script].iter();
    while let Some(token) = options.next() {
        let option = shell_word(token);
        match option {
            "--noprofile" | "--norc" => {}
            "--errexit" => enabled = true,
            "-o" => {
                let Some(name) = options.next().map(|name| shell_word(name)) else {
                    return false;
                };
                if name == "errexit" {
                    enabled = true;
                } else if name != "pipefail" {
                    return false;
                }
            }
            _ => {
                let Some(flags) = option.strip_prefix('-') else {
                    return false;
                };
                if flags.is_empty()
                    || flags.starts_with('-')
                    || flags.contains('c')
                    || !flags.chars().all(valid_short_shell_option)
                {
                    return false;
                }
                enabled |= flags.contains('e');
                if flags.ends_with('o') {
                    let Some(name) = options.next().map(|name| shell_word(name)) else {
                        return false;
                    };
                    if name == "errexit" {
                        enabled = true;
                    } else if name != "pipefail" {
                        return false;
                    }
                } else if flags.contains('o') {
                    return false;
                }
            }
        }
    }
    enabled
}

fn valid_short_shell_option(option: char) -> bool {
    matches!(
        option,
        'a' | 'b'
            | 'e'
            | 'f'
            | 'h'
            | 'k'
            | 'm'
            | 'n'
            | 'o'
            | 'p'
            | 't'
            | 'u'
            | 'v'
            | 'x'
            | 'B'
            | 'C'
            | 'E'
            | 'H'
            | 'P'
            | 'T'
    )
}

pub(super) fn errexit_transition(command: &str) -> Option<bool> {
    let parsed = ParsedShell::new(command);
    if !parsed.separators.is_empty() || parsed.invocations.len() != 1 {
        return None;
    }
    let invocation = &parsed.invocations[0];
    let (program, index) = shell_program_with_index(invocation)?;
    if program != "set" {
        return None;
    }
    let mut setting = None;
    let mut arguments = invocation[index + 1..].iter();
    while let Some(token) = arguments.next() {
        let option = shell_word(token);
        if option == "--" {
            break;
        }
        match option {
            "--errexit" => setting = Some(true),
            "-o" | "+o" => {
                let name = arguments.next().map(|name| shell_word(name))?;
                if name == "errexit" {
                    setting = Some(option == "-o");
                } else if name != "pipefail" {
                    return None;
                }
            }
            _ => {
                let (enabled, flags) = if let Some(flags) = option.strip_prefix('-') {
                    (true, flags)
                } else {
                    (false, option.strip_prefix('+')?)
                };
                if flags.is_empty() || !flags.chars().all(valid_short_shell_option) {
                    return None;
                }
                if flags.contains('e') {
                    setting = Some(enabled);
                }
                if flags.ends_with('o') {
                    let name = arguments.next().map(|name| shell_word(name))?;
                    if name == "errexit" {
                        setting = Some(enabled);
                    } else if name != "pipefail" {
                        return None;
                    }
                } else if flags.contains('o') {
                    return None;
                }
            }
        }
    }
    setting
}

pub(super) fn persistent_shell_state_change(command: &str) -> bool {
    if opaque_parameter_expansion(command) {
        return true;
    }
    let trimmed = command.trim();
    if shell_function_definition(trimmed) {
        return true;
    }
    let parsed = ParsedShell::new(command);
    parsed
        .invocations
        .iter()
        .zip(&parsed.runtime_expansions)
        .any(|(invocation, runtime_expansions)| {
            if invocation.is_empty() {
                return false;
            }
            if invocation
                .iter()
                .all(|token| shell_word(token).contains('='))
            {
                return invocation.iter().any(|token| assignment_taints(token));
            }
            shell_program_with_index(invocation).is_some_and(|(mut program, mut index)| {
                if invocation[..index]
                    .iter()
                    .any(|token| assignment_taints(token))
                {
                    return true;
                }
                if program == "builtin" {
                    let Some(next) = invocation.get(index + 1) else {
                        return false;
                    };
                    program = shell_word(next);
                    index += 1;
                }
                match program {
                    "." | "source" | "eval" | "trap" | "alias" | "unalias" | "enable" | "hash"
                    | "set" | "shopt" | "exec" | "getopts" | "let" | "local" | "mapfile"
                    | "readarray" => true,
                    "printf" => printf_assigns_variable(
                        &invocation[index + 1..],
                        &runtime_expansions[index + 1..],
                    ),
                    "read" => read_targets(&invocation[index + 1..])
                        .is_none_or(|targets| targets.into_iter().any(proof_environment_hook)),
                    "unset" => invocation[index + 1..].iter().any(|token| {
                        let target = shell_word(token);
                        target == "-f"
                            || proof_environment_hook(target)
                            || indirect_variable_target(target)
                    }),
                    "export" | "readonly" | "declare" | "typeset" => {
                        declaration_has_nameref(
                            &invocation[index + 1..],
                            &runtime_expansions[index + 1..],
                        ) || invocation[index + 1..].iter().any(|token| {
                            shell_word(token) == "-f"
                                || assignment_taints(token)
                                || proof_environment_hook(shell_word(token))
                        })
                    }
                    _ => false,
                }
            })
        })
}

fn printf_assigns_variable(arguments: &[String], runtime_expansions: &[bool]) -> bool {
    let mut arguments = arguments.iter().zip(runtime_expansions);
    while let Some((argument, runtime_expansion)) = arguments.next() {
        let argument = shell_word(argument);
        if *runtime_expansion && argument.starts_with(['-', '$', '`']) {
            return true;
        }
        match argument {
            "--" => return false,
            "-v" => return arguments.next().is_some(),
            option if option.starts_with("-v") => return true,
            option if option.starts_with('-') => {}
            _ => return false,
        }
    }
    false
}

fn declaration_has_nameref(arguments: &[String], runtime_expansions: &[bool]) -> bool {
    for (option, runtime_expansion) in arguments.iter().zip(runtime_expansions) {
        let option = shell_word(option);
        if option == "--" {
            return false;
        }
        if *runtime_expansion && option.starts_with(['-', '+', '$', '`']) {
            return true;
        }
        if !option.starts_with(['-', '+']) {
            return false;
        }
        if option
            .trim_start_matches(['-', '+'])
            .chars()
            .any(|flag| flag == 'n')
        {
            return true;
        }
    }
    false
}

fn read_targets(arguments: &[String]) -> Option<Vec<&str>> {
    let mut targets = Vec::new();
    let mut options = true;
    for argument in arguments.iter().map(|argument| shell_word(argument)) {
        if argument.starts_with(['<', '>']) {
            break;
        }
        if options && argument == "--" {
            options = false;
            continue;
        }
        if options && argument == "-r" {
            continue;
        }
        if options && argument.starts_with('-') {
            return None;
        }
        options = false;
        if !shell_identifier(argument) {
            return None;
        }
        targets.push(argument);
    }
    if targets.is_empty() {
        targets.push("REPLY");
    }
    Some(targets)
}

fn indirect_variable_target(target: &str) -> bool {
    !target.starts_with('-')
        && !shell_identifier(target)
        && target
            .chars()
            .next()
            .is_some_and(|character| character == '_' || character.is_ascii_alphabetic())
}

fn shell_function_definition(command: &str) -> bool {
    if command.starts_with("function ") {
        return true;
    }
    let Some((head, _)) = command.split_once('{') else {
        return false;
    };
    let Some(name) = head.trim().strip_suffix("()") else {
        return false;
    };
    let name = name.trim();
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|character| character == '_' || character.is_ascii_alphabetic())
        && name
            .chars()
            .all(|character| character == '_' || character.is_ascii_alphanumeric())
}

fn assignment_taints(token: &str) -> bool {
    let token = shell_word(token);
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    if shell_identifier(name) {
        return shell_environment_hook(name) || loader_environment_hook(name);
    }
    name.chars()
        .next()
        .is_some_and(|character| character == '_' || character.is_ascii_alphabetic())
}

fn environment_binding_preserves_proof(binding: &EnvironmentBinding<'_>) -> bool {
    binding.value.as_str() == Some("")
        || (!shell_environment_hook(binding.name) && !loader_environment_hook(binding.name))
}

fn proof_environment_hook(name: &str) -> bool {
    shell_environment_hook(name) || loader_environment_hook(name)
}

pub(super) fn artifact_use_environment_is_data(hooks: InterpreterHooks, command: &str) -> bool {
    let parsed = ParsedShell::new(command);
    let Some(invocation) = parsed.invocations.first() else {
        return false;
    };
    match shell_program(invocation) {
        Some("node" | "npm") => hooks.node,
        Some("python" | "python3" | "pip") => hooks.python,
        Some("cargo") => hooks.rust,
        _ => true,
    }
}

pub(super) fn update_interpreter_hooks(command: &str, hooks: &mut InterpreterHooks) {
    let parsed = ParsedShell::new(command);
    for invocation in &parsed.invocations {
        let Some((program, index)) = shell_program_with_index(invocation) else {
            for token in invocation {
                mark_interpreter_hook(token, hooks);
            }
            continue;
        };
        for token in &invocation[..index] {
            mark_interpreter_hook(token, hooks);
        }
        if matches!(program, "export" | "readonly" | "declare" | "typeset") {
            for token in &invocation[index + 1..] {
                mark_interpreter_hook(token, hooks);
            }
        } else if program == "read"
            && let Some(targets) = read_targets(&invocation[index + 1..])
        {
            for target in targets {
                mark_interpreter_hook(target, hooks);
            }
        }
    }
}

fn mark_interpreter_hook(token: &str, hooks: &mut InterpreterHooks) {
    let token = shell_word(token);
    let name = token.split_once('=').map_or(token, |(name, _)| name);
    if !shell_identifier(name) {
        return;
    }
    hooks.node &= !node_environment_hook(name);
    hooks.python &= !python_environment_hook(name);
    hooks.rust &= !rust_environment_hook(name);
}

fn shell_environment_hook(name: &str) -> bool {
    matches!(
        name,
        "ENV"
            | "PATH"
            | "BASH_ENV"
            | "SHELLOPTS"
            | "BASHOPTS"
            | "BASH_CMDS"
            | "IFS"
            | "CDPATH"
            | "GLOBIGNORE"
    ) || name.starts_with("BASH_FUNC_")
}

fn loader_environment_hook(name: &str) -> bool {
    matches!(name, "LD_PRELOAD" | "LD_LIBRARY_PATH" | "LD_AUDIT") || name.starts_with("DYLD_")
}

fn node_environment_hook(name: &str) -> bool {
    matches!(name, "NODE_OPTIONS" | "NODE_PATH")
        || name
            .get(..11)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("NPM_CONFIG_"))
}

fn python_environment_hook(name: &str) -> bool {
    matches!(
        name,
        "PYTHONPATH"
            | "PYTHONHOME"
            | "PYTHONSTARTUP"
            | "PYTHONINSPECT"
            | "PYTHONUSERBASE"
            | "PYTHONBREAKPOINT"
            | "PYTHONWARNINGS"
            | "PIP_CONFIG_FILE"
    ) || name.starts_with("PIP_")
}

fn rust_environment_hook(name: &str) -> bool {
    matches!(
        name,
        "RUSTC"
            | "RUSTDOC"
            | "RUSTFLAGS"
            | "RUSTDOCFLAGS"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "CARGO_HOME"
            | "CARGO_ENCODED_RUSTFLAGS"
    ) || (name.starts_with("CARGO_TARGET_")
        && ["_LINKER", "_RUNNER", "_RUSTFLAGS"]
            .iter()
            .any(|suffix| name.ends_with(suffix)))
        || matches!(
            name,
            "CARGO_BUILD_RUSTC"
                | "CARGO_BUILD_RUSTDOC"
                | "CARGO_BUILD_RUSTC_WRAPPER"
                | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
                | "CARGO_BUILD_RUSTFLAGS"
                | "CARGO_BUILD_RUSTDOCFLAGS"
        )
}

fn shell_identifier(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|character| character == '_' || character.is_ascii_alphabetic())
        && name
            .chars()
            .all(|character| character == '_' || character.is_ascii_alphanumeric())
}

pub(super) struct CasePaths<T: Copy> {
    entry: T,
    branches: Vec<T>,
    active: bool,
    has_default: bool,
}

impl<T: Copy> CasePaths<T> {
    pub(super) fn new(entry: T) -> Self {
        Self {
            entry,
            branches: Vec::new(),
            active: false,
            has_default: false,
        }
    }

    pub(super) const fn expects_branch(&self) -> bool {
        !self.active
    }

    pub(super) fn begin_branch(&mut self, _current: T, command: &str) -> T {
        debug_assert!(!self.active, "a case arm must end before its next label");
        self.has_default |= command.trim_start().starts_with("*)");
        self.active = !canonical_case_failure_branch(command);
        self.entry
    }

    pub(super) fn close_branch(&mut self, current: T) {
        if self.active {
            self.branches.push(current);
            self.active = false;
        }
    }

    pub(super) fn finish(mut self, current: T, merge: impl FnOnce(&[T]) -> T) -> T {
        if self.active {
            self.branches.push(current);
        }
        if !self.has_default {
            self.branches.push(self.entry);
        }
        if self.branches.is_empty() {
            self.entry
        } else {
            merge(&self.branches)
        }
    }
}

pub(super) fn case_start(command: &str) -> bool {
    if nested_shell_execution(command) {
        return false;
    }
    let parsed = ParsedShell::new(command.trim());
    parsed.separators.is_empty()
        && matches!(parsed.invocations.as_slice(), [invocation] if {
            invocation.len() == 3
                && shell_word(&invocation[0]) == "case"
                && shell_word(&invocation[2]) == "in"
        })
}

pub(super) fn case_branch(command: &str) -> bool {
    if nested_shell_execution(command) {
        return false;
    }
    let command = command.trim();
    (!command.contains(char::is_whitespace) && command.ends_with(')'))
        || canonical_case_failure_branch(command)
}

fn canonical_case_failure_branch(command: &str) -> bool {
    let Some(body) = command.strip_prefix("*) ") else {
        return false;
    };
    let mut commands = body
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty());
    let Some(first) = commands.next() else {
        return false;
    };
    (first == "exit 1" && commands.next().is_none())
        || ((first.starts_with("echo ") || first.starts_with("printf "))
            && commands.next() == Some("exit 1")
            && commands.next().is_none())
}

pub(super) fn case_end(command: &str) -> bool {
    command.trim() == "esac"
}

pub(super) fn self_test_cases() -> Vec<(&'static str, bool)> {
    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SRI: &str = "sha512-012345678901234567890";
    let sha_inventory = format!("tool\ttool-download\tworkflow.yaml\ttool-v1\tsha256\t{DIGEST}\n");
    let sri_inventory = format!("tool\ttool-download\tworkflow.yaml\ttool-v1\tsha512-sri\t{SRI}\n");
    let sha = |shell: &str, prefix: &str, body: &str| {
        super::self_tests::acquisition_fixture_findings(
            &sha_inventory,
            &format!(
                "{shell}run: |\n  {prefix}artifact=tool\n  target=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  {}",
                body.replace('\n', "\n  ")
            ),
        )
    };
    let sri = |prefix: &str, body: &str| {
        super::self_tests::acquisition_fixture_findings(
            &sri_inventory,
            &format!(
                "run: |\n  archive=tool\n  integrity='{SRI}'\n  {prefix}# release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  {}",
                body.replace('\n', "\n  ")
            ),
        )
    };
    let prefixed_verifier = |assignment: &str| {
        super::self_tests::acquisition_fixture_findings(
            &sha_inventory,
            &format!(
                "run: |\n  artifact=tool\n  target=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  echo '{DIGEST}  $artifact' | {assignment} sha256sum --strict --check -\n  tar -xf \"$artifact\"",
            ),
        )
    };
    let use_tar = "tar -xf \"$artifact\"";
    let sri_proof = "printf '%s' \"${integrity#sha512-}\" | base64 --decode > \"$expected\"\nopenssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\ncmp \"$expected\" \"$actual\"\ntar -xf \"$archive\"";
    let inherited_shell = super::self_tests::acquisition_fixture_findings(
        &sha_inventory,
        &format!(
            "name: inherited shell\non: workflow_dispatch\npermissions:\n  id-token: write\ndefaults:\n  run:\n    shell: bash {{0}}\njobs:\n  release:\n    runs-on: ubuntu-latest\n    steps:\n      - run: |\n          artifact=tool\n          # release-download: tool-download\n          curl https://example.org/tool-v1 -o \"$artifact\"\n          echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n          tar -xf \"$artifact\"",
        ),
    );
    let inherited_environment = super::self_tests::acquisition_fixture_findings(
        &sha_inventory,
        &format!(
            "name: inherited environment\non: workflow_dispatch\npermissions:\n  id-token: write\njobs:\n  release:\n    runs-on: ubuntu-latest\n    steps:\n      - env:\n          BASH_ENV: mutate.sh\n        run: |\n          artifact=tool\n          # release-download: tool-download\n          curl https://example.org/tool-v1 -o \"$artifact\"\n          echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n          tar -xf \"$artifact\"",
        ),
    );
    let sealed_inheritance = super::self_tests::acquisition_fixture_findings(
        &sha_inventory,
        &format!(
            "name: sealed inheritance\non: workflow_dispatch\npermissions:\n  id-token: write\ndefaults:\n  run:\n    shell: bash {{0}}\nenv:\n  SAFE_WORKFLOW_DATA: release\njobs:\n  release:\n    runs-on: ubuntu-latest\n    env:\n      SAFE_JOB_DATA: package\n    steps:\n      - shell: bash\n        env:\n          SAFE_STEP_DATA: artifact\n        run: |\n          artifact=tool\n          # release-download: tool-download\n          curl https://example.org/tool-v1 -o \"$artifact\"\n          echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n          tar -xf \"$artifact\"",
        ),
    );
    let ambiguous_inheritance = super::self_tests::acquisition_fixture_findings(
        &sha_inventory,
        &format!(
            "name: ambiguous inheritance\non: workflow_dispatch\npermissions:\n  id-token: write\ndefaults: inherited\njobs:\n  release:\n    runs-on: ubuntu-latest\n    steps:\n      - run: |\n          artifact=tool\n          # release-download: tool-download\n          curl https://example.org/tool-v1 -o \"$artifact\"\n          echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n          tar -xf \"$artifact\"",
        ),
    );
    let runner_default = |runner: &str, shell: &str| {
        super::self_tests::acquisition_fixture_findings(
            &sha_inventory,
            &format!(
                "name: runner default\non: workflow_dispatch\npermissions:\n  id-token: write\njobs:\n  release:\n    runs-on: {runner}\n    steps:\n      - {shell}run: |\n          artifact=tool\n          # release-download: tool-download\n          curl https://example.org/tool-v1 -o \"$artifact\"\n          echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n          tar -xf \"$artifact\"",
            ),
        )
    };
    let windows_default = runner_default("windows-latest", "");
    let unknown_default = runner_default("${{ matrix.runner }}", "");
    let custom_default = runner_default("ubuntu-untrusted", "");
    let windows_bash = runner_default("windows-latest", "shell: bash\n        ");
    let exact_unix_array = runner_default("[ubuntu-latest]", "");
    let exact_versioned_unix_array = runner_default("[ubuntu-24.04]", "");
    let ambiguous_runner_array = runner_default("[ubuntu-latest, self-hosted]", "");
    let expression = "${{ inputs.payload }}";
    let expression_acquisition = super::self_tests::acquisition_fixture_findings(
        &sha_inventory,
        &format!(
            "run: |\n  artifact=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\" '{expression}'\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  tar -xf \"$artifact\"",
        ),
    );
    let nested_acquisition = super::self_tests::acquisition_fixture_findings(
        &sha_inventory,
        &format!(
            "run: |\n  artifact=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\" \"$(cp replacement \"$artifact\")\"\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  tar -xf \"$artifact\"",
        ),
    );
    let stateful_acquisition = super::self_tests::acquisition_fixture_findings(
        &sha_inventory,
        &format!(
            "run: |\n  artifact=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"; export BASH_ENV=mutate.sh\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  tar -xf \"$artifact\"",
        ),
    );
    let expression_environment = super::self_tests::acquisition_fixture_findings(
        &sha_inventory,
        &format!(
            "name: expression environment\non:\n  workflow_dispatch:\n    inputs:\n      payload:\n        required: true\n        type: string\npermissions:\n  id-token: write\njobs:\n  release:\n    runs-on: ubuntu-latest\n    steps:\n      - env:\n          PAYLOAD: {expression}\n        run: |\n          artifact=tool\n          # release-download: tool-download\n          curl https://example.org/tool-v1 -o \"$artifact\"\n          echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n          printf '%s' \"$PAYLOAD\"\n          tar -xf \"$artifact\"",
        ),
    );
    let output_variable_hook = super::self_tests::acquisition_fixture_findings(
        &sha_inventory,
        &format!(
            "name: output variable hook\non: workflow_dispatch\npermissions:\n  id-token: write\njobs:\n  release:\n    runs-on: ubuntu-latest\n    steps:\n      - env:\n          NODE_OPTIONS: \"\"\n        run: |\n          artifact=tool\n          # release-download: tool-download\n          curl https://example.org/tool-v1 -o \"$artifact\"\n          echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n          printf -v NODE_OPTIONS '%s' '--require=./mutate.js'\n          node \"$artifact\"",
        ),
    );
    let nameref_hook = super::self_tests::acquisition_fixture_findings(
        &sha_inventory,
        &format!(
            "name: nameref hook\non: workflow_dispatch\npermissions:\n  id-token: write\njobs:\n  release:\n    runs-on: ubuntu-latest\n    steps:\n      - env:\n          NODE_OPTIONS: \"\"\n        run: |\n          artifact=tool\n          declare -n hook=NODE_OPTIONS\n          # release-download: tool-download\n          curl https://example.org/tool-v1 -o \"$artifact\"\n          echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n          hook=--require=./mutate.js\n          node \"$artifact\"",
        ),
    );
    vec![
        (
            "workflow security rejects runner-dependent default shells outside known Unix hosts",
            !windows_default.is_empty()
                && !unknown_default.is_empty()
                && !custom_default.is_empty(),
        ),
        (
            "workflow security accepts explicit Bash on a Windows runner",
            windows_bash.is_empty(),
        ),
        (
            "workflow security accepts the exact hosted Unix runner array default",
            exact_unix_array.is_empty() && exact_versioned_unix_array.is_empty(),
        ),
        (
            "workflow security rejects an ambiguous runner label array default",
            !ambiguous_runner_array.is_empty(),
        ),
        (
            "workflow security rejects inline GitHub expression shell source",
            !sha("", "", &format!("printf '%s' \"{expression}\"\ntar -xf \"$artifact\""))
                .is_empty()
                && !sha(
                    "",
                    "",
                    &format!("printf '%s' '{expression}'\ntar -xf \"$artifact\""),
                )
                .is_empty(),
        ),
        (
            "workflow security rejects GitHub expression shell source on acquisition",
            !expression_acquisition.is_empty(),
        ),
        (
            "workflow security rejects nested execution on acquisition",
            !nested_acquisition.is_empty(),
        ),
        (
            "workflow security rejects persistent shell-state mutation on acquisition",
            !stateful_acquisition.is_empty(),
        ),
        (
            "workflow security accepts GitHub expression data through the environment",
            expression_environment.is_empty(),
        ),
        (
            "workflow security rejects output-variable interpreter hook mutation",
            !output_variable_hook.is_empty(),
        ),
        (
            "workflow security rejects nameref mutation aliases",
            !nameref_hook.is_empty(),
        ),
        (
            "workflow security rejects indirect arithmetic array evaluation",
            !sha(
                "",
                "payload='x[$(cp replacement \"$artifact\")]'\n  values=(literal)\n  ",
                "printf '%s' \"${values[$payload]}\"\ntar -xf \"$artifact\"",
            )
            .is_empty(),
        ),
        (
            "workflow security rejects indirect substring arithmetic evaluation",
            !sha(
                "",
                "payload='x[$(cp replacement \"$artifact\")]'\n  value=literal\n  ",
                "printf '%s' \"${value:$payload}\"\ntar -xf \"$artifact\"",
            )
            .is_empty(),
        ),
        (
            "workflow security accepts literal substring arithmetic operands",
            sha(
                "",
                "value=literal\n  ",
                "printf '%s' \"${value:0:1}\"\ntar -xf \"$artifact\"",
            )
            .is_empty(),
        ),
        (
            "workflow security rejects parameter assignment to an interpreter hook",
            !sha(
                "",
                "",
                "printf '%s' \"${NODE_OPTIONS:=--require=./mutate.js}\"\nnode \"$artifact\"",
            )
            .is_empty(),
        ),
        (
            "workflow security rejects parameter assignment in a case selector",
            !sha(
                "",
                "",
                "case \"${NODE_OPTIONS:=--require=./mutate.js}\" in\n--require=*)\nnode \"$artifact\"\n;;\n*) exit 1 ;;\nesac",
            )
            .is_empty(),
        ),
        (
            "workflow security accepts a nonassigning parameter default",
            sha(
                "",
                "",
                concat!(
                    "printf '%s' \"$",
                    "{SAFE_DATA:-literal}\"\ntar -xf \"$artifact\""
                ),
            )
            .is_empty(),
        ),
        (
            "workflow security rejects an expanded printf option",
            !sha(
                "",
                "output_option=-v\n  ",
                "printf \"$output_option\" NODE_OPTIONS '%s' '--require=./mutate.js'\nnode \"$artifact\"",
            )
            .is_empty(),
        ),
        (
            "workflow security rejects an expanded nameref option",
            !sha(
                "",
                "nameref_option=-n\n  declare \"$nameref_option\" hook=NODE_OPTIONS\n  ",
                "hook=--require=./mutate.js\nnode \"$artifact\"",
            )
            .is_empty(),
        ),
        (
            "workflow security accepts plain printf data",
            sha("", "", "printf '%s' literal\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security accepts a single-quoted literal-dollar printf format",
            sha("", "", "printf '$literal'\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security accepts an ANSI-C-quoted literal-dollar printf format",
            sha("", "", "printf $'$literal'\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security rejects ANSI-C encodings of a printf variable option",
            !sha(
                "",
                "",
                "printf $'\\x2dv' NODE_OPTIONS '%s' '--require=./mutate.js'\nnode \"$artifact\"",
            )
            .is_empty()
                && !sha(
                    "",
                    "",
                    "printf $'\\055v' NODE_OPTIONS '%s' '--require=./mutate.js'\nnode \"$artifact\"",
                )
                .is_empty()
                && !sha(
                    "",
                    "",
                    "printf $'\\u002dv' NODE_OPTIONS '%s' '--require=./mutate.js'\nnode \"$artifact\"",
                )
                .is_empty()
                && !sha(
                    "",
                    "",
                    "printf $'\\U0000002dv' NODE_OPTIONS '%s' '--require=./mutate.js'\nnode \"$artifact\"",
                )
                .is_empty(),
        ),
        (
            "workflow security accepts an unrecognized ANSI-C escape literally",
            sha(
                "",
                "",
                "printf $'\\-v' NODE_OPTIONS '%s' '--require=./mutate.js'\ntar -xf \"$artifact\"",
            )
            .is_empty(),
        ),
        (
            "workflow security accepts an unrecognized double-quoted escape literally",
            sha(
                "",
                "",
                r#"printf "\-v" NODE_OPTIONS '%s' '--require=./mutate.js'
tar -xf "$artifact""#,
            )
            .is_empty(),
        ),
        (
            "workflow security accepts recognized literal double-quoted escapes",
            sha(
                "",
                "",
                r#"printf "\\-v" NODE_OPTIONS '%s' '--require=./mutate.js'
printf "\$option"
tar -xf "$artifact""#,
            )
            .is_empty(),
        ),
        (
            "workflow security rejects actual and line-continued printf variable options",
            !sha(
                "",
                "",
                "printf \"-v\" NODE_OPTIONS '%s' '--require=./mutate.js'\nnode \"$artifact\"",
            )
            .is_empty()
                && !sha(
                    "",
                    "",
                    r#"printf "\
-v" NODE_OPTIONS '%s' '--require=./mutate.js'
node "$artifact""#,
                )
                .is_empty()
                && !sha(
                    "",
                    "",
                    r#"printf -\
v NODE_OPTIONS '%s' '--require=./mutate.js'
node "$artifact""#,
                )
                .is_empty(),
        ),
        (
            "workflow security accepts safe unquoted and double-quoted line continuations",
            sha(
                "",
                "",
                r#"printf safe-\
value
printf "safe-\
value"
tar -xf "$artifact""#,
            )
            .is_empty(),
        ),
        (
            "workflow security admits isolated ZIP extraction of the verified archive",
            sha("", "", "python3 -I -m zipfile -e \"$artifact\" \"$runtime\"").is_empty()
                && !sha("", "other=replacement\n  ", "python3 -I -m zipfile -e \"$other\" \"$runtime\"")
                    .is_empty()
                && !sha("", "", "python3 -I -m zipfile -e '$artifact' \"$runtime\"").is_empty()
                && !sha("", "", "python3 -I -m zipfile -e $artifact \"$runtime\"").is_empty(),
        ),
        (
            "workflow security accepts multiline single, double, and ANSI-C quoted data",
            sha(
                "",
                "",
                r#"printf 'safe
value'
printf "safe
value"
printf $'safe
value'
tar -xf "$artifact""#,
            )
            .is_empty(),
        ),
        (
            "workflow security accepts literal-prefixed printf data expansion",
            sha(
                "",
                "data=literal\n  ",
                "printf \"value:$data\"\ntar -xf \"$artifact\"",
            )
            .is_empty(),
        ),
        (
            "workflow security accepts a literal array subscript",
            sha(
                "",
                "values=(literal)\n  ",
                "printf '%s' \"${values[0]}\"\ntar -xf \"$artifact\"",
            )
            .is_empty(),
        ),
        (
            "workflow security rejects an inherited non-failing shell",
            !inherited_shell.is_empty(),
        ),
        (
            "workflow security rejects an inherited interpreter environment hook",
            !inherited_environment.is_empty(),
        ),
        (
            "workflow security rejects a compound shell-state transition",
            !sha("", "set +e; true\n  ", use_tar).is_empty(),
        ),
        (
            "workflow security rejects a special command-table assignment",
            !sha("", "BASH_CMDS[sha256sum]=/bin/true\n  ", use_tar).is_empty(),
        ),
        (
            "workflow security rejects an interpreter preload before artifact use",
            !sha("", "", "export NODE_OPTIONS=--require=mutate.js\nnode \"$artifact\"").is_empty(),
        ),
        (
            "workflow security rejects prompt re-expansion in an allowlisted command",
            !sha("", "payload='$(cp replacement \"$artifact\")'\n  ", "printf '%s' \"${payload@P}\"\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security rejects prompt re-expansion in a case pattern",
            !sha("", "payload='$(cp replacement \"$artifact\")'\n  ", "case \"$MODE\" in\n${payload@P})\ntar -xf \"$artifact\"\n;;\n*) exit 1 ;;\nesac").is_empty(),
        ),
        (
            "workflow security accepts explicit shell override and literal inherited data",
            sealed_inheritance.is_empty(),
        ),
        (
            "workflow security rejects ambiguous inherited execution context",
            !ambiguous_inheritance.is_empty(),
        ),
        (
            "workflow security rejects a proof under a non-failing Bash template",
            !sha("shell: bash {0}\n", "", use_tar).is_empty(),
        ),
        (
            "workflow security rejects errexit after the custom script operand",
            !sha("shell: bash {0} -e\n", "", use_tar).is_empty(),
        ),
        (
            "workflow security rejects a proof after errexit is disabled",
            !sha("", "set +e\n  ", use_tar).is_empty(),
        ),
        (
            "workflow security rejects positional text that resembles an errexit option",
            !sha("shell: bash {0}\n", "set -- -e\n  ", use_tar).is_empty(),
        ),
        (
            "workflow security rejects verifier identity tainted by a sourced helper",
            !sri("source shadow.sh\n  integrity='sha512-012345678901234567890'\n  ", sri_proof).is_empty(),
        ),
        (
            "workflow security rejects a persistent DEBUG trap before proof",
            !sha("", "trap 'cp replacement \"$target\"' DEBUG\n  ", use_tar).is_empty(),
        ),
        (
            "workflow security rejects an interpreter hook between proof and use",
            !sha("", "", "export BASH_ENV=mutate.sh\nbash \"$artifact\"").is_empty(),
        ),
        (
            "workflow security rejects execution in a case selector",
            !sha("", "", "case \"$(cp replacement \"$target\")\" in\n*)\ntar -xf \"$artifact\"\n;;\nesac").is_empty(),
        ),
        (
            "workflow security rejects an executable command shaped like a case label",
            !sha("", "", "case \"$MODE\" in\nrun)\n$(cp${IFS}replacement${IFS}$target)\ntar -xf \"$artifact\"\n;;\n*) exit 1 ;;\nesac").is_empty(),
        ),
        (
            "workflow security accepts the default fail-fast runner shell",
            sha("", "", use_tar).is_empty(),
        ),
        (
            "workflow security accepts the production Bash fail-fast shorthand",
            sha("shell: bash\n", "", use_tar).is_empty(),
        ),
        (
            "workflow security accepts explicit strict mode in a custom Bash template",
            sha("shell: bash {0}\n", "set -euo pipefail\n  ", use_tar).is_empty(),
        ),
        (
            "workflow security accepts sealed case grammar and harmless exported data",
            sha("", "set -euo pipefail\n  ", "export SAFE_FLAG=1\ncase \"$MODE\" in\nrun)\ntar -xf \"$artifact\"\n;;\n*) exit 1 ;;\nesac").is_empty(),
        ),
        (
            "workflow security rejects protected environment on a verifier command",
            !prefixed_verifier("PATH=attacker").is_empty(),
        ),
        (
            "workflow security accepts harmless environment on a verifier command",
            prefixed_verifier("SAFE_FLAG=1").is_empty(),
        ),
    ]
}
