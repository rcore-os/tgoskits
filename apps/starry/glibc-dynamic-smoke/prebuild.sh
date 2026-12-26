#!/usr/bin/env bash
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
common_dir="$(cd "$app_dir/../dynamic-smoke-common" && pwd)"
overlay_dir="${STARRY_OVERLAY_DIR:-}"

if [[ -z "$overlay_dir" ]]; then
    echo "ERROR: STARRY_OVERLAY_DIR is required" >&2
    exit 1
fi

case "$STARRY_ARCH" in
    aarch64)
        GCC_PREFIX="aarch64-linux-gnu"
        GCC_PACKAGE="gcc-aarch64-linux-gnu"
        GXX_PACKAGE="g++-aarch64-linux-gnu"
        LIBC_DEV_PACKAGE="libc6-dev-arm64-cross"
        ;;
    riscv64)
        GCC_PREFIX="riscv64-linux-gnu"
        GCC_PACKAGE="gcc-riscv64-linux-gnu"
        GXX_PACKAGE="g++-riscv64-linux-gnu"
        LIBC_DEV_PACKAGE="libc6-dev-riscv64-cross"
        ;;
    x86_64)
        GCC_PREFIX="x86_64-linux-gnu"
        GCC_PACKAGE="gcc-x86-64-linux-gnu"
        GXX_PACKAGE="g++-x86-64-linux-gnu"
        LIBC_DEV_PACKAGE="libc6-dev"
        ;;
    *)
        echo "ERROR: unsupported arch: $STARRY_ARCH" >&2
        exit 1
        ;;
esac

ensure_host_packages() {
    local missing=()

    if ! command -v "${GCC_PREFIX}-gcc" >/dev/null 2>&1; then
        missing+=("$GCC_PACKAGE" "$LIBC_DEV_PACKAGE")
    elif ! printf "#include <stdio.h>\n" | "${GCC_PREFIX}-gcc" -E -x c - >/dev/null 2>&1; then
        missing+=("$LIBC_DEV_PACKAGE")
    fi
    if ! command -v "${GCC_PREFIX}-g++" >/dev/null 2>&1; then
        missing+=("$GXX_PACKAGE")
    fi
    command -v readelf >/dev/null 2>&1 || missing+=(binutils)
    command -v install >/dev/null 2>&1 || missing+=(coreutils)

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

build_dir="$(mktemp -d)"
trap 'rm -rf "$build_dir"' EXIT

CC="${GCC_PREFIX}-gcc"
CXX="${GCC_PREFIX}-g++"

# Existing smoke binaries
"$CC" -fPIC -shared -o "$build_dir/libglibc-dynplug.so" "$common_dir/libdynplug.c"
"$CC" -o "$build_dir/glibc-dynamic-smoke" "$app_dir/glibc-dynamic-smoke.c"
"$CC" -o "$build_dir/proc-self-exe-test" "$app_dir/proc-self-exe-test.c"
"$CC" -o "$build_dir/pthread-test" "$app_dir/pthread-test.c" -lpthread
"$CC" -o "$build_dir/regex-test" "$app_dir/regex-test.c"
"$CC" -DEXPECT_DLCLOSE_DTOR=1 '-DDYNPLUG_PATH="/usr/lib/libglibc-dynplug.so"' \
    -o "$build_dir/dlopen-tls-test" "$common_dir/dlopen-tls-test.c" -lpthread -ldl
"$CC" -o "$build_dir/signal-test" "$common_dir/signal-test.c" -lpthread
"$CC" -o "$build_dir/locale-test" "$app_dir/locale-test.c"

# Advanced dynamic loader, $ORIGIN multi-level chain, LD_PRELOAD/RTLD_NEXT, and pthread_atfork
"$CC" -Wall -Wextra -Werror -fPIC -shared -o "$build_dir/libchain_b.so" "$common_dir/libchain_b.c" -lpthread
"$CC" -Wall -Wextra -Werror -fPIC -shared \
    "$common_dir/libchain_a.c" -L"$build_dir" -lchain_b -Wl,-rpath,'$ORIGIN' -lpthread \
    -o "$build_dir/libchain_a.so"
"$CC" -Wall -Wextra -Werror -fPIC -shared -o "$build_dir/libmissing_sym.so" "$common_dir/libmissing_sym.c"
"$CC" -Wall -Wextra -Werror -fPIC -shared -o "$build_dir/libnodelete.so" "$common_dir/libnodelete.c"
"$CC" -Wall -Wextra -Werror -fPIC -shared -o "$build_dir/libpreload_hook.so" "$common_dir/libpreload_hook.c" -ldl
"$CC" -Wall -Wextra -Werror -rdynamic '-DADV_LIB_DIR_DEFAULT="/usr/lib/glibc-adv"' \
    -o "$build_dir/loader-advanced-test" "$common_dir/loader-advanced-test.c" -ldl -lpthread

# C++ cross-.so exception unwinding and RTTI
"$CXX" -std=c++17 -Wall -Wextra -Werror -fPIC -shared -o "$build_dir/libcxxplug.so" "$app_dir/libcxxplug.cpp"
"$CXX" -std=c++17 -Wall -Wextra -Werror -rdynamic -o "$build_dir/cxx-exception-test" "$app_dir/cxx-exception-test.cpp" -ldl -lpthread

# Real glibc C.UTF-8 locale and iconv (gconv dynamic module)
"$CC" -Wall -Wextra -Werror -o "$build_dir/utf8-iconv-test" "$app_dir/utf8-iconv-test.c"

INTERP=$(LC_ALL=C readelf -l "$build_dir/glibc-dynamic-smoke" | sed -n 's/.*Requesting program interpreter: \(.*\)]/\1/p')
echo "INTERP path: $INTERP"
[[ -n "$INTERP" ]] || { echo "ERROR: no PT_INTERP found" >&2; exit 1; }

SYSROOT=$("$CC" -print-sysroot)
LIBC=$("$CC" -print-file-name=libc.so.6)
LIBM=$("$CC" -print-file-name=libm.so.6)
LIBSTDCXX=$("$CXX" -print-file-name=libstdc++.so.6)
LIBGCC_S=$("$CXX" -print-file-name=libgcc_s.so.1)
LD_LINUX="$SYSROOT$INTERP"

if [[ ! -f "$LD_LINUX" ]]; then
    LD_LINUX="$(dirname "$LIBC")/$(basename "$INTERP")"
fi

[[ -f "$LD_LINUX" ]] || { echo "ERROR: ld-linux not found" >&2; exit 1; }
[[ -f "$LIBC" ]] || { echo "ERROR: libc.so.6 not found at $LIBC" >&2; exit 1; }
[[ -f "$LIBSTDCXX" ]] || { echo "ERROR: libstdc++.so.6 not found at $LIBSTDCXX" >&2; exit 1; }
[[ -f "$LIBGCC_S" ]] || { echo "ERROR: libgcc_s.so.1 not found at $LIBGCC_S" >&2; exit 1; }

install -Dm0755 "$build_dir/libglibc-dynplug.so" "$overlay_dir/usr/lib/libglibc-dynplug.so"
install -Dm0755 "$build_dir/glibc-dynamic-smoke" "$overlay_dir/usr/bin/glibc-dynamic-smoke"
install -Dm0755 "$build_dir/proc-self-exe-test" "$overlay_dir/usr/bin/proc-self-exe-test"
install -Dm0755 "$build_dir/pthread-test" "$overlay_dir/usr/bin/pthread-test"
install -Dm0755 "$build_dir/regex-test" "$overlay_dir/usr/bin/regex-test"
install -Dm0755 "$build_dir/dlopen-tls-test" "$overlay_dir/usr/bin/dlopen-tls-test"
install -Dm0755 "$build_dir/signal-test" "$overlay_dir/usr/bin/signal-test"
install -Dm0755 "$build_dir/locale-test" "$overlay_dir/usr/bin/locale-test"
install -Dm0755 "$build_dir/loader-advanced-test" "$overlay_dir/usr/bin/loader-advanced-test"
install -Dm0755 "$build_dir/cxx-exception-test" "$overlay_dir/usr/bin/cxx-exception-test"
install -Dm0755 "$app_dir/glibc-dynamic-smoke.sh" "$overlay_dir/usr/bin/glibc-dynamic-smoke.sh"

install -Dm0755 "$build_dir/libchain_b.so" "$overlay_dir/usr/lib/glibc-adv/libchain_b.so"
install -Dm0755 "$build_dir/libchain_a.so" "$overlay_dir/usr/lib/glibc-adv/libchain_a.so"
install -Dm0755 "$build_dir/libmissing_sym.so" "$overlay_dir/usr/lib/glibc-adv/libmissing_sym.so"
install -Dm0755 "$build_dir/libnodelete.so" "$overlay_dir/usr/lib/glibc-adv/libnodelete.so"
install -Dm0755 "$build_dir/libpreload_hook.so" "$overlay_dir/usr/lib/glibc-adv/libpreload_hook.so"
install -Dm0755 "$build_dir/libcxxplug.so" "$overlay_dir/usr/lib/glibc-adv/libcxxplug.so"

install -Dm0755 "$LD_LINUX" "$overlay_dir/$INTERP"
install -Dm0755 "$LIBC" "$overlay_dir/lib/libc.so.6"
[[ -f "$LIBM" ]] && install -Dm0755 "$LIBM" "$overlay_dir/lib/libm.so.6"
install -Dm0755 "$LIBSTDCXX" "$overlay_dir/lib/libstdc++.so.6"
install -Dm0755 "$LIBGCC_S" "$overlay_dir/lib/libgcc_s.so.1"

# Install C.utf8 locale data when available for real UTF-8 locale checks
LOCALE_SRC=""
for cand in "$SYSROOT/usr/lib/locale/C.utf8" "/usr/lib/locale/C.utf8"; do
    if [[ -d "$cand" ]]; then
        LOCALE_SRC="$cand"
        break
    fi
done
if [[ -n "$LOCALE_SRC" ]]; then
    mkdir -p "$overlay_dir/usr/lib/locale"
    cp -a "$LOCALE_SRC" "$overlay_dir/usr/lib/locale/C.utf8"
fi

# Install glibc gconv modules needed by iconv_open("UTF-16LE", "UTF-8").
# Debian/Ubuntu libc6-*-cross packages for non-host architectures do not ship
# gconv modules; gate utf8-iconv-test cleanly instead of failing prebuild.
GCONV_SRC=""
LIBC_DIR="$(cd "$(dirname "$LIBC")" && pwd)"
for cand in "$LIBC_DIR/gconv" "/usr/lib/${GCC_PREFIX}/gconv"; do
    if [[ -f "$cand/UTF-16.so" ]]; then
        GCONV_SRC="$cand"
        break
    fi
done
if [[ -n "$LOCALE_SRC" && -n "$GCONV_SRC" ]]; then
    GCONV_DST="$overlay_dir/usr/lib/${GCC_PREFIX}/gconv"
    mkdir -p "$GCONV_DST"
    install -Dm0644 "$GCONV_SRC/gconv-modules" "$GCONV_DST/gconv-modules"
    [[ -f "$GCONV_SRC/gconv-modules.cache" ]] && install -Dm0644 "$GCONV_SRC/gconv-modules.cache" "$GCONV_DST/gconv-modules.cache"
    install -Dm0755 "$GCONV_SRC/UTF-16.so" "$GCONV_DST/UTF-16.so"
    install -Dm0755 "$build_dir/utf8-iconv-test" "$overlay_dir/usr/bin/utf8-iconv-test"
else
    echo "NOTE: skipping utf8-iconv-test for $STARRY_ARCH (target C.utf8 or gconv/UTF-16.so unavailable)"
fi
