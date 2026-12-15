#!/bin/sh
set -eu

hooks_path=$(git config --get core.hooksPath || :)
if [ -n "$hooks_path" ] && [ "$hooks_path" != .githooks ]; then
    printf 'Existing core.hooksPath is %s; keep or reconcile it before rerunning just setup.\n' "$hooks_path" >&2
    exit 1
fi
git config --local core.hooksPath .githooks
printf 'Installed the repository pre-commit hook.\n'

missing=0
require() {
    if ! command -v "$1" >/dev/null 2>&1; then
        printf 'Missing %s. %s\n' "$1" "$2" >&2
        missing=1
    fi
}

require cargo 'Install stable Rust with rustup (https://rustup.rs/).'
require just 'Install Just (https://just.systems/).'
require restic 'Install restic 0.19.1 or later (brew install restic, or nix).'
require git 'Install git.'
require lsof 'Install lsof.'
require ps 'Install procps on Linux.'
if [ "$missing" -ne 0 ]; then
    printf 'Install the missing tools and rerun just setup.\n' >&2
    exit 1
fi
cargo fetch --locked
printf 'Run just ci for the full check.\n'
