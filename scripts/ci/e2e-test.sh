#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Run the end-to-end tests against the MQTT broker
#
# The broker is not stopped at the end, see e2e-post.sh to get the logs

"$(dirname "${BASH_SOURCE[0]}")/start-broker.sh"

cargo nextest run --locked -p e2e --run-ignored only
