#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

files=$(./scripts/ci/list-repo-files.sh '*.yml')

if [[ -n $files ]]; then
    echo "Yaml files should have a .yaml extension"
    echo "$files"
    exit 1
fi
