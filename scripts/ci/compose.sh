#!/usr/bin/env bash

# Runs the compose of the MQTT broker with podman, or docker. This file must be sourced.

broker_compose="$(dirname "${BASH_SOURCE[0]}")/../../assets/broker/docker-compose.yaml"

# `podman compose` needs an external provider, and both could need a running service. Check that a
# command works instead of only checking that the engine is installed.
container_engine=""
for engine in podman docker; do
    if command -v "$engine" >/dev/null &&
        "$engine" compose --file "$broker_compose" ps >/dev/null 2>&1; then
        container_engine="$engine"
        break
    fi
done

if [[ -z $container_engine ]]; then
    echo "Neither 'podman compose' nor 'docker compose' is usable" >&2
    exit 1
fi

echo "Using $container_engine compose"

compose() {
    "$container_engine" compose --file "$broker_compose" "$@"
}
