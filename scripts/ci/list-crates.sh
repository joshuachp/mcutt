#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# List the names of the crates in the workspace that can be published
#
# The `publish` field is null when there are no restrictions, and empty for `publish = false`
cargo metadata --no-deps --format-version 1 |
    jq --raw-output '.packages[] | select(.publish != []) | .name'
