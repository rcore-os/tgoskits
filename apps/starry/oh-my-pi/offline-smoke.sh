#!/bin/sh
set -eu

scratch=$(mktemp -d)
finish() {
    status=$?
    rm -rf "$scratch"
    if [ "$status" -ne 0 ]; then
        echo STARRY_OMP_SMOKE_FAILED
    fi
    exit "$status"
}
trap finish EXIT

export HOME="$scratch"
export TERM=xterm-256color
cd "$scratch"

omp=/usr/local/bin/omp
expected=$(cat /usr/share/oh-my-pi/version)
version=$("$omp" --version)
printf 'oh-my-pi --version: %s\n' "$version"
if [ "$version" != "omp/$expected" ]; then
    printf 'Expected omp/%s\n' "$expected" >&2
    exit 1
fi

"$omp" --help > help.txt
grep -Fx '  $ omp [COMMAND]' help.txt

printf 'first line\nstarry omp workspace marker\n' > sample.txt
"$omp" grep 'starry omp workspace marker' sample.txt > matches.txt
grep -F '/sample.txt:2: starry omp workspace marker' matches.txt

# RPC takes the same session lease as the TUI. It requires a model selection,
# but reading session stats does not call the provider or need credentials.
printf '%s\n' '{"type":"get_session_stats"}' |
    "$omp" --mode rpc --model openai/gpt-5.4 > stats.jsonl
grep -E -q '^\{"type":"response","command":"get_session_stats","success":true,.*"sessionId":"[^"]+"' stats.jsonl
printf 'oh-my-pi RPC session ready\n'

echo STARRY_OMP_SMOKE_PASSED
