#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

base_ref="${GITHUB_BASE_REF:-}"

if [[ -z $base_ref ]]; then
    echo Missing GITHUB_BASE_REF env variable >&2
fi

if [[ $base_ref = main || $base_ref = master ]]; then
    echo "major"
elif [[ $base_ref =~ release-[0-9]+\.[0-9]+ ]]; then
    echo patch
else
    echo minor
fi
