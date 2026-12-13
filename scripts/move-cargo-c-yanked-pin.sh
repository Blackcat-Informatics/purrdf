#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
# SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

# Move the one yanked package in the pinned cargo-c release's lock to a current
# release, by an exact rewrite of its lock entry. The release build and the
# dependency audit both run this on the extracted archive, so the audit scans
# the lock that the build uses. Any lock that does not hold exactly the expected
# entry is refused, so a changed archive cannot pass unnoticed.
set -euo pipefail

lock="${1:?usage: move-cargo-c-yanked-pin.sh <cargo-c source directory>}/Cargo.lock"
old_version='0.2.17'
old_checksum='a89322df9ebe1c1578d689c92318e070967d1042b512afbe49518723f4e6d5cd'
new_version='0.2.19'
new_checksum='f120c8d5021b34abd2f2ffd7ee96687cbcd6c54a3e68d86b6169f4a5cd480ffe'

[[ -f "$lock" && ! -L "$lock" ]] || { echo "cargo-c lock: $lock is not an ordinary file" >&2; exit 1; }
grep -qxF "version = \"$old_version\"" <(grep -A3 -xF 'name = "pin-project-lite"' "$lock") \
    || { echo "cargo-c lock: pin-project-lite is not at $old_version" >&2; exit 1; }
grep -qxF "checksum = \"$old_checksum\"" <(grep -A3 -xF 'name = "pin-project-lite"' "$lock") \
    || { echo "cargo-c lock: pin-project-lite checksum is not the expected one" >&2; exit 1; }
sed -i \
    -e "/^name = \"pin-project-lite\"\$/{n;s/^version = \"$old_version\"\$/version = \"$new_version\"/;n;n;s/^checksum = \"$old_checksum\"\$/checksum = \"$new_checksum\"/}" \
    "$lock"
grep -qxF "checksum = \"$new_checksum\"" <(grep -A3 -xF 'name = "pin-project-lite"' "$lock") \
    || { echo "cargo-c lock: the rewrite did not take effect" >&2; exit 1; }
