#!/bin/sh
# Exercise artifact publication using a fixture in the bare kernel output tree.
set -eu

app_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT

# The main self-build entry point installs a toolchain and shuts down the guest.
# Run the production publish phase against the fixture without entering main.
sed -n '/^publish_artifact() {$/,/^}$/p' "$app_dir/guest-selfbuild.sh" >"$fixture/publish.sh"
. "$fixture/publish.sh"

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

SOURCE_DIR="$fixture/source"
ARTIFACT="$fixture/starryos-selfbuilt"
output="$SOURCE_DIR/target/x86_64-unknown-none/release/starryos"
mkdir -p "$(dirname "$output")"
printf 'kernel artifact fixture\n' >"$output"

size=$(publish_artifact)
cmp "$output" "$ARTIFACT"
test -x "$ARTIFACT"
test "$size" -eq "$(wc -c <"$output")"
printf '%s\n' SELFHOST_PUBLISH_TEST_PASSED
