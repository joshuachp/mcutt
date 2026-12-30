#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Update the list of the features to test on Windows, for all the crates in the workspace
#
# It's like `--all-features`, but without `defmt` since it doesn't link there.
features=$(
    cargo metadata --format-version 1 --no-deps --locked |
        jq --raw-output --argjson skip '["defmt","default"]' '
            [
                .packages[]
                | .name as $package
                | .features
                | keys[]
                | select(IN($skip[]) | not)
                | "\($package)/\(.)"
            ]
            | sort[]
        '
)

echo "$features" >./assets/test-features.txt
