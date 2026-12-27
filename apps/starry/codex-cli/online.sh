#!/bin/sh
# Runs only inside the disposable StarryOS guest.
set -eu
umask 077
lib=/usr/libexec/codex-cli
. "$lib/session"
rm "$lib/session"
. "$lib/mimo.sh"
export PATH=/usr/local/bin:/usr/bin:/bin TERM=xterm-256color SHELL=/bin/sh
root=$(mktemp -d /root/codex-mimo.XXXXXX)
trap 'rm -rf "$root"' EXIT
if [ "$mode" = live ]; then
    stty rows "$rows" cols "$cols"
    env -i PATH="$PATH" TERM="$TERM" SHELL="$SHELL" \
        sh "$lib/live.sh" "$root" "$base" /usr/local/bin "$lib/mimo.sh"
    exit 0
fi
export HOME="$root/home" CODEX_HOME="$root/codex"
mkdir "$HOME" "$CODEX_HOME" "$root/work"
cd "$root/work"
git -c init.defaultBranch=main init -q
configure_mimo "$model" "$base/$mode" "$PWD"
case "$mode" in
    exec)
        wget -qO "$root/prompt" "$base/prompt"
        timeout -k 5 300 codex exec --dangerously-bypass-approvals-and-sandbox \
            --color never --output-last-message "$root/answer" - < "$root/prompt" \
            > "$root/session.log" 2>&1 || {
            status=$?
            echo "codex exec exited with status $status" >&2
            exit "$status"
        }
        test -s "$root/answer"
        wget -qO- --post-file="$root/answer" "$base/answer"
        ;;
    chat)
        stty rows "$rows" cols "$cols"
        codex --sandbox danger-full-access --ask-for-approval untrusted
        wget -qO- --post-data=ok "$base/done"
        ;;
    *) exit 2 ;;
esac
