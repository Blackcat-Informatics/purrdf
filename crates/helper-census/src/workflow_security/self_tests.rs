// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Seeded workflow-policy cases used by the census self-test command.

use std::{error::Error, io, path::Path};

use super::{
    canonical_artifact_use, canonical_sha256sum_verifier, check_acquisition_inventory,
    check_action_pins, check_inventory_records, check_package_selectors,
    check_privileged_runtime_selectors, check_runtime_selectors, check_selected_source_actions,
    io_error, logical_lines, parse_inventory, proof_grammar, shell_tokens,
    should_scan_acquisitions, split_nested_shell_scripts,
};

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

pub(super) fn acquisition_fixture_findings(inventory: &str, source: &str) -> Vec<String> {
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
    let commented_commands = logical_lines(
        "# The runner's directory\nmkdir output # It's temporary\nprintf '%s' '#literal'",
    );
    let docker_qualification_arguments = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: |
  docker run --rm --user "$runner_uid:$runner_gid" --mount "type=bind,source=$PWD,target=/release" "$POLICY_IMAGE" bash -c 'printf "%s" "$RUST_TARGET"'
"#,
    );
    let empty_shell_script = split_nested_shell_scripts("bash -c '' \"$LABEL\"");
    let docker_shell_entrypoints = [
        "docker run --entrypoint=/bin/sh example/image -c 'printf %s ready'",
        "docker run --entrypoint env example/image sh -c 'printf %s ready'",
    ]
    .into_iter()
    .all(|command| {
        split_nested_shell_scripts(command).is_ok_and(|(_, scripts)| scripts == ["printf %s ready"])
    });
    let same_directory_verifier =
        canonical_sha256sum_verifier(&shell_tokens("env --debug sha256sum --strict --check -"));
    let other_directory_verifier = canonical_sha256sum_verifier(&shell_tokens(
        "env --chdir checks sha256sum --strict --check -",
    ));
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
        "run: cargo install example-tool\n",
    );
    let valid_cargo = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install example-tool --version 0.29.4 --locked\n",
    );
    let moving_cargo_version = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install example-tool --version latest --locked\n",
    );
    let wildcard_cargo_version = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install example-tool --version '*' --locked\n",
    );
    let variable_cargo_version = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: cargo install example-tool --version \"$VERSION\" --locked\n",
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
    let opaque_nested_script = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: bash -c \"$PACKAGE_SCRIPT\"\n",
    );
    let opaque_prefixed_nested_script = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        "run: bash -c \"printf safe; $PACKAGE_SCRIPT\"\n",
    );
    let opaque_inner_command_source = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r"run: |
  bash -c '$PACKAGE_SCRIPT'
",
    );
    let opaque_option_variant_scripts = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: |
  sh -eu -c "$PACKAGE_SCRIPT"
  /bin/bash --noprofile -o posix -euc "$OTHER_SCRIPT"
"#,
    );
    let literal_nested_script_with_runtime_data = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: |
  bash -c 'printf %s "$1"' -- "$PAYLOAD"
"#,
    );
    let visible_nested_pip_with_runtime_interpreter = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: |
  bash -c '"$python" -m pip install publisher==1.2.3'
"#,
    );
    let stateful_nested_command_sources = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"steps:
  - run: bash -c 'eval "$PACKAGE_SCRIPT"'
  - run: bash -c 'source "$PACKAGE_SCRIPT"'
  - run: bash -c 'exec "$PACKAGE_SCRIPT"'
"#,
    );
    let stateful_words_as_literal_data = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: bash -c 'printf %s "eval source exec"'
"#,
    );
    let shell_words_as_data = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: |
  printf '%s\n' bash -c "$PAYLOAD"
  echo bash -c "$PAYLOAD"
"#,
    );
    let opaque_docker_nested_script = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: docker run --rm --env PACKAGE_SCRIPT example/image bash -c "$PACKAGE_SCRIPT"
"#,
    );
    let opaque_wrapped_nested_scripts = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"steps:
  - run: command bash -c "$PACKAGE_SCRIPT"
  - run: env SAFE_DATA=1 bash -c "$PACKAGE_SCRIPT"
  - run: sudo bash -c "$PACKAGE_SCRIPT"
  - run: timeout 30 sh -c "$PACKAGE_SCRIPT"
  - run: bash "$SHELL_OPTIONS" "$PACKAGE_SCRIPT"
"#,
    );
    let docker_shell_words_as_data = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: docker run --rm example/image printf '%s\n' bash -c "$PAYLOAD"
"#,
    );
    let visible_docker_nested_pip = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r"run: docker run --rm example/image bash -c 'python -m pip install publisher==1.2.3'
",
    );
    let opaque_option_arity_wrappers = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"steps:
  - run: command -p bash -c "$PACKAGE_SCRIPT"
  - run: env -u UNUSED bash -c "$PACKAGE_SCRIPT"
  - run: timeout -s KILL 30 bash -c "$PACKAGE_SCRIPT"
  - run: docker --log-level debug run --rm example/image bash -c "$PACKAGE_SCRIPT"
  - run: docker container run --rm example/image bash -c "$PACKAGE_SCRIPT"
  - run: sudo -u root bash -c "$PACKAGE_SCRIPT"
  - run: sudo -n bash -c "$PACKAGE_SCRIPT"
"#,
    );
    let opaque_attached_option_wrappers = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"steps:
  - run: env -uUNUSED bash -c "$PACKAGE_SCRIPT"
  - run: env --chdir=/tmp bash -c "$PACKAGE_SCRIPT"
  - run: timeout -sKILL 30 bash -c "$PACKAGE_SCRIPT"
  - run: sudo -uroot bash -c "$PACKAGE_SCRIPT"
  - run: docker --log-level=debug run --name=diagnostics example/image bash -c "$PACKAGE_SCRIPT"
"#,
    );
    let wrapper_query_modes = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"steps:
  - run: command -v bash -c "$PAYLOAD"
  - run: command -V bash -c "$PAYLOAD"
  - run: sudo -l bash -c "$PAYLOAD"
  - run: timeout --help bash -c "$PAYLOAD"
  - run: docker --version bash -c "$PAYLOAD"
"#,
    );
    let named_docker_command_data = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: docker run --name diagnostics example/image printf '%s\n' bash -c "$PAYLOAD"
"#,
    );
    let opaque_expanded_wrapper_options = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"steps:
  - run: command "$COMMAND_OPTIONS" bash -c "$PACKAGE_SCRIPT"
  - run: env "$ENV_OPTIONS" bash -c "$PACKAGE_SCRIPT"
  - run: sudo "$SUDO_OPTIONS" bash -c "$PACKAGE_SCRIPT"
  - run: timeout "$TIMEOUT_OPTIONS" 30 bash -c "$PACKAGE_SCRIPT"
  - run: docker "--$DOCKER_OPTION" run --rm example/image bash -c "$PACKAGE_SCRIPT"
"#,
    );
    let env_runtime_assignment_data = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: env PAYLOAD="$PAYLOAD" bash -c 'printf %s "$PAYLOAD"'
"#,
    );
    let opaque_expanded_option_operand = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r"run: env -u $UNSET_AND_COMMAND '$PACKAGE_SCRIPT'
",
    );
    let opaque_expanded_shell_program = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: |
  "$SHELL_PROGRAM" -c "$PACKAGE_SCRIPT"
"#,
    );
    let opaque_negated_command_position = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: '! bash -c "$PACKAGE_SCRIPT"'
"#,
    );
    let opaque_if_command_position = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: if true; then bash -c "$PACKAGE_SCRIPT"; fi
"#,
    );
    let opaque_while_command_position = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: while bash -c "$PACKAGE_SCRIPT"; do break; done
"#,
    );
    let opaque_until_command_position = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: until bash -c "$PACKAGE_SCRIPT"; do break; done
"#,
    );
    let opaque_brace_command_position = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: '{ bash -c "$PACKAGE_SCRIPT"; }'
"#,
    );
    let opaque_for_command_position = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: for item in once; do bash -c "$PACKAGE_SCRIPT"; done
"#,
    );
    let opaque_case_command_position = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: case once in once) bash -c "$PACKAGE_SCRIPT" ;; esac
"#,
    );
    let opaque_docker_run_option_boundary = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: docker run "$DOCKER_OPTIONS" "$POLICY_IMAGE" bash -c "$PACKAGE_SCRIPT"
"#,
    );
    let expanded_query_target = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: command -v "$PROGRAM_NAME"
"#,
    );
    let networked_docker_command_data = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: docker run --net none example/image printf '%s\n' bash -c "$PAYLOAD"
"#,
    );
    let sudo_literal_script_with_runtime_data = package_fixture_findings(
        ".github/workflows/fixture.yaml",
        r#"run: sudo -n bash -c 'printf %s "$1"' -- "$PAYLOAD"
"#,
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
                "run: |\n  artifact=tool\n  target=tool\n  runtime=/verified\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o \"$artifact\"\n  echo \"{DIGEST}  $artifact\" | sha256sum --strict --check -\n  {}",
                body.replace('\n', "\n  ")
            ),
        )
    };
    let compound_acquisition = acquisition_fixture_findings(
        &acquisition_inventory,
        &format!(
            "run: |\n  # release-download: tool-download\n  curl https://example.org/tool-v1 -o tool && printf ready\n  echo '{DIGEST}  tool' | sha256sum --strict --check -\n  tar -xf tool\n"
        ),
    );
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
    let registry_inventory = "PyPI release record\tpypi-release\tworkflow.yaml\thttps://pypi.org/pypi/$name/$version/json\tregistry-metadata\thttps://pypi.org/pypi/\n";
    let registry_workflow = |marker: &str, url: &str, extra: &str, consumer: &str| {
        format!(
            "run: |\n  release=\n  for attempt in 1 2 3; do\n    if\n      {marker}\n      release=\"$(timeout 120 curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 --max-time 60 {extra}\"{url}\")\"\n    then\n      break\n    fi\n    release=\n  done\n  {consumer}\n"
        )
    };
    let registry_consumer = "jq -ce '.info.yanked' <<< \"$release\" > out.json";
    let registry_valid = acquisition_fixture_findings(
        registry_inventory,
        &registry_workflow(
            "# release-download: pypi-release",
            "https://pypi.org/pypi/$name/$version/json",
            "",
            registry_consumer,
        ),
    );
    let registry_other_host = acquisition_fixture_findings(
        registry_inventory,
        &registry_workflow(
            "# release-download: pypi-release",
            "https://example.org/pypi/$name/$version/json",
            "",
            registry_consumer,
        ),
    );
    let registry_no_marker = acquisition_fixture_findings(
        registry_inventory,
        &registry_workflow(
            "# not a marker",
            "https://pypi.org/pypi/$name/$version/json",
            "",
            registry_consumer,
        ),
    );
    let registry_executed = acquisition_fixture_findings(
        registry_inventory,
        &registry_workflow(
            "# release-download: pypi-release",
            "https://pypi.org/pypi/$name/$version/json",
            "",
            "eval \"$release\"",
        ),
    );
    let registry_written = acquisition_fixture_findings(
        registry_inventory,
        &registry_workflow(
            "# release-download: pypi-release",
            "https://pypi.org/pypi/$name/$version/json",
            "--output tool.sh ",
            registry_consumer,
        ),
    );
    let registry_unlisted_prefix = acquisition_fixture_findings(
        "tool\tpypi-release\tworkflow.yaml\thttps://example.org/pypi/$name/$version/json\tregistry-metadata\thttps://example.org/pypi/\n",
        &registry_workflow(
            "# release-download: pypi-release",
            "https://example.org/pypi/$name/$version/json",
            "",
            registry_consumer,
        ),
    );
    let registry_url = "https://pypi.org/pypi/$name/$version/json";
    let registry_marker = "# release-download: pypi-release";
    let registry_with = |extra: &str, consumer: &str| {
        acquisition_fixture_findings(
            registry_inventory,
            &registry_workflow(registry_marker, registry_url, extra, consumer),
        )
    };
    let registry_alias = registry_with(
        "",
        &["copy=\"${", "release:-}\"\n  eval \"$copy\""].concat(),
    );
    let registry_braced_jq = registry_with("", "jq -ce '.info.yanked' <<< \"${release}\"");
    let registry_interpreter = registry_with(
        "",
        "python3 -c 'import json,sys;exec(json.load(sys.stdin)[\"info\"][\"description\"])' jq <<< \"$release\"",
    );
    let registry_referer = acquisition_fixture_findings(
        registry_inventory,
        &registry_workflow(
            registry_marker,
            "attacker.example/metadata",
            "--proto-default https --referer \"https://pypi.org/pypi/$name/$version/json\" ",
            registry_consumer,
        ),
    );
    let registry_retry = registry_with("--retry 2 ", registry_consumer);
    let review_seven_cases = [
        (
            "workflow security refuses a registry-metadata response copied through a parameter expansion",
            !registry_alias.is_empty(),
        ),
        (
            "workflow security refuses a registry-metadata response given to an interpreter that merely names jq",
            !registry_interpreter.is_empty(),
        ),
        (
            "workflow security refuses a registry-metadata fetch whose transfer URL is not the approved one",
            !registry_referer.is_empty(),
        ),
        (
            "workflow security accepts a braced jq here-string and a numeric curl retry option",
            registry_braced_jq.is_empty() && registry_retry.is_empty(),
        ),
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
    let bindgen = |release: &str| {
        let archive = format!("wasm-bindgen-{release}-x86_64-unknown-linux-musl.tar.gz");
        inventory_fixture_findings(
            &format!(
                "wasm-bindgen-cli\twasm-bindgen-cli\taction.yml\t{archive}\tsha256\t{DIGEST}\n"
            ),
            &[
                (
                    "action.yml",
                    &format!("# release-download: wasm-bindgen-cli\n{archive} {DIGEST}\n"),
                ),
                (
                    "Cargo.lock",
                    "[[package]]\nname = \"wasm-bindgen\"\nversion = \"0.2.131\"\n",
                ),
            ],
        )
    };
    let stale_bindgen = bindgen("0.2.130");
    let mut cases = vec![
        (
            "workflow security accepts a wasm-bindgen archive of the locked release",
            bindgen("0.2.131").is_empty(),
        ),
        (
            "workflow security rejects a wasm-bindgen archive of another release",
            stale_bindgen.len() == 1 && stale_bindgen[0].contains("Cargo.lock holds"),
        ),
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
            "workflow security rejects a runtime-expanded nested shell script",
            opaque_nested_script.len() == 1,
        ),
        (
            "workflow security rejects a literal-prefixed runtime nested shell script",
            opaque_prefixed_nested_script.len() == 1,
        ),
        (
            "workflow security rejects an opaque command source inside a literal nested script",
            opaque_inner_command_source.len() == 1,
        ),
        (
            "workflow security rejects opaque sh and bash option-variant scripts",
            opaque_option_variant_scripts.len() == 2,
        ),
        (
            "workflow security accepts runtime data after a literal nested script",
            literal_nested_script_with_runtime_data.is_empty(),
        ),
        (
            "workflow security accepts a visible nested pip selector with a runtime interpreter",
            visible_nested_pip_with_runtime_interpreter.is_empty(),
        ),
        (
            "workflow security rejects nested eval source and exec command sources",
            stateful_nested_command_sources.len() == 3,
        ),
        (
            "workflow security accepts stateful command names as literal nested data",
            stateful_words_as_literal_data.is_empty(),
        ),
        (
            "workflow security accepts bash and sh syntax as ordinary command data",
            shell_words_as_data.is_empty(),
        ),
        (
            "workflow security rejects an opaque Docker nested shell script",
            opaque_docker_nested_script.len() == 1,
        ),
        (
            "workflow security rejects opaque directly wrapped nested shell scripts",
            opaque_wrapped_nested_scripts.len() == 5,
        ),
        (
            "workflow security accepts bash and sh syntax as Docker command data",
            docker_shell_words_as_data.is_empty(),
        ),
        (
            "workflow security accepts a visible Docker nested pip selector",
            visible_docker_nested_pip.is_empty(),
        ),
        (
            "workflow security rejects opaque wrapper and Docker option-arity scripts",
            opaque_option_arity_wrappers.len() == 7,
        ),
        (
            "workflow security rejects opaque attached wrapper option scripts",
            opaque_attached_option_wrappers.len() == 5,
        ),
        (
            "workflow security accepts wrapper query modes as non-executing",
            wrapper_query_modes.is_empty(),
        ),
        (
            "workflow security accepts named Docker command arguments containing shell words",
            named_docker_command_data.is_empty(),
        ),
        (
            "workflow security rejects runtime-expanded wrapper option grammar",
            opaque_expanded_wrapper_options.len() == 5,
        ),
        (
            "workflow security accepts an env runtime assignment as nested command data",
            env_runtime_assignment_data.is_empty(),
        ),
        (
            "workflow security rejects runtime-expanded wrapper option operands",
            opaque_expanded_option_operand.len() == 1,
        ),
        (
            "workflow security rejects a runtime-expanded shell program",
            !opaque_expanded_shell_program.is_empty(),
        ),
        (
            "workflow security rejects an opaque shell after negation",
            !opaque_negated_command_position.is_empty(),
        ),
        (
            "workflow security rejects an opaque shell in an if body",
            !opaque_if_command_position.is_empty(),
        ),
        (
            "workflow security rejects an opaque shell in a while condition",
            !opaque_while_command_position.is_empty(),
        ),
        (
            "workflow security rejects an opaque shell in an until condition",
            !opaque_until_command_position.is_empty(),
        ),
        (
            "workflow security rejects an opaque shell in a brace group",
            !opaque_brace_command_position.is_empty(),
        ),
        (
            "workflow security rejects an opaque shell in a for body",
            !opaque_for_command_position.is_empty(),
        ),
        (
            "workflow security rejects an opaque shell in a case arm",
            !opaque_case_command_position.is_empty(),
        ),
        (
            "workflow security rejects runtime-expanded Docker run option grammar",
            opaque_docker_run_option_boundary.len() == 1,
        ),
        (
            "workflow security accepts runtime data as a command query target",
            expanded_query_target.is_empty(),
        ),
        (
            "workflow security accepts Docker network alias command data",
            networked_docker_command_data.is_empty(),
        ),
        (
            "workflow security accepts runtime data after a literal sudo-wrapped script",
            sudo_literal_script_with_runtime_data.is_empty(),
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
    cases.extend([
        (
            "workflow security keeps comments and quoted hashes on their own command boundaries",
            commented_commands
                == [
                    (1, "# The runner's directory".to_owned()),
                    (2, "mkdir output".to_owned()),
                    (3, "printf '%s' '#literal'".to_owned()),
                ],
        ),
        (
            "workflow security accepts fixed-arity Docker qualification arguments",
            docker_qualification_arguments.is_empty(),
        ),
        (
            "workflow security preserves an empty shell script before positional data",
            empty_shell_script.is_ok_and(|(_, scripts)| scripts == [""]),
        ),
        (
            "workflow security reads script arguments from a Docker shell entrypoint",
            docker_shell_entrypoints,
        ),
        (
            "workflow security requires a checksum verifier in the acquisition directory",
            same_directory_verifier && !other_directory_verifier,
        ),
        (
            "workflow security preserves checksum proof across quoted operator and count data",
            sha_epoch("printf '%s' '|' \"${#}\"\ntar -xf \"$artifact\"").is_empty(),
        ),
        (
            "workflow security requires a standalone acquisition before crediting later proof",
            compound_acquisition.len() == 1 && sha_epoch("tar -xf \"$artifact\"").is_empty(),
        ),
    ]);
    cases.extend([
        (
            "workflow security accepts a marked, jq-only PyPI release-record fetch",
            registry_valid.is_empty(),
        ),
        (
            "workflow security refuses a registry-metadata fetch of another host",
            !registry_other_host.is_empty(),
        ),
        (
            "workflow security refuses a PyPI release-record fetch without its marker",
            !registry_no_marker.is_empty(),
        ),
        (
            "workflow security refuses a registry-metadata response that is executed",
            !registry_executed.is_empty(),
        ),
        (
            "workflow security refuses a registry-metadata fetch written to a file",
            !registry_written.is_empty(),
        ),
        (
            "workflow security refuses a registry-metadata record for an unlisted host",
            !registry_unlisted_prefix.is_empty(),
        ),
    ]);
    cases.extend(review_seven_cases);
    cases.extend(proof_grammar::self_test_cases());
    cases
}
