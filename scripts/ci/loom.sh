#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Check the lock-free buffer with loom, that runs the tests with all the orders of the threads.
#
# LOOM_MAX_PREEMPTIONS:  limit how many times a thread is interrupted, to check fewer orders
# LOOM_LOG:              set it to "trace" to print the steps of a failure, with LOOM_LOCATION=1

export RUSTFLAGS="${RUSTFLAGS:-} --cfg loom"
# The flags are for all the crates, so don't mix them with the other builds
export CARGO_TARGET_DIR="target/loom"

cargo test --locked --release -p mcutt-core --lib bip_buffer::loom_tests
