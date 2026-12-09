#!/bin/sh
set -eu

scratch=
finish() {
    status=$?
    if [ -n "$scratch" ]; then
        rm -rf "$scratch" || status=1
    fi
    if [ "$status" -ne 0 ]; then
        echo STARRY_OMP_SMOKE_FAILED
    fi
    exit "$status"
}
trap finish EXIT

scratch=$(mktemp -d)
export HOME="$scratch"
cd "$scratch"

omp=/usr/local/bin/omp
expected=$(cat /usr/share/oh-my-pi/version)
version=$("$omp" --version)
printf 'omp --version: %s\n' "$version"
if [ "$version" != "omp/$expected" ]; then
    printf 'Expected omp/%s\n' "$expected" >&2
    exit 1
fi

"$omp" --help > help.txt
if ! grep -Fx '  $ omp [COMMAND]' help.txt; then
    echo 'Expected the omp usage line in --help output' >&2
    cat help.txt >&2
    exit 1
fi

echo STARRY_OMP_SMOKE_PASSED
