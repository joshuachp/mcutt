#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Start the MQTT broker for the end-to-end tests, the examples and the benchmarks
#
# The certificates are created only if they are missing, they are valid for 356 days. Remove
# assets/broker/certs to create new ones.
#
# It is not stopped at the end, see e2e-post.sh to get the logs

# shellcheck source=scripts/ci/compose.sh
source "$(dirname "${BASH_SOURCE[0]}")/compose.sh"

# Create a certificate authority only for the broker, it's trusted only by the tests
certs="$(dirname "${BASH_SOURCE[0]}")/../../assets/broker/certs"

if [[ ! -f $certs/ca.crt || ! -f $certs/server.crt || ! -f $certs/server.key ||
    ! -f $certs/client.crt || ! -f $certs/client.key ]]; then
    # A container that already exists has the old certificates
    compose down

    mkdir -p "$certs"

    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 356 \
        -subj "/CN=mcutt e2e CA" \
        -addext "basicConstraints=critical,CA:TRUE" \
        -addext "keyUsage=critical,keyCertSign,cRLSign" \
        -keyout "$certs/ca.key" -out "$certs/ca.crt"

    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 356 \
        -CA "$certs/ca.crt" -CAkey "$certs/ca.key" \
        -subj "/CN=localhost" \
        -addext "basicConstraints=critical,CA:FALSE" \
        -addext "keyUsage=critical,digitalSignature" \
        -addext "extendedKeyUsage=serverAuth" \
        -addext "subjectAltName=DNS:localhost" \
        -keyout "$certs/server.key" -out "$certs/server.crt"

    # For the mTLS examples, the broker uses the common name as the username
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 356 \
        -CA "$certs/ca.crt" -CAkey "$certs/ca.key" \
        -subj "/CN=mcutt-client" \
        -addext "basicConstraints=critical,CA:FALSE" \
        -addext "keyUsage=critical,digitalSignature" \
        -addext "extendedKeyUsage=clientAuth" \
        -keyout "$certs/client.key" -out "$certs/client.crt"
fi

# Wait for the health check of the broker
compose up --build --detach --wait --wait-timeout 60

# podman-compose exits successfully even if the wait times out
container=$(compose ps --quiet)
health=$("$container_engine" inspect --format '{{ .State.Health.Status }}' "$container")
if [[ $health != healthy ]]; then
    echo "The broker is not healthy: $health" >&2
    exit 1
fi
