#!/bin/sh
# Exercise the same publish phase as a full guest self-build.
set -eu

app_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT

bare_path=target/x86_64-unknown-none/release/starryos
musl_path=target/x86_64-unknown-linux-musl/release/starryos

expect_rejected() {
    case_dir="$fixture/$1"
    status=0
    sh "$app_dir/guest-selfbuild.sh" --publish-only "$case_dir/source" "$case_dir/published" \
        >"$case_dir/stdout" 2>"$case_dir/stderr" || status=$?
    printf '%s: exit=%s\n' "$1" "$status"
    test "$status" -eq 1
    test ! -e "$case_dir/published"
    test ! -s "$case_dir/stdout"
    grep -Fx "x86_64 kernel artifact is missing: $case_dir/source/$bare_path" "$case_dir/stderr" >/dev/null
}

source_dir="$fixture/bare/source"
output="$source_dir/$bare_path"
artifact="$fixture/bare/published"
mkdir -p "$(dirname "$output")"
printf 'kernel artifact fixture\n' >"$output"

size=$(sh "$app_dir/guest-selfbuild.sh" --publish-only "$source_dir" "$artifact")
cmp "$output" "$artifact"
test -x "$artifact"
test "$size" -eq "$(wc -c <"$output")"
printf 'bare: exit=0 size=%s\n' "$size"

legacy_output="$fixture/musl-only/source/$musl_path"
mkdir -p "$(dirname "$legacy_output")"
printf 'legacy musl fixture\n' >"$legacy_output"
expect_rejected musl-only

mkdir -p "$fixture/missing/source"
expect_rejected missing

printf '%s\n' SELFHOST_PUBLISH_TEST_PASSED
