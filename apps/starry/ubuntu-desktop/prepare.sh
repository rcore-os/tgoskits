#!/usr/bin/env bash
# Preserve the desktop example entry point for existing scripts and Studio users.
set -euo pipefail
exec bash "$(dirname "$0")/../../../scripts/images/ubuntu/prepare.sh" "$@"
