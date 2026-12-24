#!/bin/sh
# Explicit, metered end-to-end test. The host keeps the provider credential.
set -eu
umask 077
root=$1
base=$2
bin=$3
. "$4"
export HOME="$root/home" CODEX_HOME="$root/codex"
export PATH="$bin:/usr/bin:/bin"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL="$HOME/.gitconfig"
mkdir -p "$root"
mkdir "$HOME" "$CODEX_HOME" "$root/task" "$root/chat" "$root/hooks"
command -v gcc
codex="$bin/codex"
test "$("$codex" --version)" = "codex-cli 0.115.0"
for dir in task chat; do
    git -c init.defaultBranch=main init -q "$root/$dir"
    git -C "$root/$dir" config core.hooksPath "$root/hooks"
    git -C "$root/$dir" config commit.gpgSign false
done

configure_mimo mimo-v2.6-pro "$base/task" "$root/chat"

cd "$root/task"
word=$(od -An -N6 -tx1 /dev/urandom | tr -d ' \n')
test "${#word}" = 12
printf '%s\n' "$word" > input.txt
prompt='Work only in this directory. Read input.txt. Write hello.c, a C program that takes a single command line argument and prints Hello followed by one space, the argument and a newline. Use gcc to compile hello.c to ./hello. Run ./hello with the word from input.txt as its argument, redirect its output to result.txt and verify the result. Use local tools, no network. Keep your answer short.'
timeout -k 5 150 "$codex" exec --dangerously-bypass-approvals-and-sandbox \
    --color never --json -C "$PWD" "$prompt" > "$root/events.jsonl" || {
    tail -n 5 "$root/events.jsonl"
    exit 1
}
printf 'Hello %s\n' "$word" > "$root/expected"
cmp result.txt "$root/expected"
test -x hello
timeout -k 2 5 ./hello StarryOS > "$root/observed"
printf 'Hello StarryOS\n' > "$root/expected"
cmp "$root/observed" "$root/expected"
timeout -k 2 20 gcc hello.c -o "$root/check"
timeout -k 2 5 "$root/check" StarryOS > "$root/observed"
cmp "$root/observed" "$root/expected"
cat hello.c result.txt "$root/observed"
echo CODEX_LIVE_COMPILE_PASSED

cd "$root/chat"
configure_mimo "$model" "$base/chat" "$root/chat"
code=$(od -An -N6 -tx1 /dev/urandom | tr -d ' \n')
test "${#code}" = 12
printf 'CODEX_LIVE_CHAT_READY %s\n' "$code"
"$codex" --dangerously-bypass-approvals-and-sandbox
printf '%s\n' "$code" > "$root/expected"
cmp answer.txt "$root/expected"
echo CODEX_LIVE_CHAT_PASSED
