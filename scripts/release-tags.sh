#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
set -euo pipefail

version=${1:-}
requested_commit=${2:-}
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    printf 'Usage: make release-tags VERSION=x.y.z [RELEASE_COMMIT=<full hash>]\n' >&2
    exit 1
fi

if [[ -z "$requested_commit" ]]; then
    git fetch --no-tags origin '+refs/heads/main:refs/remotes/origin/main'
    release_commit=$(git rev-parse --verify 'refs/remotes/origin/main^{commit}')
else
    if ! release_commit=$(git rev-parse --verify --end-of-options "$requested_commit^{commit}" 2>/dev/null) ||
        [[ "$requested_commit" != "$release_commit" ]]; then
        printf 'RELEASE_COMMIT must be the full hash of an available commit. Fetch the commit and retry.\n' >&2
        exit 1
    fi
fi

tree_version=$(git show "$release_commit:Cargo.toml" |
    python3 -c 'import sys, tomllib; print(tomllib.load(sys.stdin.buffer)["workspace"]["package"]["version"])')
if [[ "$tree_version" != "$version" ]]; then
    printf 'Commit %s declares version %s, expected %s.\n' "$release_commit" "$tree_version" "$version" >&2
    exit 1
fi

tags=("rust-v$version" "py-v$version" "npm-v$version")
refs=()
for tag in "${tags[@]}"; do
    ref="refs/tags/$tag"
    if git show-ref --verify --quiet "$ref"; then
        printf 'Local tag already exists: %s\n' "$tag" >&2
        exit 1
    fi
    refs+=("$ref")
done
remote_tags=$(git ls-remote --refs origin "${refs[@]}")
if [[ -n "$remote_tags" ]]; then
    printf 'Remote release tags already exist:\n%s\n' "$remote_tags" >&2
    exit 1
fi

refspecs=()
for tag in "${tags[@]}"; do
    git tag -a "$tag" -m "$tag" "$release_commit"
    ref="refs/tags/$tag"
    tag_object=$(git rev-parse --verify "$ref^{tag}")
    if [[ $(git rev-parse --verify "$tag_object^{commit}") != "$release_commit" ]]; then
        printf 'Local tag changed while preparing the release: %s\n' "$tag" >&2
        exit 1
    fi
    refspecs+=("$tag_object:$ref")
done
git push --atomic origin "${refspecs[@]}"
printf 'Pushed release %s at %s.\n' "$version" "$release_commit"
