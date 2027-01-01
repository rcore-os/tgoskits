#!/bin/sh
set -e

export HOME=/root
export USER=root
export SHELL=/bin/sh
export TERM=xterm-256color
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin
export CODEX_HOME=/root/codex-smoke-home

rm -rf "$CODEX_HOME" /tmp/codex-smoke
mkdir -p "$CODEX_HOME" /tmp/codex-smoke

codex --version > /tmp/codex-smoke/version.txt
cat /tmp/codex-smoke/version.txt
codex --help > /tmp/codex-smoke/help.txt
codex exec --help > /tmp/codex-smoke/exec-help.txt
rg --version > /tmp/codex-smoke/rg-version.txt

grep -F "codex-cli 0.115.0" /tmp/codex-smoke/version.txt
grep -F "Codex CLI" /tmp/codex-smoke/help.txt
grep -F "Usage:" /tmp/codex-smoke/exec-help.txt
grep -F "ripgrep 15.1.0" /tmp/codex-smoke/rg-version.txt
echo "STARRY_CODEX_STAGE_G_HELP_OK"

set +e
codex login status -c "cli_auth_credentials_store=\"file\"" > /tmp/codex-smoke/login-status.txt 2>&1
LOGIN_RC=$?
set -e
cat /tmp/codex-smoke/login-status.txt
test "$LOGIN_RC" -ne 0
grep -F "Not logged in" /tmp/codex-smoke/login-status.txt
echo "STARRY_CODEX_STAGE_G_LOGIN_STATUS_OK"

mkdir -p /tmp/codex-smoke/workspace
cd /tmp/codex-smoke/workspace
git init
git config user.name "Starry Codex Smoke"
git config user.email "codex-smoke@example.invalid"
printf "# Codex Smoke Workspace\n" > README.md
git add README.md
git commit -m "smoke baseline"
printf "STARRY_CODEX_SMOKE_WORKSPACE_TOKEN\n" >> README.md
git status --short > /tmp/codex-smoke/git-status.txt
cat /tmp/codex-smoke/git-status.txt
git diff -- README.md > /tmp/codex-smoke/git-diff.txt
cat /tmp/codex-smoke/git-diff.txt
rg -n --with-filename "STARRY_CODEX_SMOKE_WORKSPACE_TOKEN" README.md > /tmp/codex-smoke/rg-workspace.txt
cat /tmp/codex-smoke/rg-workspace.txt
grep -E "^ M README\.md$" /tmp/codex-smoke/git-status.txt
grep -F "+STARRY_CODEX_SMOKE_WORKSPACE_TOKEN" /tmp/codex-smoke/git-diff.txt
grep -F "README.md:2:STARRY_CODEX_SMOKE_WORKSPACE_TOKEN" /tmp/codex-smoke/rg-workspace.txt
echo "STARRY_CODEX_STAGE_G_LOCAL_WORKSPACE_OK"

echo "STARRY_CODEX_STAGE_G_CODEX_HELP_PASSED"
