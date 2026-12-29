#!/usr/bin/env bash
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
common_dir="$(cd "$app_dir/../dynamic-smoke-common" && pwd)"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
base_rootfs="${STARRY_ROOTFS:-}"

if [[ -z "$overlay_dir" ]]; then
    echo "error: STARRY_OVERLAY_DIR is required" >&2
    exit 1
fi
if [[ -z "$base_rootfs" ]]; then
    echo "error: STARRY_ROOTFS is required" >&2
    exit 1
fi

case "$STARRY_ARCH" in
    aarch64)
        MUSL_TARGET="aarch64-linux-musl"
        MUSL_ARCH="aarch64"
        ;;
    riscv64)
        MUSL_TARGET="riscv64-linux-musl"
        MUSL_ARCH="riscv64"
        ;;
    x86_64)
        MUSL_TARGET="x86_64-linux-musl"
        MUSL_ARCH="x86_64"
        ;;
    loongarch64)
        MUSL_TARGET="loongarch64-linux-musl"
        MUSL_ARCH="loongarch64"
        ;;
    *)
        echo "ERROR: unsupported arch: $STARRY_ARCH" >&2
        exit 1
        ;;
esac

resolve_lld_linker() {
    if command -v lld >/dev/null 2>&1; then
        printf "lld\n"
    elif command -v ld.lld >/dev/null 2>&1; then
        printf "ld.lld\n"
    fi
}

ensure_host_packages() {
    local missing=()

    command -v debugfs >/dev/null 2>&1 || missing+=(e2fsprogs)
    command -v readelf >/dev/null 2>&1 || missing+=(binutils)
    if [[ -z "$(resolve_lld_linker)" ]]; then
        missing+=(lld)
    fi

    if [[ ${#missing[@]} -eq 0 ]]; then
        return
    fi

    if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
        echo "error: missing host dependencies in prepared container: ${missing[*]}" >&2
        exit 1
    fi

    if ! command -v apt-get >/dev/null 2>&1; then
        echo "ERROR: missing required host packages and apt-get is unavailable: ${missing[*]}" >&2
        exit 1
    fi

    echo "installing missing host packages: ${missing[*]}"
    apt-get update
    apt-get install -y --no-install-recommends "${missing[@]}"
}

ensure_host_packages

# Resolve the lld driver on PATH. Debian/Ubuntu installs the linker as
# ld.lld, while some distributions also provide the lld wrapper. Accept either
# so we do not fall back to GNU ld, which cannot consume the .relr.dyn section
# shipped in current Alpine libc.so.
lld_linker="$(resolve_lld_linker)"

# Extract only the musl sysroot subdirectories needed for compiling and
# staging the dynamic loader (/usr/include, /usr/lib, /lib) instead of dumping
# unrelated large trees such as /opt/ltp.
sysroot="$(mktemp -d)"
build_dir="$(mktemp -d)"
trap 'rm -rf "$sysroot" "$build_dir"' EXIT
mkdir -p "$sysroot/usr"
debugfs -R "rdump /usr/include $sysroot/usr" "$base_rootfs" >/dev/null 2>&1
debugfs -R "rdump /usr/lib $sysroot/usr" "$base_rootfs" >/dev/null 2>&1
debugfs -R "rdump /lib $sysroot" "$base_rootfs" >/dev/null 2>&1

if command -v clang >/dev/null 2>&1 && [[ -n "$lld_linker" ]]; then
    CC="clang"
    CC_FLAGS="--target=$MUSL_TARGET --sysroot=$sysroot -isystem $sysroot/usr/include -fuse-ld=lld -nostdlib -Wl,--strip-debug"
elif command -v "${MUSL_TARGET}-gcc" >/dev/null 2>&1; then
    CC="${MUSL_TARGET}-gcc"
    if [[ -n "$lld_linker" ]]; then
        # -nostdlib disables the toolchain's default CRT (crt1.o/crti.o/...)
        # so the script can supply the Alpine musl Scrt1.o/crti.o/crtn.o
        # trio by hand without producing _start/_init/_fini duplicates.
        # -fuse-ld=lld routes the link through the resolved lld driver,
        # which (unlike GNU ld) handles the .relr.dyn section in current
        # Alpine libc.so.
        CC_FLAGS="--sysroot=$sysroot -nostdlib -fuse-ld=lld"
    else
        echo "ERROR: ${MUSL_TARGET}-gcc found, but no lld driver (lld or ld.lld) on PATH." >&2
        echo "  The Alpine rootfs in this smoke case uses .relr.dyn, which GNU ld cannot consume." >&2
        echo "  Install lld/lld.lld (e.g. 'apt-get install lld-14') and retry." >&2
        exit 1
    fi
else
    echo "ERROR: no compiler for $MUSL_TARGET (tried clang+lld/lld.lld, ${MUSL_TARGET}-gcc)" >&2
    exit 1
fi

build_musl_exe() {
    local out="$1"
    local src="$2"
    shift 2
    $CC $CC_FLAGS -fPIE -pie "$@" \
        -L"$sysroot/usr/lib" \
        -Wl,--library-path="$sysroot/usr/lib" \
        "$sysroot/usr/lib/Scrt1.o" \
        "$sysroot/usr/lib/crti.o" \
        -lc \
        "$sysroot/usr/lib/crtn.o" \
        -o "$out" \
        "$src"
}

# Build the shared plugin library (tests dlopen, ctor, and dynamic TLS).
$CC $CC_FLAGS -fPIC -shared \
    -L"$sysroot/usr/lib" \
    -Wl,--library-path="$sysroot/usr/lib" \
    "$sysroot/usr/lib/crti.o" \
    -lc \
    "$sysroot/usr/lib/crtn.o" \
    -o "$build_dir/libdynplug.so" \
    "$common_dir/libdynplug.c"

build_musl_exe "$build_dir/dynamic-test" "$app_dir/dynamic-test.c"
build_musl_exe "$build_dir/dlopen-tls-test" "$common_dir/dlopen-tls-test.c" \
    -DEXPECT_DLCLOSE_DTOR=0 '-DDYNPLUG_PATH="/usr/lib/libdynplug.so"'
build_musl_exe "$build_dir/signal-test" "$common_dir/signal-test.c"
build_musl_exe "$build_dir/locale-test" "$app_dir/locale-test.c"

# Advanced dynamic loader, $ORIGIN multi-level chain, LD_PRELOAD/RTLD_NEXT, and pthread_atfork
$CC $CC_FLAGS -Wall -Wextra -Werror -fPIC -shared \
    "$common_dir/libchain_b.c" \
    -L"$sysroot/usr/lib" \
    "$sysroot/usr/lib/crti.o" -lc "$sysroot/usr/lib/crtn.o" \
    -o "$build_dir/libchain_b.so"

$CC $CC_FLAGS -Wall -Wextra -Werror -fPIC -shared \
    "$common_dir/libchain_a.c" \
    -L"$build_dir" -lchain_b -Wl,-rpath,'$ORIGIN' \
    -L"$sysroot/usr/lib" \
    "$sysroot/usr/lib/crti.o" -lc "$sysroot/usr/lib/crtn.o" \
    -o "$build_dir/libchain_a.so"

$CC $CC_FLAGS -Wall -Wextra -Werror -fPIC -shared \
    "$common_dir/libmissing_sym.c" \
    -L"$sysroot/usr/lib" \
    "$sysroot/usr/lib/crti.o" -lc "$sysroot/usr/lib/crtn.o" \
    -o "$build_dir/libmissing_sym.so"

$CC $CC_FLAGS -Wall -Wextra -Werror -fPIC -shared \
    "$common_dir/libnodelete.c" \
    -L"$sysroot/usr/lib" \
    "$sysroot/usr/lib/crti.o" -lc "$sysroot/usr/lib/crtn.o" \
    -o "$build_dir/libnodelete.so"

$CC $CC_FLAGS -Wall -Wextra -Werror -fPIC -shared \
    "$common_dir/libpreload_hook.c" \
    -L"$sysroot/usr/lib" \
    "$sysroot/usr/lib/crti.o" -lc "$sysroot/usr/lib/crtn.o" \
    -o "$build_dir/libpreload_hook.so"

$CC $CC_FLAGS -Wall -Wextra -Werror -fPIE -pie -Wl,--export-dynamic \
    '-DADV_LIB_DIR_DEFAULT="/usr/lib/musl-adv"' \
    "$common_dir/loader-advanced-test.c" \
    -L"$sysroot/usr/lib" \
    -Wl,--library-path="$sysroot/usr/lib" \
    "$sysroot/usr/lib/Scrt1.o" \
    "$sysroot/usr/lib/crti.o" \
    -lc \
    "$sysroot/usr/lib/crtn.o" \
    -o "$build_dir/loader-advanced-test"

INTERP=$(LC_ALL=C readelf -l "$build_dir/dynamic-test" | sed -n 's/.*Requesting program interpreter: \(.*\)]/\1/p')
echo "INTERP path: $INTERP"
[[ -n "$INTERP" ]] || { echo "ERROR: no PT_INTERP found" >&2; exit 1; }

INTERP_BASENAME=$(basename "$INTERP")
MUSL_LD="$sysroot/lib/$INTERP_BASENAME"
if [[ ! -f "$MUSL_LD" ]]; then
    MUSL_LD="$sysroot/lib/libc.musl-$MUSL_ARCH.so.1"
fi
[[ -f "$MUSL_LD" ]] || { echo "ERROR: musl ld not found" >&2; exit 1; }

install -Dm0755 "$build_dir/dynamic-test" "$overlay_dir/usr/bin/dynamic-test"
install -Dm0755 "$build_dir/dlopen-tls-test" "$overlay_dir/usr/bin/dlopen-tls-test"
install -Dm0755 "$build_dir/signal-test" "$overlay_dir/usr/bin/signal-test"
install -Dm0755 "$build_dir/locale-test" "$overlay_dir/usr/bin/locale-test"
install -Dm0755 "$build_dir/libdynplug.so" "$overlay_dir/usr/lib/libdynplug.so"
install -Dm0755 "$build_dir/loader-advanced-test" "$overlay_dir/usr/bin/loader-advanced-test"
install -Dm0755 "$build_dir/libchain_b.so" "$overlay_dir/usr/lib/musl-adv/libchain_b.so"
install -Dm0755 "$build_dir/libchain_a.so" "$overlay_dir/usr/lib/musl-adv/libchain_a.so"
install -Dm0755 "$build_dir/libmissing_sym.so" "$overlay_dir/usr/lib/musl-adv/libmissing_sym.so"
install -Dm0755 "$build_dir/libnodelete.so" "$overlay_dir/usr/lib/musl-adv/libnodelete.so"
install -Dm0755 "$build_dir/libpreload_hook.so" "$overlay_dir/usr/lib/musl-adv/libpreload_hook.so"
install -Dm0755 "$MUSL_LD" "$overlay_dir/$INTERP"
install -Dm0755 "$app_dir/dynamic-test.sh" "$overlay_dir/usr/bin/dynamic-test.sh"
