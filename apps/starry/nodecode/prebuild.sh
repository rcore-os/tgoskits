#!/usr/bin/env bash
# prebuild.sh - provision the upstream Nodecode release and its glibc runtime
# for the StarryOS x86_64 QEMU guest.
#
# Everything this app needs is pinned by version and SHA-256.  The Nodecode
# archive is extracted only after its checksum succeeds.  The release keeps its
# upstream layout under /opt/nodecode (the binary beside src/), and the glibc
# loader and shared libraries come from a fixed Debian snapshot into the
# multiarch directory so the Alpine musl runtime in the base image is untouched.
#
# Env from the app runner: STARRY_ARCH, STARRY_OVERLAY_DIR, STARRY_APP_DIR.
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
arch="${STARRY_ARCH:?prebuild: STARRY_ARCH required}"
overlay_dir="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR required}"
cache_root="${NODECODE_CACHE:-${HOME:-/root}/.cache/starry-nodecode}"

if [[ "$arch" != "x86_64" ]]; then
    echo "prebuild: the Nodecode release is x86_64 only (got $arch)" >&2
    exit 1
fi

NODECODE_VERSION=0.1.22
NODECODE_COMMIT=e25449a46
NODECODE_TARBALL="nodecode-${NODECODE_COMMIT}-x86_64-linux.tar.gz"
NODECODE_SHA256=7ef4f0f58df859d4c22e84277511a3d06b68a631352b461f22e36c6df4ae71d1
NODECODE_URL="https://github.com/nodecode-ai/nodecode/releases/download/v${NODECODE_VERSION}/${NODECODE_TARBALL}"

LIBC6_DEB="libc6_2.36-9%2Bdeb12u10_amd64.deb"
LIBC6_SHA256=5dc83256f10ca4d0f2a53dd6583ffd0d0e319af30074ea6c82fb0ae77bd16365
LIBC6_URL="https://snapshot.debian.org/archive/debian/20250308T025545Z/pool/main/g/glibc/${LIBC6_DEB}"

SQLITE_DEB="libsqlite3-0_3.40.1-2%2Bdeb12u1_amd64.deb"
SQLITE_SHA256=f152f8a4c4c78bf5762e324bcdabd18a7211944a928435ff270ad337a27aaa5f
SQLITE_URL="https://snapshot.debian.org/archive/debian/20241103T145334Z/pool/main/s/sqlite3/${SQLITE_DEB}"

OPENSSL_DEB="libssl3_3.0.16-1~deb12u1_amd64.deb"
OPENSSL_SHA256=eaa2bab2130820f09361dc8186ddeb11d2a18ec5e5e3806f24414d5d8065a57a
OPENSSL_URL="https://snapshot.debian.org/archive/debian/20250426T204242Z/pool/main/o/openssl/${OPENSSL_DEB}"

PYTHON_APK="python3-3.12.16-r0.apk"
PYTHON_SHA256=0f107d0a2179138115b2c41537f381f642c1181d1f004d9e90898adcfb475d57
PYTHON_URL="https://dl-cdn.alpinelinux.org/alpine/v3.23/main/x86_64/${PYTHON_APK}"

ensure_host_tools() {
    local missing=()
    local tool
    for tool in curl tar sha256sum install readelf ar; do
        command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
    done
    if [[ ${#missing[@]} -eq 0 ]]; then
        return
    fi
    if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
        echo "prebuild: missing host tools in prepared container: ${missing[*]}" >&2
        exit 1
    fi
    if command -v apt-get >/dev/null 2>&1; then
        echo "prebuild: installing host tools: ${missing[*]}"
        apt-get update
        apt-get install -y --no-install-recommends binutils coreutils curl tar
    else
        echo "prebuild: missing host tools and apt-get is unavailable: ${missing[*]}" >&2
        exit 1
    fi
}

fetch_verified() { # url sha256 destination label
    local url="$1" sha256="$2" destination="$3" label="$4"
    if [[ -f "$destination" ]] && echo "$sha256  $destination" | sha256sum -c - >/dev/null 2>&1; then
        return
    fi
    mkdir -p "$(dirname "$destination")"
    # Download beside the shared cache entry, verify, then rename atomically.
    # Never unlink the shared destination first: concurrent worktrees may be
    # reading a valid archive another run already published.
    local tmp
    tmp="$(mktemp "${destination}.tmp.XXXXXX")"
    echo "prebuild: fetching $label"
    if ! curl -fsSL --retry 3 "$url" -o "$tmp"; then
        rm -f "$tmp"
        echo "prebuild: download failed for $label" >&2
        exit 1
    fi
    if ! echo "$sha256  $tmp" | sha256sum -c - >/dev/null 2>&1; then
        rm -f "$tmp"
        echo "prebuild: SHA-256 mismatch for $label" >&2
        exit 1
    fi
    chmod 0644 "$tmp"
    mv -f "$tmp" "$destination"
}

extract_deb() { # deb destination
    local deb="$1" destination="$2"
    rm -rf "$destination"
    mkdir -p "$destination"
    (
        cd "$destination"
        ar x "$deb"
        tar -xf data.tar.*
    )
}

stage_nodecode() {
    local tarball="$1" work="$2"
    rm -rf "$work"
    mkdir -p "$work"
    tar -xzf "$tarball" -C "$work"
    local top="$work/nodecode-${NODECODE_COMMIT}-x86_64-linux"
    [[ -x "$top/nodecode" ]] || { echo "prebuild: release has no nodecode binary" >&2; exit 1; }
    [[ -f "$top/src/nodecode.asd" ]] || { echo "prebuild: release has no src/nodecode.asd" >&2; exit 1; }
    [[ -d "$top/src/src" ]] || { echo "prebuild: release has no src/src" >&2; exit 1; }

    local interp needed
    interp="$(readelf -l "$top/nodecode" | sed -n 's/.*Requesting program interpreter: \(.*\)]/\1/p')"
    needed="$(readelf -d "$top/nodecode" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' | paste -sd ' ' -)"
    echo "prebuild: nodecode interpreter: ${interp:-<none>}"
    echo "prebuild: nodecode NEEDED: ${needed:-<none>}"
    [[ "$interp" == "/lib64/ld-linux-x86-64.so.2" ]] || {
        echo "prebuild: unexpected nodecode interpreter: $interp" >&2
        exit 1
    }

    install -d "$overlay_dir/opt/nodecode"
    cp -a "$top/." "$overlay_dir/opt/nodecode/"
    install -Dm0755 /dev/stdin "$overlay_dir/usr/local/bin/nodecode" <<'EOF'
#!/bin/sh
exec /opt/nodecode/nodecode "$@"
EOF
}

stage_runtime() {
    local libc6="$1" sqlite="$2" openssl="$3"
    local multiarch="$overlay_dir/lib/x86_64-linux-gnu"
    install -d "$multiarch" "$overlay_dir/lib64"

    install -Dm0755 "$libc6/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2" \
        "$overlay_dir/lib64/ld-linux-x86-64.so.2"
    install -Dm0755 "$libc6/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2" \
        "$multiarch/ld-linux-x86-64.so.2"
    local lib
    for lib in libc.so.6 libm.so.6 libpthread.so.0 libdl.so.2 librt.so.1 \
               libnss_files.so.2 libnss_dns.so.2; do
        install -Dm0644 "$libc6/lib/x86_64-linux-gnu/$lib" "$multiarch/$lib"
    done
    install -Dm0644 "$sqlite/usr/lib/x86_64-linux-gnu/libsqlite3.so.0" \
        "$multiarch/libsqlite3.so.0"
    install -Dm0644 "$openssl/usr/lib/x86_64-linux-gnu/libssl.so.3" \
        "$multiarch/libssl.so.3"
    install -Dm0644 "$openssl/usr/lib/x86_64-linux-gnu/libcrypto.so.3" \
        "$multiarch/libcrypto.so.3"

    echo "prebuild: glibc loader at /lib64/ld-linux-x86-64.so.2, runtime under /lib/x86_64-linux-gnu"
}

stage_python() {
    local apk="$1" work="$2"
    rm -rf "$work"
    mkdir -p "$work"
    tar -xzf "$apk" -C "$work" 2>/dev/null || {
        # An APK is a concatenated gzip stream; the signature member is not a
        # tar member, so extract only what GNU tar can read.
        tar --warning=no-unknown-keyword -xzf "$apk" -C "$work"
    }
    local py="$work"
    [[ -x "$py/usr/bin/python3.12" ]] || { echo "prebuild: python3 APK has no python3.12" >&2; exit 1; }
    [[ -f "$py/usr/lib/libpython3.12.so.1.0" ]] || {
        echo "prebuild: python3 APK has no libpython3.12.so.1.0" >&2
        exit 1
    }
    [[ -f "$py/usr/lib/python3.12/os.py" ]] || { echo "prebuild: python3 APK has no stdlib" >&2; exit 1; }

    install -Dm0755 "$py/usr/bin/python3.12" "$overlay_dir/usr/bin/python3.12"
    ln -sfn python3.12 "$overlay_dir/usr/bin/python3"
    install -Dm0644 "$py/usr/lib/libpython3.12.so.1.0" \
        "$overlay_dir/usr/lib/libpython3.12.so.1.0"
    cp -a "$py/usr/lib/python3.12" "$overlay_dir/usr/lib/"
    echo "prebuild: staged CPython 3.12.16 for the harness"
}

find_musl_cc() {
    local cc
    for cc in x86_64-linux-musl-gcc musl-gcc; do
        if command -v "$cc" >/dev/null 2>&1; then
            printf '%s\n' "$cc"
            return 0
        fi
    done
    return 1
}

stage_harness() {
    install -Dm0755 "$app_dir/harness/nodecode_harness.py" \
        "$overlay_dir/usr/bin/nodecode_harness.py"
    install -Dm0755 "$app_dir/programs/run-nodecode.sh" \
        "$overlay_dir/usr/bin/run-nodecode.sh"
    # Nodecode wraps eval shells with util-linux `setsid -w`; the base image
    # carries BusyBox setsid, which has no -w/-f.  The static shim keeps the
    # upstream invocation and returns the wrapped program's exit status.
    local musl_cc
    musl_cc="$(find_musl_cc)" || {
        echo "prebuild: missing x86_64-linux-musl-gcc (or musl-gcc) for the setsid shim" >&2
        exit 1
    }
    "$musl_cc" -static -O2 -o "$work_root/setsid" "$app_dir/programs/setsid.c"
    install -Dm0755 "$work_root/setsid" "$overlay_dir/usr/local/bin/setsid"
}

ensure_host_tools
mkdir -p "$cache_root"

fetch_verified "$NODECODE_URL" "$NODECODE_SHA256" "$cache_root/$NODECODE_TARBALL" "Nodecode ${NODECODE_VERSION}"
fetch_verified "$LIBC6_URL" "$LIBC6_SHA256" "$cache_root/$LIBC6_DEB" "Debian libc6"
fetch_verified "$SQLITE_URL" "$SQLITE_SHA256" "$cache_root/$SQLITE_DEB" "Debian libsqlite3-0"
fetch_verified "$OPENSSL_URL" "$OPENSSL_SHA256" "$cache_root/$OPENSSL_DEB" "Debian libssl3"
fetch_verified "$PYTHON_URL" "$PYTHON_SHA256" "$cache_root/$PYTHON_APK" "Alpine python3"

work_root="$(mktemp -d "$cache_root/work.XXXXXX")"
trap 'rm -rf "$work_root"' EXIT

extract_deb "$cache_root/$LIBC6_DEB" "$work_root/libc6"
extract_deb "$cache_root/$SQLITE_DEB" "$work_root/sqlite"
extract_deb "$cache_root/$OPENSSL_DEB" "$work_root/openssl"

stage_nodecode "$cache_root/$NODECODE_TARBALL" "$work_root/nodecode"
stage_runtime "$work_root/libc6" "$work_root/sqlite" "$work_root/openssl"
stage_python "$cache_root/$PYTHON_APK" "$work_root/python"
stage_harness

echo "prebuild: Nodecode ${NODECODE_VERSION}+${NODECODE_COMMIT} ready for $arch"
