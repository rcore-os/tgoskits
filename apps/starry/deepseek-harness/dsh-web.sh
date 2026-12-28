#!/bin/sh
set -eu

echo 'dsh-web: StarryOS does not support the DSH sandbox; Web sessions default to danger-full-access without sandboxing or approval prompts.' >&2

export DSH_HOME="${DSH_HOME:-$HOME/.dsh}"
export DSH_PERMISSION_MODE="${DSH_PERMISSION_MODE:-danger-full-access}"
umask 077
mkdir -p "$DSH_HOME"

exec /usr/bin/dsh web --no-open --host 10.0.2.15 --port 3080 \
    --public-url http://127.0.0.1:3080/
