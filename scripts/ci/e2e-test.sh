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

# shellcheck source=scripts/ci/compose.sh
source "$(dirname "${BASH_SOURCE[0]}")/compose.sh"

# Wait for the health check of the broker
compose up --build --detach --wait --wait-timeout 60

# podman-compose exits successfully even if the wait times out
container=$(compose ps --quiet)
health=$("$container_engine" inspect --format '{{ .State.Health.Status }}' "$container")
if [[ $health != healthy ]]; then
    echo "The broker is not healthy: $health" >&2
    exit 1
fi

cargo nextest run --locked -p e2e --run-ignored only
