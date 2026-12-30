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

# List the name and the directory of each crate, the directory is empty for a crate in the root
#
# It includes the crates that are not published, since the workspace needs all its members
listCrates() {
    cargo metadata --no-deps --format-version 1 |
        jq --raw-output '
            (.workspace_root + "/") as $root
            | .packages[]
            | [.name, (.manifest_path | ltrimstr($root) | rtrimstr("Cargo.toml"))]
            | @tsv
        '
}

# List files in a package, with the path relative to the workspace
listPackage() {
    cargo package --allow-dirty -l -p "$1" | sed "s|^|$2|"
}

pkgsFiles=$(
    listCrates |
        while IFS=$'\t' read -r name dir; do
            listPackage "$name" "$dir" </dev/null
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

cp -v Cargo.toml Cargo.lock "$workingDir"

# The crates can use the README of the workspace
if [[ -f README.md ]]; then
    cp -v README.md "$workingDir"
fi

echo "$toCopy" | while read -r file; do
    parent=$(dirname "$file")
    mkdir -p "$workingDir/${parent}"

    cp -v "$file" "$workingDir/$file"
done

cargo publish --dry-run --manifest-path "$workingDir/Cargo.toml" --workspace --all-features --locked

# So it doesn't get cached in CI
rm -rf "$workingDir"
