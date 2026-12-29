#!/usr/bin/env bash

set -eEuo pipefail

# Trap -e errors
trap 'echo "Exit status $? at line $LINENO from: $BASH_COMMAND"' ERR

# Let's you enable debug mode in the github action
if [[ -n ${RUNNER_DEBUG:-} ]]; then
    set -x
fi

# Check if the crate can be compiled with only the files that will be packaged when publishing

target_dir=$(cargo metadata --no-deps --format-version 1 | jq '.target_directory' --raw-output)

workingDir="$target_dir/check-publish"

rm -rf "$workingDir" || true
mkdir -p "$workingDir"

# List files in a package
listPackage() {
    cargo package --allow-dirty -l -p "$1" | xargs -I '{}' echo "$1/{}"
}

pkgsFiles=$(
    # e2e and mcutt-test are not published, but the workspace needs all its members
    for crate in e2e mcutt-test mcutt-core mcutt-packets mcutt-store mcutt-session mcutt-sync mcutt-tokio mcutt-embedded mcutt; do
        listPackage "$crate"
    done |
        sort -i |
        uniq
)
localFiles=$(
    git ls-files --recurse-submodules --cached --no-deleted | sort -i | uniq
)

# List files unique to localFiles and not present in pkgsFiles
toCopy=$(comm -12 <(echo "$localFiles") <(echo "$pkgsFiles"))

if [[ -z $toCopy ]]; then
    echo Nothing to check
    exit
fi

cp -v Cargo.toml Cargo.lock README.md "$workingDir"

echo "$toCopy" | while read -r file; do
    parent=$(dirname "$file")
    mkdir -p "$workingDir/${parent}"

    cp -v "$file" "$workingDir/$file"
done

cargo publish --dry-run --manifest-path "$workingDir/Cargo.toml" --workspace --all-features --locked

# So it doesn't get cached in CI
rm -rf "$workingDir"
