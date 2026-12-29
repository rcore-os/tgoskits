#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Fetch pinned OpenPLC Runtime, STruCpp and Debian arm64 build dependencies.

set -eu

OPENPLC_URL=https://github.com/Autonomy-Logic/openplc-runtime.git
OPENPLC_COMMIT=fe0ccceb95406c3ad35ad9aa6490966b8cd09be7
STRUCPP_URL=https://github.com/Autonomy-Logic/STruCpp.git
STRUCPP_COMMIT=1c148d1924bb2925f6598fd1fc8a9df18542d53f
DEBIAN_MIRROR=${DEBIAN_MIRROR:-https://deb.debian.org/debian}
DEBIAN_MIRROR=${DEBIAN_MIRROR%/}
DEBIAN_SECURITY_MIRROR=${DEBIAN_SECURITY_MIRROR:-https://security.debian.org/debian-security}
DEBIAN_SECURITY_MIRROR=${DEBIAN_SECURITY_MIRROR%/}

fail() {
  printf 'industrial-tiered fetch-deps: %s\n' "$*" >&2
  exit 1
}

usage() {
  printf 'Usage: %s NEW_OR_EMPTY_OUTPUT_DIRECTORY\n' "$0" >&2
}

require_command() {
  command -v "$1" >/dev/null 2>&1 || fail "required command not found: $1"
}

checkout_commit() {
  url=$1
  commit=$2
  destination=$3

  git init -q "$destination"
  git -C "$destination" remote add origin "$url"
  if ! git -C "$destination" fetch -q --depth 1 origin "$commit"; then
    git -C "$destination" fetch -q origin
  fi
  git -C "$destination" checkout -q --detach "$commit"
  actual=$(git -C "$destination" rev-parse HEAD)
  [ "$actual" = "$commit" ] ||
    fail "unexpected commit in $destination: $actual"
}

download_deb() {
  filename=$1
  shift
  for url in "$@"; do
    if curl -fsSL --retry 3 --retry-delay 2 \
      "$url" -o "$deb_dir/$filename"; then
      return 0
    fi
  done
  fail "cannot download $filename"
}

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
  usage
  exit 2
fi

case "$1" in
  /|.|..)
    fail "invalid output directory: $1"
    ;;
esac

for tool in git curl sha256sum dpkg-deb node npm; do
  require_command "$tool"
done

if [ -d "$1" ] &&
  [ -n "$(find "$1" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]; then
  fail "output directory is not empty: $1"
fi
mkdir -p -- "$1"
target=$(CDPATH= cd -- "$1" && pwd -P)

openplc_dir=$target/openplc-runtime
strucpp_dir=$target/strucpp
arm64_deps=$target/arm64-deps
deb_dir=$target/debs
mkdir -p -- "$deb_dir" "$arm64_deps"

printf '==> fetching OpenPLC Runtime %s\n' "$OPENPLC_COMMIT"
checkout_commit "$OPENPLC_URL" "$OPENPLC_COMMIT" "$openplc_dir"
version=$(tr -d '[:space:]' < "$openplc_dir/VERSION")
[ "$version" = "v4.4.1" ] ||
  fail "OpenPLC Runtime VERSION is $version, expected v4.4.1"

printf '==> fetching STruCpp %s\n' "$STRUCPP_COMMIT"
checkout_commit "$STRUCPP_URL" "$STRUCPP_COMMIT" "$strucpp_dir"

printf '==> fetching Debian arm64 runtime dependencies\n'
download_deb libexpat1_2.2.10-2+deb11u5_arm64.deb \
  "$DEBIAN_SECURITY_MIRROR/pool/updates/main/e/expat/libexpat1_2.2.10-2+deb11u5_arm64.deb" \
  "$DEBIAN_MIRROR/pool/main/e/expat/libexpat1_2.2.10-2+deb11u5_arm64.deb"
download_deb libpython3.11-dev_3.11.2-6+deb12u8_arm64.deb \
  "$DEBIAN_MIRROR/pool/main/p/python3.11/libpython3.11-dev_3.11.2-6+deb12u8_arm64.deb"
download_deb libpython3.11-minimal_3.11.2-6+deb12u8_arm64.deb \
  "$DEBIAN_MIRROR/pool/main/p/python3.11/libpython3.11-minimal_3.11.2-6+deb12u8_arm64.deb"
download_deb libpython3.11_3.11.2-6+deb12u8_arm64.deb \
  "$DEBIAN_MIRROR/pool/main/p/python3.11/libpython3.11_3.11.2-6+deb12u8_arm64.deb"
download_deb zlib1g_1.2.13.dfsg-1_arm64.deb \
  "$DEBIAN_MIRROR/pool/main/z/zlib/zlib1g_1.2.13.dfsg-1_arm64.deb"

cat > "$deb_dir/SHA256SUMS" <<'EOF'
8d20bfd061845bda0321d01accd6f8386ead5b1d7250a585d12b8d5fb1408ffa  libexpat1_2.2.10-2+deb11u5_arm64.deb
454a191a37dd86674c309691904be69d499f060e643c1f8efc8b82078967cd48  libpython3.11-dev_3.11.2-6+deb12u8_arm64.deb
c48bac178c0fc43a2bf8ace784c762b5ee83e2b981894a991dc3ccfd3ec7cd4b  libpython3.11-minimal_3.11.2-6+deb12u8_arm64.deb
124978ff6bdfb972b5ab4eb44899fde190d3e651fdf941d141fd1b5a68bedc80  libpython3.11_3.11.2-6+deb12u8_arm64.deb
52b8b8a145bbe1956bba82034f77022cbef0c3d0885c9e32d9817a7932fe1913  zlib1g_1.2.13.dfsg-1_arm64.deb
EOF
(cd "$deb_dir" && sha256sum -c SHA256SUMS)

for deb in "$deb_dir"/*.deb; do
  dpkg-deb -x "$deb" "$arm64_deps"
done

printf '==> installing and building STruCpp\n'
(
  cd "$strucpp_dir"
  npm ci --ignore-scripts --no-audit --no-fund
  npm run build
)

[ -f "$strucpp_dir/dist/node/cli.js" ] ||
  fail "STruCpp build did not produce dist/node/cli.js"
[ -d "$strucpp_dir/src/runtime/include" ] ||
  fail "STruCpp runtime headers are missing"

printf 'OPENPLC_SRC=%s\n' "$openplc_dir"
printf 'STRUCPP_SRC=%s\n' "$strucpp_dir"
printf 'ARM64_DEPS=%s\n' "$arm64_deps"
