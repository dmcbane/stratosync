#!/usr/bin/env bash
# Checks how install.sh looks for the file-manager Python bindings.
# Runs only that section of the script, against a throwaway HOME.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

section="$(sed -n '/^# ── File-manager extensions/,/^# ── Declarative-action/p' "$REPO_DIR/install.sh")"
[[ "$section" == *"install_fm_extension nautilus"* ]] || {
    echo "FAIL: file-manager section not found in install.sh"; exit 1; }

mkdir -p "$TMP/venv" "$TMP/system"
printf '#!/bin/sh\nexit 1\n' > "$TMP/venv/python3"    # a virtualenv without gi
printf '#!/bin/sh\nexit 0\n' > "$TMP/system/python3"  # has the bindings
chmod +x "$TMP/venv/python3" "$TMP/system/python3"

run_section() { # $1 = home, $2 = system python
    mkdir -p "$1"
    HOME="$1" REPO_DIR="$REPO_DIR" STRATOSYNC_PYTHON="$2" \
        PATH="$TMP/venv:$PATH" bash -euo pipefail -c "$section"
}
ext=".local/share/nautilus-python/extensions/stratosync_nautilus.py"

run_section "$TMP/found" "$TMP/system/python3"
[[ -f "$TMP/found/$ext" ]] || {
    echo "FAIL: a virtualenv's python3 on PATH hid the system bindings"; exit 1; }

run_section "$TMP/missing" "$TMP/venv/python3"
[[ ! -e "$TMP/missing/$ext" ]] || {
    echo "FAIL: extension installed without bindings"; exit 1; }

echo "PASS"
