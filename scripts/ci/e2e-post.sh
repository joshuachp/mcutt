#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Print the status and the logs of the MQTT broker started by e2e-test.sh or e2e-examples.sh

# shellcheck source=scripts/ci/compose.sh
source "$(dirname "${BASH_SOURCE[0]}")/compose.sh"

compose ps

compose logs
