#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-only
# Build the compiled ST program and OpenPLC Runtime v4 shim into libplc_bench.so.

set -eu

if [ "$#" -lt 3 ]; then
    echo "usage: $0 RUNTIME_DIR STRUCPP_DIR OUT_ABSOLUTE_SO [OBJ...]" >&2
    exit 2
fi

RUNTIME_DIR=$1
STRUCPP_DIR=$2
OUT_SO=$3
shift 3

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
PROGRAM_ST="$SCRIPT_DIR/industrial_tiered.st"
RUNTIME_SHIM="$RUNTIME_DIR/core/strucpp_runtime/runtime_v4_entry.cpp"
PYTHON_LOADER="$RUNTIME_DIR/core/src/plc_app/python_loader.c"
RUNTIME_PLC_INC="$RUNTIME_DIR/core/src/plc_app"
STRUCPP_CLI="$STRUCPP_DIR/dist/node/cli.js"
STRUCPP_INC="$STRUCPP_DIR/src/runtime/include"
ARM64_DEPS="${ARM64_DEPS:?ARM64_DEPS must point to the ARM64 dependency root}"
PYTHON_INC="$ARM64_DEPS/usr/include/python3.11"
PYTHON_SYS_INC="$ARM64_DEPS/usr/include"
PYTHON_LIB="$ARM64_DEPS/usr/lib/aarch64-linux-gnu/libpython3.11.so"
CXX=${CXX:-aarch64-linux-gnu-g++}
CC=${CC:-aarch64-linux-gnu-gcc}
NODE=${NODE:-node}

for required in \
    "$PROGRAM_ST" \
    "$RUNTIME_SHIM" \
    "$PYTHON_LOADER" \
    "$STRUCPP_CLI" \
    "$STRUCPP_INC/iec_types.hpp" \
    "$PYTHON_LIB"
do
    if [ ! -f "$required" ]; then
        echo "missing required file: $required" >&2
        exit 1
    fi
done

WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/industrial-tiered-plc.XXXXXX")
cleanup() {
    rm -rf -- "$WORK_DIR"
}
trap cleanup 0
trap 'cleanup; exit 129' HUP
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM

"$NODE" "$STRUCPP_CLI" "$PROGRAM_ST" -o "$WORK_DIR/generated.cpp"
python3 "$SCRIPT_DIR/patch_generated.py" \
    "$WORK_DIR/generated.cpp" \
    "$WORK_DIR/defines.h" \
    "$PROGRAM_ST"

CXXFLAGS="-std=c++17 -O2 -fPIC -fno-gnu-unique -DSTRUCPP_THREADED -pthread"

"$CXX" $CXXFLAGS -I"$WORK_DIR" -I"$STRUCPP_INC" \
    -c "$WORK_DIR/generated.cpp" -o "$WORK_DIR/generated.o"
"$CXX" $CXXFLAGS -I"$WORK_DIR" -I"$STRUCPP_INC" \
    -c "$RUNTIME_SHIM" -o "$WORK_DIR/runtime_v4_entry.o"
"$CC" -O2 -fPIC \
    -I"$RUNTIME_PLC_INC" \
    -I"$PYTHON_INC" \
    -I"$PYTHON_SYS_INC" \
    -c "$PYTHON_LOADER" -o "$WORK_DIR/python_loader.o"
"$CXX" $CXXFLAGS -I"$WORK_DIR" -I"$STRUCPP_INC" \
    -c "$SCRIPT_DIR/bench_bridge.cpp" -o "$WORK_DIR/bench_bridge.o"
"$CXX" $CXXFLAGS -I"$WORK_DIR" -I"$STRUCPP_INC" \
    -c "$SCRIPT_DIR/debug_tables.cpp" -o "$WORK_DIR/debug_tables.o"

OUT_DIR=$(dirname -- "$OUT_SO")
mkdir -p -- "$OUT_DIR"

"$CXX" -shared -fPIC -fno-gnu-unique -pthread \
    -o "$OUT_SO" \
    "$WORK_DIR/generated.o" \
    "$WORK_DIR/runtime_v4_entry.o" \
    "$WORK_DIR/python_loader.o" \
    "$WORK_DIR/bench_bridge.o" \
    "$WORK_DIR/debug_tables.o" \
    "$@" \
    "$PYTHON_LIB" \
    -lpthread -lrt
