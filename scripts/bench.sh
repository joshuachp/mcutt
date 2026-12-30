#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Run the benchmarks of the clients against the MQTT broker, it's not used in the CI
#
# The arguments are passed to criterion, for example a filter for the names: 'publish' to run only a part
# of the benchmarks, 'publish payload' to compare the clients for a feature, or 'tokio' for only one of
# them. The broker is not stopped at the end.

"$(dirname "${BASH_SOURCE[0]}")/ci/start-broker.sh"

cargo bench --locked -p mcutt --features rustls,sqlite,sync,tokio,vendored -- "$@"
