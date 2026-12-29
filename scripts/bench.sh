#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Run the benchmarks of the clients against the MQTT broker, it's not used in the CI
#
# The arguments are passed to criterion, for example a filter for the names. The broker is not
# stopped at the end.

"$(dirname "${BASH_SOURCE[0]}")/ci/start-broker.sh"

# The targets are explicit, since the test harness of the libraries doesn't accept the arguments of
# criterion
cargo bench --locked -p mcutt-sync -p mcutt-tokio --features mcutt-sync/rustls,mcutt-tokio/rustls \
    --bench publish --bench receive --bench store --bench tls -- "$@"
