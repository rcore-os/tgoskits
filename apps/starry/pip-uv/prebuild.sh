#!/usr/bin/env bash
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
arch="${STARRY_ARCH:-x86_64}"
base_rootfs="${STARRY_ROOTFS:-${STARRY_BASE_ROOTFS:-}}"
staging_root="${STARRY_STAGING_ROOT:-}"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
workspace="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}"
apk_cache="$workspace/target/pip-uv-apk-cache"

# Asset locations. Missing pip/uv wheels are downloaded from their pinned sources.
# Override via env if the assets live elsewhere.
#   PIPUV_DOWNLOAD_DIR : per-arch uv binaries and loongarch64 libbz2 apk (download/pip-uv/)
#   PIPUV_WHEELS_DIR   : offline build-backend wheels (setuptools/wheel/packaging/six/pip)
pipuv_download_dir="${PIPUV_DOWNLOAD_DIR:-$HOME/rcore/download/pip-uv}"
pipuv_wheels_dir="${PIPUV_WHEELS_DIR:-$HOME/rcore/pipuv-work/offline-wheels}"

# 固定的资产版本与 SHA-256；uv 版本必须与 test_pipuv.sh 中的检查保持一致。
# PyPI 哈希来自发布元数据，uv tarball 哈希来自 astral-sh 发布的 .sha256 文件，
# 两个 Alpine apk 哈希为按 Alpine v3.24 当前修订版固定（修订号升级时需同步更新）。
UV_VERSION="0.11.19"
UV_LOONGARCH_APK_VERSION="0.11.19-r2"
UV_LOONGARCH_APK_SHA256="e26d81811ea1dee69892abaeb553254a214f80022a2423a9614e1eae1f788989"
LIBBZ2_LOONGARCH_APK_VERSION="1.0.8-r6"
LIBBZ2_LOONGARCH_APK_SHA256="8e475780ed57f81d63b50ca8d8aba6524f154ccd41dd2195ad45d8dbc5fe5f09"

uv_tarball_sha256() {
    case "$1" in
        x86_64-unknown-linux-musl)    printf '%s\n' "c4c0d0a383413261af5f0f0743e1292f4aafbe907987ed83bd0ac66f0a3d7e20" ;;
        aarch64-unknown-linux-musl)   printf '%s\n' "767629b64cdf078c32e42819db28d5ca868b8dc7e3a879967fadc3e4f7f66be3" ;;
        riscv64gc-unknown-linux-musl) printf '%s\n' "184232b4e0de4d6a674d57b1d6d8c39a3c5a5dbc27f95ed972c46974d21b0115" ;;
        *) echo "error: no pinned SHA-256 for uv triple $1" >&2; return 1 ;;
    esac
}

wheel_sha256() {
    case "$1" in
        pip-26.1.2)       printf '%s\n' "382ff9f685ee3bc25864f820aa50505825f10f5458ffff07e30a6d96e5715cab" ;;
        setuptools-82.0.1) printf '%s\n' "a59e362652f08dcd477c78bb6e7bd9d80a7995bc73ce773050228a348ce2e5bb" ;;
        wheel-0.47.0)     printf '%s\n' "212281cab4dff978f6cedd499cd893e1f620791ca6ff7107cf270781e587eced" ;;
        packaging-26.4)   printf '%s\n' "81383611a09c1bc0b08b76e0fd5829d7c6824c65b27a6aee339da133f4233ea2" ;;
        six-1.17.0)       printf '%s\n' "4721f391ed90541fddacab5acf947aa0d3dc7d27b2e1e8eda2be8970586c3274" ;;
        *) echo "error: no pinned SHA-256 for wheel $1" >&2; return 1 ;;
    esac
}

# 校验文件 SHA-256，不匹配时输出错误并返回非零。
verify_sha256() {
    local path="$1" expected="$2" actual _
    read -r actual _ < <(sha256sum < "$path") || return 1
    if [[ "$actual" != "$expected" ]]; then
        echo "error: SHA-256 mismatch for $path" >&2
        echo "  expected: $expected" >&2
        echo "  actual:   $actual" >&2
        return 1
    fi
}

# 去除首尾空白字符，语义对齐 apk.rs 的 str::trim（POSIX 空白类）。
trim_whitespace() {
    local value="$1"
    value="${value#"${value%%[![:space:]]*}"}"
    value="${value%"${value##*[![:space:]]}"}"
    printf '%s' "$value"
}

# 解析 Alpine 镜像基地址，与 axbuild 的 apk 区域机制（scripts/axbuild/src/starry/apk.rs）
# 保持一致，优先级从高到低：PIPUV_APK_MIRROR（本应用单独覆盖）、STARRY_APK_MIRROR、
# STARRY_APK_REGION 区域表（china/cn、local/lan、us/usa）、默认 dl-cdn。
# 非法的 STARRY_APK_REGION 与 apk.rs 一样直接报错，不静默回退。
alpine_mirror_base() {
    # 与 apk.rs 一致：只要 STARRY_APK_REGION 设置了非空值就先验证（大小写不敏感），
    # 非法值无论是否配置了显式镜像都报错；空白值视为未设置。
    local region mirror
    region="$(trim_whitespace "${STARRY_APK_REGION:-}")"
    if [[ -n "$region" ]]; then
        region="${region,,}"
        case "$region" in
            china|cn|local|lan|us|usa) ;;
            *)
                echo "error: unsupported STARRY_APK_REGION: ${STARRY_APK_REGION}; supported values: china, cn, local, lan, us, usa" >&2
                return 1
                ;;
        esac
    fi

    for mirror in "${PIPUV_APK_MIRROR:-}" "${STARRY_APK_MIRROR:-}"; do
        mirror="$(trim_whitespace "$mirror")"
        [[ -n "$mirror" ]] || continue
        while [[ "$mirror" == */ ]]; do mirror="${mirror%/}"; done
        if [[ ! "$mirror" =~ ^https?://[^/?#[:space:]]+(/[^?#[:space:]]*)?$ ]]; then
            echo "error: invalid Alpine APK mirror base: $mirror (expected an HTTP(S) URL without query or fragment)" >&2
            return 1
        fi
        printf '%s\n' "$mirror"
        return 0
    done

    case "${region:-us}" in
        china|cn)  printf '%s\n' "https://mirrors.cernet.edu.cn/alpine" ;;
        local|lan) printf '%s\n' "http://192.168.1.2:3143/alpine" ;;
        us|usa)    printf '%s\n' "https://dl-cdn.alpinelinux.org/alpine" ;;
    esac
}

rewrite_apk_repositories() {
    local mirror="$1"
    python3 - "$staging_root/etc/apk/repositories" "$mirror" <<'PY'
import os
from pathlib import Path
import re
import sys

path = Path(sys.argv[1])
mirror = sys.argv[2]
explicit = any(os.environ.get(name, "").strip() for name in (
    "PIPUV_APK_MIRROR", "STARRY_APK_MIRROR", "STARRY_APK_REGION",
))
repository = re.compile(
    r"(?P<tag>@\S+[ \t]+)?https?://[^/\s]+/"
    r"(?:\S*/)?(?P<suffix>(?:v[0-9]+\.[0-9]+|edge|latest-stable)/"
    r"(?P<repo>main|community|testing))(?P<tail>/?(?:[ \t]+#.*)?)"
)
lines = []
found_main = False
for line in path.read_bytes().decode().splitlines(keepends=True):
    stripped = line.strip()
    match = repository.fullmatch(stripped)
    if not match:
        lines.append(line)
        continue
    tag = match["tag"] or ""
    found_main |= not tag and match["repo"] == "main"
    leading = line[: len(line) - len(line.lstrip())]
    trailing = line[len(line.rstrip()) :]
    lines.append(f"{leading}{tag}{mirror}/{match['suffix']}{match['tail']}{trailing}")
if explicit and not found_main:
    raise SystemExit(f"error: cannot apply Alpine APK mirror: no recognized untagged main repository in {path}")
path.write_bytes("".join(lines).encode())
PY
}

require_env() {
    local name="$1"
    local value="$2"
    if [[ -z "$value" ]]; then
        echo "error: $name is required" >&2
        exit 1
    fi
}

# First path matching a glob, or empty. Runs in the caller's `$(...)` subshell so
# `nullglob` does not leak, and returns 0 even on no-match — so a missing asset
# under `set -euo pipefail` does not abort the script before the explicit
# "error: missing ..." check below can print a clear, locatable message.
first_glob() {
    local pattern="$1" matches
    shopt -s nullglob
    # shellcheck disable=SC2206  # intentional word-split + glob of the pattern
    matches=($pattern)
    [[ ${#matches[@]} -gt 0 ]] && printf '%s\n' "${matches[0]}"
    return 0
}

qemu_runner_candidates() {
    case "$arch" in
        aarch64)     printf '%s\n' qemu-aarch64-static qemu-aarch64 ;;
        riscv64)     printf '%s\n' qemu-riscv64-static qemu-riscv64 ;;
        x86_64)      printf '%s\n' qemu-x86_64-static qemu-x86_64 ;;
        loongarch64) printf '%s\n' qemu-loongarch64-static qemu-loongarch64 ;;
        *)           echo "error: unsupported arch: $arch" >&2; exit 1 ;;
    esac
}

find_qemu_runner() {
    local candidate
    while IFS= read -r candidate; do
        if command -v "$candidate" >/dev/null 2>&1; then
            command -v "$candidate"
            return 0
        fi
    done < <(qemu_runner_candidates)

    echo "error: missing qemu-user runner for arch $arch; tried: $(qemu_runner_candidates | paste -sd ', ' -)" >&2
    exit 1
}

ensure_host_packages() {
    local missing=()

    command -v debugfs >/dev/null 2>&1 || missing+=(e2fsprogs)
    command -v install >/dev/null 2>&1 || missing+=(coreutils)
    command -v sha256sum >/dev/null 2>&1 || missing+=(coreutils)
    command -v readelf >/dev/null 2>&1 || missing+=(binutils)
    command -v tar >/dev/null 2>&1 || missing+=(tar)
    # 检查是否有Python3
    command -v python3 >/dev/null 2>&1 || missing+=(python3)

    if [[ ${#missing[@]} -eq 0 ]]; then
        return
    fi

    if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
        echo "error: missing host dependencies in prepared container: ${missing[*]}" >&2
        exit 1
    fi

    if ! command -v apt-get >/dev/null 2>&1; then
        echo "error: missing required host packages and apt-get is unavailable: ${missing[*]}" >&2
        exit 1
    fi

    echo "installing missing host packages: ${missing[*]}"
    apt-get update
    apt-get install -y --no-install-recommends "${missing[@]}"
}

extract_base_rootfs() {
    debugfs -R "rdump / $staging_root" "$base_rootfs" >/dev/null
}

install_python_packages() {
    local qemu_runner mirror_base
    qemu_runner="$(find_qemu_runner)"
    mirror_base="$(alpine_mirror_base)" || return 1
    rewrite_apk_repositories "$mirror_base" || return 1

    # Copy host DNS config so apk can resolve hostnames inside qemu-user.
    if [[ -f /etc/resolv.conf ]]; then
        cp /etc/resolv.conf "$staging_root/etc/resolv.conf"
    fi

    mkdir -p "$apk_cache"
    echo "[pip-uv prebuild] installing python3 via qemu-user apk..."
    QEMU_LD_PREFIX="$staging_root" \
    LD_LIBRARY_PATH="$staging_root/lib:$staging_root/usr/lib" \
        "$qemu_runner" -L "$staging_root" \
            "$staging_root/sbin/apk" \
            --root "$staging_root" \
            --repositories-file "$staging_root/etc/apk/repositories" \
            --keys-dir "$staging_root/etc/apk/keys" \
            --cache-dir "$apk_cache" \
            --update-cache \
            --no-progress \
            --no-scripts \
            add python3
}

copy_file_to_overlay() {
    local guest_path="$1"
    local mode="$2"
    local source="$staging_root${guest_path}"
    local target="$overlay_dir${guest_path}"

    if [[ ! -e "$source" ]]; then
        echo "error: missing guest file after package install: $guest_path" >&2
        exit 1
    fi

    if [[ -L "$source" ]]; then
        source="$(readlink -f "$source")"
    fi

    install -Dm"$mode" "$source" "$target"
}

find_library_path() {
    local library="$1"
    local dir

    for dir in lib usr/lib usr/local/lib; do
        if [[ -e "$staging_root/$dir/$library" ]]; then
            printf '/%s/%s\n' "$dir" "$library"
            return 0
        fi
    done

    return 1
}

copy_runtime_dependencies() {
    local pending=("$@")
    local seen=" "
    local guest_path library

    while [[ ${#pending[@]} -gt 0 ]]; do
        guest_path="${pending[0]}"
        pending=("${pending[@]:1}")

        if [[ "$seen" == *" $guest_path "* ]]; then
            continue
        fi
        seen+="$guest_path "

        while IFS= read -r library; do
            local library_path
            if ! library_path="$(find_library_path "$library")"; then
                # staging_root 是基础 rootfs 解压加 apk 安装的超集，这里找不到的库
                # guest 里同样没有，运行时必然加载失败，因此必须显式告警。
                echo "[pip-uv prebuild] warning: DT_NEEDED library $library (needed by $guest_path) not found in staging root" >&2
                continue
            fi
            copy_file_to_overlay "$library_path" 0644
            pending+=("$library_path")
        done < <(
            # readelf localizes "Shared library", so force C output for sed parsing.
            LC_ALL=C readelf -d "$staging_root$guest_path" 2>/dev/null |
                sed -n 's/.*Shared library: \[\(.*\)\].*/\1/p'
        )
    done
}

# Resolve the offline uv binary for this arch and stage it into a temp file.
# x86_64/aarch64/riscv64: astral-sh static-musl release tarballs.
# loongarch64: 固定版本的 Alpine v3.24 community apk（astral-sh 不提供 loong 二进制）。
extract_uv_binary() {
    local out="$1" uv_triple archive tmpd found

    case "$arch" in
        x86_64)  uv_triple="x86_64-unknown-linux-musl" ;;
        aarch64) uv_triple="aarch64-unknown-linux-musl" ;;
        riscv64) uv_triple="riscv64gc-unknown-linux-musl" ;;  # NOTE: riscv64 -> riscv64gc
        loongarch64) uv_triple="" ;;
        *) echo "error: unsupported arch for uv: $arch" >&2; exit 1 ;;
    esac

    if [[ "$arch" == "loongarch64" ]]; then
        # Alpine apk is a gzip tar; uv lives at usr/bin/uv.
        archive="$(ensure_alpine_apk community uv uv-loongarch64 "$UV_LOONGARCH_APK_VERSION" "$UV_LOONGARCH_APK_SHA256")" || return 1
    else
        archive="$asset_dir/uv-$uv_triple.tar.gz"
        local cache="$pipuv_download_dir/uv-${UV_VERSION}-$uv_triple.tar.gz"
        local tgz_sha256
        tgz_sha256="$(uv_tarball_sha256 "$uv_triple")" || return 1
        stage_cached_asset "$cache" "$archive" "$tgz_sha256" \
            "$pipuv_download_dir/uv-$uv_triple.tar.gz" download_url \
            "https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/uv-$uv_triple.tar.gz" || return 1
    fi

    tmpd="$(mktemp -d "$asset_dir/extract.XXXXXX")" || return 1
    tar -xzf "$archive" -C "$tmpd" || return 1
    found="$(find "$tmpd" -type f -name uv -print -quit)" || return 1
    [[ -n "$found" ]] || { echo "error: uv not found inside $archive" >&2; return 1; }
    install -m0755 "$found" "$out" || return 1
    [[ -s "$out" ]] || { echo "error: extracted uv binary is empty for $arch" >&2; return 1; }
}

publish_asset_cache() {
    local path="$1" cache="$2" temporary
    mkdir -p -- "$(dirname -- "$cache")" || return 1
    temporary="$(mktemp -- "${cache}.tmp.XXXXXX")" || return 1
    if ! cp -- "$path" "$temporary" || ! mv -fT -- "$temporary" "$cache"; then
        rm -f -- "$temporary"
        return 1
    fi
}

# Verify the private file that this build will consume, not the shared cache path.
stage_cached_asset() {
    local cache="$1" path="$2" expected="$3" legacy="$4" candidate
    shift 4
    for candidate in "$cache" "$legacy"; do
        [[ -f "$candidate" ]] || continue
        if cp -- "$candidate" "$path" && verify_sha256 "$path" "$expected"; then
            if [[ "$candidate" == "$cache" ]]; then
                return 0
            fi
            if ! publish_asset_cache "$path" "$cache"; then
                echo "[pip-uv prebuild] warning: could not migrate verified cache file $candidate to $cache" >&2
            fi
            return 0
        fi
        echo "[pip-uv prebuild] ignoring invalid cache file $candidate" >&2
        rm -f -- "$path" || return 1
    done
    "$@" "$path" || return 1
    verify_sha256 "$path" "$expected" || return 1
    publish_asset_cache "$path" "$cache"
}

download_url() {
    local url="$1"
    local path="$2"
    python3 - "$url" "$path" <<'PY'
import shutil
import sys
import urllib.request

url, path = sys.argv[1:]
try:
    with urllib.request.urlopen(url, timeout=60) as response, open(path, "wb") as output:
        shutil.copyfileobj(response, output)
except Exception as error:
    print(f"error: failed to download {url}: {error}", file=sys.stderr)
    raise SystemExit(1)
PY
}

ensure_pypi_wheel() {
    local package="$1" version="$2" tag="${3:-py3}"
    local filename="${package}-${version}-${tag}-none-any.whl"
    local path="$asset_dir/$filename" expected
    expected="$(wheel_sha256 "${package}-${version}")" || return 1
    stage_cached_asset "$pipuv_wheels_dir/$filename" "$path" "$expected" "" \
        download_pypi_wheel "$package" "$version" "$tag" "$expected" || return 1
    printf '%s\n' "$path"
}

download_pypi_wheel() {
    echo "[pip-uv prebuild] downloading $(basename "$5") from PyPI..." >&2
    python3 - "$@" <<'PY'
import json
import shutil
import sys
import urllib.request

package, version, tag, expected, path = sys.argv[1:]
filename = f"{package}-{version}-{tag}-none-any.whl"
metadata_url = f"https://pypi.org/pypi/{package}/{version}/json"
try:
    with urllib.request.urlopen(metadata_url, timeout=30) as response:
        metadata = json.load(response)
    release = next(item for item in metadata["urls"] if item["filename"] == filename)
    if release["digests"]["sha256"] != expected:
        raise ValueError("PyPI metadata does not match the pinned SHA-256")
    with urllib.request.urlopen(release["url"], timeout=60) as response, open(path, "wb") as output:
        shutil.copyfileobj(response, output)
except Exception as error:
    print(f"error: failed to download {filename}: {error}", file=sys.stderr)
    raise SystemExit(1)
PY
}

# 通过 Alpine v3.24 仓库的 APKINDEX 确认精确版本仍然存在后下载 apk。
# 版本与 SHA-256 都固定：缓存命中时校验哈希直接复用；APKINDEX 中版本消失
# （Alpine 升级或下架）时在构建期给出明确错误，而不是静默产出与
# test_pipuv.sh 版本检查不符的 guest。
ensure_alpine_apk() {
    local repo="$1" package="$2" cache_prefix="$3" expected_version="$4" expected_sha256="$5"
    local filename="${cache_prefix}-${expected_version}.apk" path
    path="$asset_dir/$filename"
    stage_cached_asset "$pipuv_download_dir/$filename" "$path" "$expected_sha256" "" \
        download_alpine_apk "$repo" "$package" "$expected_version" || return 1
    printf '%s\n' "$path"
}

download_alpine_apk() {
    local repo="$1" package="$2" expected_version="$3" path="$4"
    local mirror_base base_url
    mirror_base="$(alpine_mirror_base)" || return 1
    base_url="${mirror_base}/v3.24/${repo}/loongarch64"
    python3 - "${base_url}/APKINDEX.tar.gz" "$package" "$expected_version" <<'PY' || return 1
import io
import sys
import tarfile
import urllib.request

index_url, package, expected = sys.argv[1:]
try:
    with urllib.request.urlopen(index_url, timeout=60) as response:
        data = response.read()
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        apkindex = archive.extractfile("APKINDEX").read().decode()
except Exception as error:
    print(f"error: failed to read {index_url}: {error}", file=sys.stderr)
    raise SystemExit(1)

for stanza in apkindex.split("\n\n"):
    fields = {}
    for line in stanza.strip().split("\n"):
        key, separator, value = line.partition(":")
        if separator:
            fields[key] = value
    if fields.get("P") == package:
        if fields.get("V") == expected:
            raise SystemExit(0)
        print(
            f"error: pinned {package} {expected} no longer in Alpine index"
            f" (current: {fields.get('V', 'none')}); update the pinned version"
            f" and SHA-256 in prebuild.sh together with test_pipuv.sh",
            file=sys.stderr,
        )
        raise SystemExit(1)

print(f"error: package {package} not found in {index_url}", file=sys.stderr)
raise SystemExit(1)
PY

    echo "[pip-uv prebuild] downloading ${package}-${expected_version}.apk from Alpine v3.24..." >&2
    download_url "${base_url}/${package}-${expected_version}.apk" "$path"
}

inject_offline_assets() (
    local asset_dir wheels_dst="$overlay_dir/opt/wheels"
    asset_dir="$(mktemp -d "$staging_root/.pip-uv-assets.XXXXXX")"
    trap 'rm -rf -- "$asset_dir"' EXIT
    mkdir -p "$wheels_dst"

    # 1) pip wheel (26.1.2) -> /opt/wheels and ensurepip bundled dir (for self-bootstrap)
    local pip_whl
    pip_whl="$(ensure_pypi_wheel pip 26.1.2)" || exit 1
    install -Dm0644 "$pip_whl" "$wheels_dst/$(basename "$pip_whl")"

    # Replace the ensurepip bundled pip wheel so the guest self-bootstraps pip 26.1.2.
    local pyver pydir
    pydir="$(first_glob "$staging_root/usr/lib/python3.[0-9]*")"
    pyver=""
    [[ -n "$pydir" ]] && pyver="$(basename "$pydir")"
    if [[ -n "$pyver" && -d "$staging_root/usr/lib/$pyver/ensurepip/_bundled" ]]; then
        # The stdlib was already copied into the overlay below; drop the stale wheel and add ours.
        mkdir -p "$overlay_dir/usr/lib/$pyver/ensurepip/_bundled"
        rm -f "$overlay_dir/usr/lib/$pyver/ensurepip/_bundled"/pip-*.whl
        install -Dm0644 "$pip_whl" "$overlay_dir/usr/lib/$pyver/ensurepip/_bundled/$(basename "$pip_whl")"
    fi

    # 2) Pinned build-backend wheels -> /opt/wheels.
    local spec package version tag wheel_path
    for spec in "setuptools 82.0.1" "wheel 0.47.0" "packaging 26.4" "six 1.17.0 py2.py3"; do
        read -r package version tag <<< "$spec"
        wheel_path="$(ensure_pypi_wheel "$package" "$version" "$tag")" || exit 1
        install -Dm0644 "$wheel_path" "$wheels_dst/$(basename "$wheel_path")"
    done

    # 3) per-arch uv binary -> /usr/local/bin/uv
    mkdir -p "$overlay_dir/usr/local/bin"
    extract_uv_binary "$overlay_dir/usr/local/bin/uv"

    # 3b) loongarch64 的 uv 是 Alpine v3.24 的*动态链接*构建（astral-sh 不提供
    # loong 静态二进制），运行时依赖 libbz2.so.1。libc.musl 与 libgcc_s.so.1 已在
    # loong 基础 rootfs 中，但 libbz2 不在——缺失时 `uv --version` 报
    # "Error loading shared library libbz2.so.1"。这里从固定版本的 Alpine apk
    # 提取 libbz2 注入 overlay。x86_64 / aarch64 / riscv64 用静态 musl uv，无需处理。
    if [[ "$arch" == "loongarch64" ]]; then
        local bz2_apk
        bz2_apk="$(ensure_alpine_apk main libbz2 libbz2-loongarch64 "$LIBBZ2_LOONGARCH_APK_VERSION" "$LIBBZ2_LOONGARCH_APK_SHA256")" || exit 1
        local bz2_tmp; bz2_tmp="$(mktemp -d "$asset_dir/extract.XXXXXX")"
        tar -xzf "$bz2_apk" -C "$bz2_tmp" || return 1
        mkdir -p "$overlay_dir/usr/lib"
        local bz2_staged=0
        while IFS= read -r so; do cp -a "$so" "$overlay_dir/usr/lib/"; bz2_staged=1; done \
            < <(find "$bz2_tmp" -name 'libbz2.so*')
        [[ "$bz2_staged" == 1 ]] || { echo "error: libbz2.so* not found inside $bz2_apk" >&2; exit 1; }
        rm -rf "$bz2_tmp"
        echo "[pip-uv prebuild] staged libbz2.so* into overlay for loongarch64 dynamic uv"
    fi
)

populate_overlay() {
    copy_file_to_overlay /usr/bin/python3 0755

    # Copy Python standard library (versioned dir, e.g. python3.14)
    local pyver pydir ext ext_paths=()
    pydir="$(first_glob "$staging_root/usr/lib/python3.[0-9]*")"
    pyver=""
    [[ -n "$pydir" ]] && pyver="$(basename "$pydir")"
    if [[ -n "$pyver" && -d "$staging_root/usr/lib/$pyver" ]]; then
        mkdir -p "$overlay_dir/usr/lib/$pyver"
        cp -a "$staging_root/usr/lib/$pyver/." "$overlay_dir/usr/lib/$pyver/"

        # 标准库里的 lib-dynload/*.so 是 Python 扩展模块，它们也会依赖外部共享库
        # （例如 pyexpat 依赖 libexpat.so.1）。这些 .so 是整目录复制进来的，不会
        # 自动经过 copy_runtime_dependencies() 的 DT_NEEDED 递归解析；如果不补这一步，
        # guest 会用到 base rootfs 中的旧版 libexpat 并报
        # "XML_GetCurrentColumnNumber64: symbol not found"。
        for ext in "$staging_root/usr/lib/$pyver/lib-dynload"/*.so; do
            [[ -e "$ext" ]] || continue
            ext_paths+=("/usr/lib/$pyver/lib-dynload/$(basename "$ext")")
        done
    fi

    # python3 与全部扩展模块合并为单次调用，公共依赖（libpython/libc.musl）只遍历一次。
    copy_runtime_dependencies /usr/bin/python3 "${ext_paths[@]}"

    # Copy any unversioned python3 site dir if present.
    if [[ -d "$staging_root/usr/lib/python3" ]]; then
        mkdir -p "$overlay_dir/usr/lib/python3"
        cp -a "$staging_root/usr/lib/python3/." "$overlay_dir/usr/lib/python3/"
    fi

    inject_offline_assets

    install -Dm0755 "$app_dir/test_pipuv.sh" "$overlay_dir/usr/bin/test_pipuv.sh"
}

require_env STARRY_ROOTFS "$base_rootfs"
require_env STARRY_STAGING_ROOT "$staging_root"
require_env STARRY_OVERLAY_DIR "$overlay_dir"

ensure_host_packages
extract_base_rootfs
install_python_packages
populate_overlay
