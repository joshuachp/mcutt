#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Check the unsafe code of the buffer with Miri.
#
# MIRI_SEEDS:   how many orders of the threads to try, for each aliasing model

export RUSTUP_TOOLCHAIN="nightly"
seeds="${MIRI_SEEDS:-32}"

if [[ -n "${CI:-}" ]]; then
    rustup toolchain install nightly --profile minimal --component miri,rust-src
elif ! cargo miri --version >/dev/null 2>&1; then
    echo "Miri is missing, install it with: rustup component add --toolchain nightly miri rust-src" >&2
    exit 1
fi

# Stacked Borrows is the default one
for model in "" "-Zmiri-tree-borrows"; do
    echo "Checking $seeds seeds with ${model:-the default model}"

    MIRIFLAGS="-Zmiri-many-seeds=0..$seeds $model" \
        cargo miri test --locked -p mcutt-core --lib bip_buffer
done
