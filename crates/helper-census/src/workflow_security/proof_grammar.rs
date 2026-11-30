// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shell control state admitted by the workflow proof language.

use super::{
    ParsedShell, assignment, nested_shell_execution, shell_code, shell_program_with_index,
    shell_word,
};
use purrdf_lex::json::Value;

#[derive(Clone, Copy)]
pub(super) struct DigestProofState {
    pub(super) verified: bool,
    pub(super) fail_stop: bool,
    pub(super) environment_sealed: bool,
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
}

pub(super) fn merge_sri_states(states: &[SriProofState]) -> SriProofState {
    SriProofState {
        decoded: states.iter().all(|branch| branch.decoded),
        hashed: states.iter().all(|branch| branch.hashed),
        verified: states.iter().all(|branch| branch.verified),
        integrity_approved: states.iter().all(|branch| branch.integrity_approved),
        fail_stop: states.iter().all(|branch| branch.fail_stop),
        environment_sealed: states.iter().all(|branch| branch.environment_sealed),
    }
}

#[derive(Clone, Copy)]
pub(super) struct RunStep<'a> {
    pub(super) script: &'a str,
    pub(super) shell: Option<&'a str>,
}

pub(super) fn run_steps(document: &Value) -> Vec<RunStep<'_>> {
    let mut steps = Vec::new();
    let mut pending = vec![document];
    while let Some(value) = pending.pop() {
        if let Some(object) = value.as_object() {
            let members: Vec<_> = object.iter().collect();
            if let Some(script) = members.iter().find_map(|(name, value)| {
                (name.as_str() == "run").then(|| value.as_str()).flatten()
            }) {
                let shell = members.iter().find_map(|(name, value)| {
                    (name.as_str() == "shell").then(|| value.as_str()).flatten()
                });
                steps.push(RunStep { script, shell });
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
}

pub(super) fn proof_environment_at(
    shell: Option<&str>,
    commands: &[(usize, String)],
    acquisition: usize,
) -> ProofEnvironment {
    let mut environment = ProofEnvironment {
        fail_stop: shell_template_is_fail_stop(shell),
        sealed: true,
    };
    for (_, command) in &commands[..acquisition] {
        let code = shell_code(command);
        if let Some(enabled) = errexit_transition(code) {
            environment.fail_stop = enabled;
        }
        if persistent_shell_state_change(code) {
            environment.sealed = false;
        }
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
    let trimmed = command.trim();
    if shell_function_definition(trimmed) {
        return true;
    }
    let parsed = ParsedShell::new(command);
    parsed.invocations.iter().any(|invocation| {
        if invocation.is_empty() {
            return false;
        }
        if invocation.iter().all(|token| assignment(token).is_some()) {
            return invocation.iter().any(|token| {
                assignment(token).is_some_and(|(name, _)| protected_shell_variable(name))
            });
        }
        shell_program_with_index(invocation).is_some_and(|(mut program, mut index)| {
            if invocation[..index].iter().any(|token| {
                assignment(token).is_some_and(|(name, _)| protected_shell_variable(name))
            }) {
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
                "." | "source" | "eval" | "trap" | "alias" | "unalias" | "enable" | "hash" => true,
                "unset" => invocation[index + 1..].iter().any(|token| {
                    shell_word(token) == "-f" || protected_shell_variable(shell_word(token))
                }),
                "export" | "readonly" | "declare" | "typeset" => {
                    invocation[index + 1..].iter().any(|token| {
                        shell_word(token) == "-f"
                            || assignment(token)
                                .is_some_and(|(name, _)| protected_shell_variable(name))
                    })
                }
                _ => false,
            }
        })
    })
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

fn protected_shell_variable(name: &str) -> bool {
    matches!(
        name,
        "BASH_ENV" | "ENV" | "PATH" | "SHELLOPTS" | "BASHOPTS" | "IFS" | "CDPATH" | "GLOBIGNORE"
    )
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
        super::acquisition_fixture_findings(
            &sha_inventory,
            &format!(
                "{shell}run: |\n  {prefix}artifact=tool\n  target=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  echo '{DIGEST}  $artifact' | sha256sum --strict --check -\n  {}",
                body.replace('\n', "\n  ")
            ),
        )
    };
    let sri = |prefix: &str, body: &str| {
        super::acquisition_fixture_findings(
            &sri_inventory,
            &format!(
                "run: |\n  archive=tool\n  integrity='{SRI}'\n  {prefix}# release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$archive\"\n  {}",
                body.replace('\n', "\n  ")
            ),
        )
    };
    let prefixed_verifier = |assignment: &str| {
        super::acquisition_fixture_findings(
            &sha_inventory,
            &format!(
                "run: |\n  artifact=tool\n  target=tool\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  echo '{DIGEST}  $artifact' | {assignment} sha256sum --strict --check -\n  tar -xf \"$artifact\"",
            ),
        )
    };
    let use_tar = "tar -xf \"$artifact\"";
    let sri_proof = "printf '%s' \"${integrity#sha512-}\" | base64 --decode > \"$expected\"\nopenssl dgst -sha512 -binary -out \"$actual\" \"$archive\"\ncmp \"$expected\" \"$actual\"\ntar -xf \"$archive\"";
    vec![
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
