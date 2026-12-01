#!/usr/bin/env bash
# Build the shared board diagnostic as a temporary boot payload.
set -euo pipefail

if [[ $# -ne 1 ]]; then
    printf 'Usage: bash %s OUTPUT_DIRECTORY\n' "$0" >&2
    exit 2
fi

app_dir=$(cd -- "$(dirname -- "$0")" && pwd)
workspace=$(cd -- "$app_dir/../../.." && pwd)
mkdir -p -- "$1"
output=$(realpath -- "$1")
staging=$(mktemp -d -- "$output/sg2002-audio.XXXXXXXX")
trap 'rm -rf -- "$staging"' EXIT

mkdir -p -- "$staging/root/bin" "$staging/root/dev" "$staging/root/proc" "$staging/root/sys" "$staging/root/tmp"
"${SG2002_AUDIO_CC:-riscv64-linux-musl-gcc}" \
    -std=c11 -O2 -Wall -Wextra -Werror -static \
    "$app_dir/audio-check.c" -o "$staging/root/bin/sg2002-audio-check"
(
    cd -- "$staging/root"
    printf '%s\n' bin bin/sg2002-audio-check dev proc sys tmp | cpio --quiet -o -H newc
) > "$staging/sg2002-audio.cpio"
mv -- "$staging/sg2002-audio.cpio" "$output/sg2002-audio.cpio"

python3 - "$workspace" "$output" <<'PY'
import json
from pathlib import Path
import sys

workspace, output = map(Path, sys.argv[1:])
for board in ('aka-00-sg2002', 'licheerv-nano-sg2002'):
    template = workspace / 'os/StarryOS/configs/board' / f'{board}-board.toml'
    names = ('board_type', 'dtb_file', 'kernel_load_addr', 'fit_load_addr', 'bootm_addr')
    settings = {
        key.strip(): json.loads(value)
        for key, _, value in (line.partition('=') for line in template.read_text().splitlines())
        if key.strip() in names
    }
    if set(settings) != set(names):
        raise SystemExit(f'Missing board settings in {template}')
    settings['dtb_file'] = str(workspace / settings['dtb_file'])
    settings['initramfs'] = str(output / 'sg2002-audio.cpio')
    settings['cmdline'] = (
        'console=ttyS0,115200 earlycon=sbi riscv.fwsz=0x80000 '
        'rdinit=/bin/sg2002-audio-check -- --board'
    )
    settings['timeout'] = 600
    settings['fail_regex'] = [r'(?m)^SG2002_AUDIO_FAILED(?:\s|:|$)', r'(?i)\bpanic(?:ked)?\b']
    lines = [f'{name} = {json.dumps(value)}' for name, value in settings.items()]
    lines += ['', '[[shell_check_steps]]', r"success_regex = ['(?m)^SG2002_AUDIO_BOTH_RATES_PASSED\s*$']"]
    config = output / f'board-{board}.toml'
    config.write_text('\n'.join(lines) + '\n')
    print(config)
PY
