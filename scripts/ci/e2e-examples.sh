#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Run all the examples against the MQTT broker, each one exits after some messages
#
# The broker is not stopped at the end, see e2e-post.sh to get the logs

# The logs are searched, so they can't have the escape codes for the colors
export NO_COLOR=1

metadata=$(cargo metadata --format-version 1 --no-deps --locked)
bin_dir=$(jq --raw-output '.target_directory' <<<"$metadata")/debug/examples

logs=$(mktemp -d)
# PID of the examples still running, by name
declare -A pids=()
# Every example started
declare -A started=()

cleanup() {
    local status=$?

    if [[ ${#pids[@]} -gt 0 ]]; then
        kill "${pids[@]}" 2>/dev/null || true
        wait
    fi

    if [[ $status -ne 0 ]]; then
        for log in "$logs"/*.log; do
            [[ -f $log ]] || continue

            echo "::group::$(basename "$log")"
            cat "$log"
            echo "::endgroup::"
        done
    fi

    rm -rf "$logs"
}
trap cleanup EXIT

# Starts an example in the background: start NAME [ARGS...]
start() {
    local name=$1
    shift

    echo "Running $name $*"

    # Some examples never return if a message is lost
    timeout 60 "$bin_dir/$name" "$@" >"$logs/$name.log" 2>&1 &
    pids[$name]=$!
    started[$name]=1
}

# Waits for all the examples running, and checks that they were successful
wait_all() {
    local name status failed=0

    for name in "${!pids[@]}"; do
        status=0
        wait "${pids[$name]}" || status=$?
        unset "pids[$name]"

        # The status of timeout is 124
        if [[ $status -ne 0 ]]; then
            echo "The example $name failed with status $status" >&2
            failed=1
        fi
    done

    return "$failed"
}

# Checks that an example logged a string: check_log NAME STRING
check_log() {
    if ! grep --quiet --fixed-strings -- "$2" "$logs/$1.log"; then
        echo "The example $1 didn't log: $2" >&2
        return 1
    fi
}

"$(dirname "${BASH_SOURCE[0]}")/start-broker.sh"

cargo build --locked -p mcutt --features rustls,sync,tokio --examples

start sync-mtls --count 3
start tokio-mtls --count 3
wait_all

# The receiver could subscribe after the first messages, so the sender has more of them. The topic is
# the same for both the clients, run them one after the other.
for client in sync tokio; do
    start "$client-receiver" --count 5
    start "$client-sender" --count 10
    wait_all
done

# The status of a client is retained by the broker, use a different id for each run. The sync one sends
# more messages, to be still connected when the other one closes.
sync_id="sync-full-$$"
tokio_id="tokio-full-$$"
start sync-full --count 12 "$sync_id"
start tokio-full --count 6 "$tokio_id"
wait_all

for qos in AtMostOnce AtLeastOnce ExactlyOnce; do
    check_log sync-full "message received from=\"$tokio_id\" qos=$qos"
    check_log tokio-full "message received from=\"$sync_id\" qos=$qos"
done
check_log sync-full "client offline from=\"$tokio_id\""

# So a new example is not forgotten
missing=0
while read -r name; do
    if [[ -z ${started[$name]:-} ]]; then
        echo "The example $name is not run by this script" >&2
        missing=1
    fi
done < <(
    jq --raw-output '
        .packages[].targets[] | select(.kind | index("example")) | .name
    ' <<<"$metadata"
)
[[ $missing -eq 0 ]]

echo "All the examples passed"
