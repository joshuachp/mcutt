#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Pass the extension as argument
for glob in "$@"; do
    # Filter files base with optional extension
    git ls-files --cached --no-deleted "$glob"
done
