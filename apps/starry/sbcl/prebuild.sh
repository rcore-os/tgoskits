#!/usr/bin/env bash
set -euo pipefail

if [[ "${STARRY_ARCH:?}" != x86_64 ]]; then
    echo "SBCL app supports x86_64 only (requested $STARRY_ARCH)" >&2
    exit 1
fi

overlay_dir="${STARRY_OVERLAY_DIR:?}"
cache_dir="${STARRY_WORKSPACE:?}/target/sbcl"
mkdir -p "$cache_dir"

# Snapshot content IDs keep pinned Debian packages available after mirror rotation.
# Check the published SHA-256 before extracting a cached or newly downloaded file.
unpack_deb() {
    local name="$1" id="$2" sha256="$3"
    shift 3
    local archive="$cache_dir/$name"
    if [[ ! -f "$archive" ]] || ! printf '%s  %s\n' "$sha256" "$archive" | sha256sum --check --status; then
        (
            download=$(mktemp "$archive.XXXXXX")
            trap 'rm -f -- "$download"' EXIT
            curl --http1.1 -fsSL --connect-timeout 15 --max-time 120 \
                -o "$download" "https://snapshot.debian.org/file/$id"
            printf '%s  %s\n' "$sha256" "$download" | sha256sum --check
            mv -f -- "$download" "$archive"
        )
    fi
    ar p "$archive" data.tar.xz | tar -xJf - -C "$overlay_dir" "$@"
}

unpack_deb sbcl_2.5.2-1_amd64.deb \
    8dca19108f754ecda8cffbf247f86535807fb615 \
    c4153abbe1def77e5e2bd62d2f25295d60df80333ea1a13c44b53209d179ef67 \
    ./usr/bin/sbcl ./usr/lib/sbcl ./usr/share/doc/sbcl/copyright

unpack_deb libc6_2.41-12+deb13u5_amd64.deb \
    2814165ecd61dee3d64ca4dedfbe47fc9da5e3d1 \
    b59b0625cd1a791375d40dab23a4d5d3d0641e3d0a773501becdc3725b7f99cf \
    ./usr/lib/x86_64-linux-gnu/{ld-linux-x86-64.so.2,libc.so.6,libm.so.6} \
    ./usr/share/doc/libc6/copyright

unpack_deb libzstd1_1.5.7+dfsg-1+deb13u1_amd64.deb \
    438e6410ee403c5787b8d4f737a4e8bbe607f287 \
    23a6f8a774d5dceda5f759b4ecdcdd652dfbefbf8271912e6a7ab0ee3250dc75 \
    ./usr/lib/x86_64-linux-gnu/libzstd.so.1{,.5.7} ./usr/share/doc/libzstd1/copyright

# Use SBCL's original PT_INTERP without replacing the Alpine musl loader.
mkdir -p "$overlay_dir/lib64"
ln -s ../usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2 "$overlay_dir/lib64/ld-linux-x86-64.so.2"
install -Dm0644 "${STARRY_APP_DIR:?}/smoke.lisp" "$overlay_dir/usr/share/sbcl/starry-smoke.lisp"
