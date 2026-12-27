#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Generate the CI matrix with the tasks of `task ci` whose `if:` condition passes.
#
# `task --dry` prints `task: [name] ...` (on stderr) only for the tasks that would run.

# Task forces colors in CI, the escape codes would break the parsing below
export NO_COLOR=1
unset FORCE_COLOR

candidates=$(task --summary ci | sed -nE 's/^ - (Task: )?([a-z0-9-]+)$/\2/p')

tasks=()
for t in $candidates; do
    out=$(task --dry "$t" 2>&1)
    if grep -q '^task: \[' <<<"$out"; then
        tasks+=("$t")
    fi
done

# At least ci-lint always runs, an empty matrix means the parsing broke
if [[ ${#tasks[@]} -eq 0 ]]; then
    echo "No ci tasks found, check the output of: task --summary ci" >&2
    exit 1
fi

matrix=$(printf '%s\n' "${tasks[@]}" | jq -Rsc 'split("\n") | map(select(. != ""))')

if [[ -z ${IS_CRATE:-} ]]; then
    if [[ -f Cargo.toml ]]; then
        IS_CRATE=true
    else
        IS_CRATE=false
    fi
fi

echo "matrix=$matrix"
echo "is-crate=$IS_CRATE"

if [[ -n ${GITHUB_OUTPUT:-} ]]; then
    {
        echo "matrix=$matrix"
        echo "is-crate=$IS_CRATE"
    } >>"$GITHUB_OUTPUT"
fi
