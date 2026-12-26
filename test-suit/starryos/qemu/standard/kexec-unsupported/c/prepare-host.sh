#!/bin/sh
set -eu
cp ../../kexec-abi/c/src/main.c ../../kexec-abi/c/tools/make_target.py "$AXBUILD_HOST_ASSETS/"
python3 "$AXBUILD_HOST_ASSETS/make_target.py" "$AX_ARCH" "$AXBUILD_HOST_ASSETS/target.elf"
