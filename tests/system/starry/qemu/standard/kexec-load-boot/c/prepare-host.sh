#!/bin/sh
set -eu

# axbuild invokes this script from c/, before hashing the staged inputs.
exec python3 - <<'PY'
import fcntl
import json
import os
from pathlib import Path
import struct
import subprocess
import tomllib

arch = os.environ['AX_ARCH']
target = os.environ['AX_TARGET']
assets = Path(os.environ['AXBUILD_HOST_ASSETS'])
standard = Path.cwd().parents[1]
config = (standard / f'build-{target}.toml').read_text()
cold_level = tomllib.loads(config)['log']
log_setting = f'log = "{cold_level}"'
if cold_level == 'Debug' or config.splitlines().count(log_setting) != 1:
    raise SystemExit('Expected a distinct standard kernel log level')

workspace = standard.parents[4]
target_dir = json.loads(subprocess.check_output(
    ['cargo', 'metadata', '--no-deps', '--format-version=1'], cwd=workspace,
))['target_directory']
cache = Path(target_dir) / target / 'kexec-load-boot'
cache.mkdir(parents=True, exist_ok=True)
cargo_dir = (cache / 'cargo').resolve()
env = dict(os.environ, CARGO_TARGET_DIR=str(cargo_dir), CARGO_BUILD_TARGET_DIR=str(cargo_dir),
           CARGO_BUILD_BUILD_DIR=str(cargo_dir), AXBUILD_NO_SNAPSHOT='1')
env.pop('AX_BUILTIN_INITRAMFS', None)

with (cache / 'build.lock').open('a') as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    cfg_path = assets / 'target.toml'
    cfg_path.write_text(config.replace(log_setting, 'log = "Debug"'))
    result = subprocess.run(
        ['cargo', 'xtask', 'starry', 'build', '--arch', arch, '--config', cfg_path],
        cwd=workspace, env=env, stdout=subprocess.PIPE, text=True)
    print(result.stdout, end='', flush=True)
    result.check_returncode()
    prefix = '[axbuild] starry artifact elf='
    reports = [line[len(prefix):] for line in result.stdout.splitlines() if line.startswith(prefix)]
    if len(reports) != 1:
        raise SystemExit(f'Expected one ELF report for target, got {len(reports)}')
    elf = (workspace / reports[0]).resolve(strict=True)
    if cargo_dir not in elf.parents or elf.name != 'starry' or not elf.is_file():
        raise SystemExit(f'Invalid or non-isolated target ELF: {elf}')
    out_bin = assets / 'target.bin'
    subprocess.run(
        ['rust-objcopy', '--strip-all', '-O', 'binary', str(elf), str(out_bin)],
        cwd=workspace, check=True)
    with out_bin.open('rb') as img:
        header = img.read(64)
    if len(header) != 64:
        raise SystemExit('Truncated target.bin header')
    if arch == 'aarch64':
        if header[56:60] != b'ARM\x64':
            raise SystemExit(f'Unexpected AArch64 Image magic: {header[56:60]!r}')
    elif arch == 'riscv64':
        magic2 = struct.unpack_from('<I', header, 56)[0]
        if magic2 != 0x05435352:
            raise SystemExit(f'Unexpected RISC-V Image magic2: {magic2:#x}')
    else:
        raise SystemExit(f'Unsupported arch for kexec-load-boot: {arch}')
PY
