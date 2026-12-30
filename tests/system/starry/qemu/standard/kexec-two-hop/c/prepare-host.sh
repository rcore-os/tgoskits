#!/bin/sh
set -eu

# axbuild invokes this script from c/, before hashing the staged inputs.
exec python3 - <<'PY'
import fcntl
import filecmp
import json
import os
from pathlib import Path
import shutil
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
if cold_level in ('Debug', 'Trace') or config.splitlines().count(log_setting) != 1:
    raise SystemExit('Expected a distinct standard kernel log level')

# Keep Cargo intermediates out of the per-run asset hash. Let Cargo resolve
# target-dir overrides and isolate B/C from the running case's kernel A.
workspace = standard.parents[4]
target_dir = json.loads(subprocess.check_output(
    ['cargo', 'metadata', '--no-deps', '--format-version=1'], cwd=workspace,
))['target_directory']
cache = Path(target_dir) / target / 'kexec-two-hop'
cache.mkdir(parents=True, exist_ok=True)
cargo_dir = (cache / 'cargo').resolve()
env = dict(os.environ, CARGO_TARGET_DIR=str(cargo_dir), CARGO_BUILD_TARGET_DIR=str(cargo_dir),
           CARGO_BUILD_BUILD_DIR=str(cargo_dir), AXBUILD_NO_SNAPSHOT='1')
# B must receive the archive solely from the first handoff, C none at all.
env.pop('AX_BUILTIN_INITRAMFS', None)


def build(stage, level):
    # The kernel prints the compiled log level before parsing boot arguments.
    path = assets / f'{stage}.toml'
    path.write_text(config.replace(log_setting, f'log = "{level}"'))
    result = subprocess.run(
        ['cargo', 'xtask', 'starry', 'build', '--arch', arch, '--config', path],
        cwd=workspace, env=env, stdout=subprocess.PIPE, text=True)
    print(result.stdout, end='', flush=True)
    result.check_returncode()
    prefix = '[axbuild] starry artifact elf='
    reports = [line[len(prefix):] for line in result.stdout.splitlines() if line.startswith(prefix)]
    if len(reports) != 1:
        raise SystemExit(f'Expected one ELF report for {stage}, got {len(reports)}')
    elf = (workspace / reports[0]).resolve(strict=True)
    if cargo_dir not in elf.parents or elf.name != 'starry' or not elf.is_file():
        raise SystemExit(f'Invalid or non-isolated {stage} ELF: {elf}')
    with elf.open('rb') as kernel:
        header = kernel.read(64)
    machine = {'aarch64': 183, 'riscv64': 243}[arch]
    if (len(header) != 64 or not header.startswith(b'\x7fELF\x02\x01') or
            struct.unpack_from('<H', header, 18)[0] != machine):
        raise SystemExit(f'Expected a {arch} ELF for {stage}: {elf}')
    shutil.copyfile(elf, assets / f'{stage}.elf')


# Cargo's own lock does not extend through the copy of its reported ELF.
# Serialize only writers to this case/target's private compilation cache.
with (cache / 'build.lock').open('a') as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    build('first', 'Debug')
    build('second', 'Trace')
if filecmp.cmp(assets / 'first.elf', assets / 'second.elf', shallow=False):
    raise SystemExit('Expected two distinct target artifacts')

# /boot/config migrates from the memory root to NVMe during normal boot.
# Reproducible newc archive with no early init.
with (assets / 'first.cpio').open('wb') as archive:
    for ino, (name, mode, data) in enumerate([
        (b'boot\0', 0o40755, b''),
        (b'boot/config\0', 0o100444, b'starry kexec first-hop archive\n'),
        (b'TRAILER!!!\0', 0, b''),
    ], 1):
        fields = (ino, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name), 0)
        archive.write(b'070701' + ''.join(f'{field:08x}' for field in fields).encode() + name)
        archive.write(b'\0' * (-archive.tell() % 4))
        archive.write(data)
        archive.write(b'\0' * (-archive.tell() % 4))
PY
