#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Check that all the template placeholders (upper case names between two `@`) were replaced
if matches=$(git grep -nE '@[A-Z][A-Z_]*@'); then
    echo "Template placeholders found, replace them:"
    echo "$matches"
    exit 1
fi
