#!/usr/bin/env python3
"""Check the Orange Pi userspace ABI before packing the session archive."""

import os
import re
import subprocess
import sys
from pathlib import Path


RUNNERS = ('rknn_yolov8_image', 'rknn_yolov8_stream', 'rknn_yolov8_bench')
INTERPRETER = '/lib/ld-linux-aarch64.so.1'
# System providers used by the deployment on the supported board image.
# Keep the ceiling at the ABI exercised by the original GCC 11 deployment.
GLIBC_PROVIDER = ('GLIBC', (2, 34))
SYSTEM_ABI = {
    **dict.fromkeys(('libc.so.6', 'libm.so.6', 'libpthread.so.0', 'libdl.so.2',
                     'librt.so.1', 'ld-linux-aarch64.so.1'), (GLIBC_PROVIDER,)),
    'libstdc++.so.6': (('GLIBCXX', (3, 4, 29)), ('CXXABI', (1, 3, 8))),
    'libgcc_s.so.1': (('GCC', (4, 2, 0)),),
}


def inspect_elf(readelf, path, *, executable):
    if path.is_symlink() or not path.is_file():
        raise ValueError(f'{path}: expected a regular deployment file')
    result = subprocess.run(
        [readelf, '-hW', '-lW', '-dW', '-VW', str(path)],
        env={**os.environ, 'LC_ALL': 'C'},
        check=True, capture_output=True, text=True,
    )
    output = result.stdout
    expected_header = (r'Class:\s*ELF64', r'Data:.*little endian', r'Machine:\s*AArch64')
    if not all(re.search(rf'^\s*{field}\s*$', output, re.M) for field in expected_header):
        raise ValueError(f'{path}: expected a little-endian AArch64 ELF64 file')

    interpreter = re.findall(r'\[Requesting program interpreter: ([^\]]+)\]', output)
    if executable and interpreter != [INTERPRETER]:
        raise ValueError(f'{path}: expected the board ELF interpreter {INTERPRETER}')
    if not executable and interpreter:
        raise ValueError(f'{path}: a deployment library must have no ELF interpreter')

    needed = set(re.findall(r'\(NEEDED\).*?\[([^\]]+)\]', output))
    definitions = output.partition('Version definition section')[2]
    definitions = definitions.partition('Version needs section')[0]
    defined = set(re.findall(r'\bName:\s+(\S+)', definitions))
    requirements = output.partition('Version needs section')[2]
    required = {}
    version_file = r'^\s*(?:0x)?[\da-f]+:\s+Version:\s+\d+\s+File:\s+'
    for entry in re.split(version_file, requirements, flags=re.M)[1:]:
        provider, block = entry.split(maxsplit=1)
        required[provider] = set(re.findall(r'\bName:\s+(\S+)', block))
    if not needed:
        raise ValueError(f'{path}: expected dynamic library dependencies')
    return needed, required, defined


def system_provides(provider, version):
    for namespace, maximum in SYSTEM_ABI.get(provider, ()):
        if match := re.fullmatch(rf'{namespace}_(\d+(?:\.\d+)*)', version):
            return tuple(map(int, match[1].split('.'))) <= maximum
    return False


def check_tree(readelf, root):
    objects = {}
    libraries = {}
    for path in sorted((root / 'lib').glob('*.so*')):
        if path.name in SYSTEM_ABI:
            raise ValueError(f'{path}: must use the board image provider for {path.name}')
        objects[path] = inspect_elf(readelf, path, executable=False)
        libraries[path.name] = objects[path][2]
    for name in RUNNERS:
        path = root / name
        objects[path] = inspect_elf(readelf, path, executable=True)

    for path, (needed, required, _) in objects.items():
        for provider in sorted(needed | required.keys()):
            if provider not in SYSTEM_ABI and provider not in libraries:
                raise ValueError(f'{path}: missing runtime provider {provider}')
            for version in sorted(required.get(provider, ())):
                compatible = (version in libraries[provider] if provider in libraries
                              else system_provides(provider, version))
                if not compatible:
                    raise ValueError(f'{path}: {provider} requires {version}, outside the board ABI')
    print(f'Orange Pi RKNN deploy ABI checked for {len(objects)} AArch64 ELF files')


if __name__ == '__main__':
    try:
        check_tree(sys.argv[1], Path(sys.argv[2]))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        diagnostic = getattr(error, 'stderr', None)
        print(f'RKNN deploy ABI: {diagnostic.strip() if diagnostic else error}', file=sys.stderr)
        sys.exit(1)
