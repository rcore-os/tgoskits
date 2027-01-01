#!/usr/bin/env bash
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
arch="${STARRY_ARCH:-x86_64}"

if [[ -z "$overlay_dir" ]]; then
    echo "error: STARRY_OVERLAY_DIR is required" >&2
    exit 1
fi

case "$arch" in
    x86_64|aarch64|riscv64) ;;
    *)
        echo "error: unsupported STARRY_ARCH: $arch (expected x86_64, aarch64, or riscv64)" >&2
        exit 1
        ;;
esac

for tool in cmake sha256sum tar install awk mktemp; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "error: missing required host tool: $tool" >&2
        exit 1
    fi
done
if ! command -v curl >/dev/null 2>&1 && ! command -v wget >/dev/null 2>&1; then
    echo "error: missing required host download tool: curl or wget" >&2
    exit 1
fi

llama_version="${LLAMA_VERSION:-b5092}"
llama_src_url="${LLAMA_SRC_URL:-https://github.com/ggml-org/llama.cpp/archive/refs/tags/${llama_version}.tar.gz}"
llama_src_sha256="${LLAMA_SRC_SHA256:-d5a49636319a5399a53b2429f06cd6e28032da8af3531a52b8088e4f72dabbf9}"

llama_model_url="${LLAMA_MODEL_URL:-https://huggingface.co/bartowski/SmolLM2-135M-Instruct-GGUF/resolve/main/SmolLM2-135M-Instruct-Q4_0.gguf}"
llama_model_sha256="${LLAMA_MODEL_SHA256:-bcc3af2849ad6095af57e9b5cd43775256efdc66e306acb529172f92d0c04b03}"

llama_tiny_model_url="${LLAMA_TINY_MODEL_URL:-https://huggingface.co/ggml-org/tiny-llamas/resolve/main/stories260K.gguf}"
llama_tiny_model_sha256="${LLAMA_TINY_MODEL_SHA256:-047bf46455a544931cff6fef14d7910154c56afbc23ab1c5e56a72e69912c04b}"

# Validate source identity before any cache lookup.
if [[ -z "${LLAMA_BIN_DIR:-}" ]]; then
    if [[ "$llama_version" != "b5092" && -z "${LLAMA_SRC_SHA256:-}" ]]; then
        echo "error: LLAMA_SRC_SHA256 is required when overriding LLAMA_VERSION ($llama_version)" >&2
        exit 1
    fi
    if [[ -z "$llama_src_sha256" ]]; then
        echo "error: LLAMA_SRC_SHA256 must not be empty" >&2
        exit 1
    fi
    if [[ ! "$llama_src_sha256" =~ ^[0-9a-fA-F]{64}$ ]]; then
        echo "error: invalid LLAMA_SRC_SHA256: $llama_src_sha256" >&2
        exit 1
    fi
    llama_src_sha256="${llama_src_sha256,,}"
fi

cache_dir="${LLAMA_CACHE_DIR:-$workspace/target/llama-cpp-cache}"
mkdir -p "$cache_dir"
work_tmp="$(mktemp -d "$cache_dir/.tmp.XXXXXX")"

cleanup() {
    local saved_rc=$?
    rm -rf "$work_tmp"
    return "$saved_rc"
}
trap cleanup EXIT INT TERM

required_bins=(llama-cli llama-server llama-embedding)

resolved_musl_cc=""
resolved_musl_cxx=""
resolved_bin_dir=""

verify_sha256() {
    local file="$1"
    local expected="$2"
    if [[ -z "$expected" ]]; then
        echo "error: missing expected sha256 checksum for $file" >&2
        return 1
    fi
    local actual
    if ! actual="$(sha256sum "$file" | awk '{print $1}')"; then
        echo "error: failed to compute sha256 for $file" >&2
        return 1
    fi
    if [[ "$actual" != "$expected" ]]; then
        echo "error: sha256 mismatch for $file: expected $expected, got $actual" >&2
        return 1
    fi
    return 0
}

all_bins_executable() {
    local dir="$1"
    local bin_name
    for bin_name in "${required_bins[@]}"; do
        if [[ ! -x "$dir/$bin_name" ]]; then
            return 1
        fi
    done
    return 0
}

publish_dir_atomically() {
    local stage_dir="$1"
    local dest_dir="$2"
    local backup_dir="$work_tmp/backup-$(basename "$dest_dir")-$$"
    local had_existing=0

    mkdir -p "$(dirname "$dest_dir")" || return 1
    rm -rf "$backup_dir" || return 1
    if [[ -e "$dest_dir" ]]; then
        mv -fT "$dest_dir" "$backup_dir" || return 1
        had_existing=1
    fi
    if ! mv -fT "$stage_dir" "$dest_dir"; then
        if [[ "$had_existing" -eq 1 && -e "$backup_dir" ]]; then
            mv -fT "$backup_dir" "$dest_dir" || true
        fi
        return 1
    fi
    if [[ "$had_existing" -eq 1 ]]; then
        rm -rf "$backup_dir" || true
    fi
    return 0
}

download_cached() {
    local url="$1"
    local dest="$2"
    local expected_sha="$3"

    if [[ -s "$dest" ]]; then
        if verify_sha256 "$dest" "$expected_sha" 2>/dev/null; then
            return 0
        fi
        echo "[llama-cpp] cached file checksum mismatch, re-downloading: $dest" >&2
        rm -f "$dest" || return 1
    fi

    mkdir -p "$(dirname "$dest")" || return 1
    local tmp="$work_tmp/$(basename "$dest").download"
    rm -f "$tmp" || return 1
    echo "[llama-cpp] downloading $url ..." >&2
    if command -v curl >/dev/null 2>&1; then
        curl -fSL --retry 3 -o "$tmp" "$url" || {
            rm -f "$tmp"
            return 1
        }
    elif [[ "$url" == file://* ]]; then
        cp -f "${url#file://}" "$tmp" || {
            rm -f "$tmp"
            return 1
        }
    else
        wget -O "$tmp" "$url" || {
            rm -f "$tmp"
            return 1
        }
    fi
    verify_sha256 "$tmp" "$expected_sha" || {
        rm -f "$tmp"
        return 1
    }
    mv -f "$tmp" "$dest" || {
        rm -f "$tmp"
        return 1
    }
    return 0
}

find_musl_toolchain() {
    local target_arch="$1"
    local prefix="${target_arch}-linux-musl"
    local cc_name="${prefix}-gcc"
    local cxx_name="${prefix}-g++"

    resolved_musl_cc=""
    resolved_musl_cxx=""

    if command -v "$cc_name" >/dev/null 2>&1 && command -v "$cxx_name" >/dev/null 2>&1; then
        resolved_musl_cc="$(command -v "$cc_name")" || return 1
        resolved_musl_cxx="$(command -v "$cxx_name")" || return 1
        return 0
    fi

    local tc_sha="${LLAMA_MUSL_TOOLCHAIN_SHA256:-}"
    if [[ -z "$tc_sha" ]]; then
        case "$target_arch" in
            x86_64)  tc_sha="c5d410d9f82a4f24c549fe5d24f988f85b2679b452413a9f7e5f7b956f2fe7ea" ;;
            aarch64) tc_sha="c909817856d6ceda86aa510894fa3527eac7989f0ef6e87b5721c58737a06c38" ;;
            riscv64) tc_sha="db0bc413bd4a93f2012cc74b9ba0c4af29d8bc18b88e9c61998738ccb918604b" ;;
        esac
    fi
    tc_sha="${tc_sha,,}"

    local tc_root="$cache_dir/toolchains"
    local tc_key="${prefix}-cross-${tc_sha:0:16}"
    local tc_dir="$tc_root/$tc_key"
    local tc_tgz="$tc_root/${tc_key}.tgz"

    local candidate
    for candidate in \
        "/opt/${prefix}-cross/bin" \
        "/usr/local/${prefix}-cross/bin" \
        "$tc_dir/bin"; do
        if [[ -x "$candidate/$cc_name" && -x "$candidate/$cxx_name" ]]; then
            resolved_musl_cc="$candidate/$cc_name"
            resolved_musl_cxx="$candidate/$cxx_name"
            return 0
        fi
    done

    local tc_url="https://github.com/arceos-org/setup-musl/releases/download/prebuilt/${prefix}-cross.tgz"
    mkdir -p "$tc_root" || return 1
    download_cached "$tc_url" "$tc_tgz" "$tc_sha" || return 1

    local tc_stage="$work_tmp/tc-${tc_key}"
    rm -rf "$tc_stage" || return 1
    mkdir -p "$tc_stage" || return 1
    tar -xzf "$tc_tgz" -C "$tc_stage" || return 1
    if [[ ! -x "$tc_stage/${prefix}-cross/bin/$cc_name" || ! -x "$tc_stage/${prefix}-cross/bin/$cxx_name" ]]; then
        echo "error: extracted toolchain missing $cc_name or $cxx_name" >&2
        return 1
    fi
    publish_dir_atomically "$tc_stage/${prefix}-cross" "$tc_dir" || return 1
    resolved_musl_cc="$tc_dir/bin/$cc_name"
    resolved_musl_cxx="$tc_dir/bin/$cxx_name"
    return 0
}

compute_build_key() {
    local cc="$1"
    local cxx="$2"
    shift 2
    local cc_sha cxx_sha
    cc_sha="$(sha256sum "$cc" | awk '{print $1}')" || return 1
    cxx_sha="$(sha256sum "$cxx" | awk '{print $1}')" || return 1
    {
        printf 'version=%s\n' "$llama_version"
        printf 'src_sha256=%s\n' "$llama_src_sha256"
        printf 'arch=%s\n' "$arch"
        printf 'cc=%s:%s\n' "$cc" "$cc_sha"
        printf 'cxx=%s:%s\n' "$cxx" "$cxx_sha"
        printf 'flag=%s\n' "$@"
    } | sha256sum | awk '{print $1}'
}

build_binaries() {
    resolved_bin_dir=""

    find_musl_toolchain "$arch" || return 1

    local -a cmake_common_flags=(
        -DCMAKE_SYSTEM_NAME=Linux
        -DCMAKE_SYSTEM_PROCESSOR="$arch"
        -DCMAKE_BUILD_TYPE=Release
        -DBUILD_SHARED_LIBS=OFF
        -DLLAMA_CURL=OFF
        -DLLAMA_BUILD_TESTS=OFF
        -DLLAMA_BUILD_EXAMPLES=ON
        -DLLAMA_BUILD_SERVER=ON
        -DGGML_OPENMP=OFF
        -DGGML_NATIVE=OFF
    )
    local -a cmake_arch_flags=()
    case "$arch" in
        x86_64)
            cmake_arch_flags=(
                -DGGML_SSE42=ON
                -DGGML_AVX=OFF
                -DGGML_AVX2=OFF
                -DGGML_FMA=OFF
                -DGGML_F16C=OFF
                -DGGML_BMI2=OFF
                -DCMAKE_EXE_LINKER_FLAGS="-static -static-libgcc -static-libstdc++"
            )
            ;;
        aarch64)
            cmake_arch_flags=(
                -DGGML_SSE42=OFF
                -DGGML_AVX=OFF
                -DGGML_AVX2=OFF
                -DGGML_FMA=OFF
                -DGGML_F16C=OFF
                -DGGML_BMI2=OFF
                -DCMAKE_EXE_LINKER_FLAGS="-static -static-libgcc -static-libstdc++"
            )
            ;;
        riscv64)
            cmake_arch_flags=(
                -DGGML_SSE42=OFF
                -DGGML_AVX=OFF
                -DGGML_AVX2=OFF
                -DGGML_FMA=OFF
                -DGGML_F16C=OFF
                -DGGML_BMI2=OFF
                -DGGML_RVV=OFF
                -DCMAKE_EXE_LINKER_FLAGS="-static -static-libgcc -static-libstdc++ -no-pie"
            )
            ;;
    esac

    local build_key
    build_key="$(compute_build_key "$resolved_musl_cc" "$resolved_musl_cxx" "${cmake_common_flags[@]}" "${cmake_arch_flags[@]}")" || return 1
    if [[ ! "$build_key" =~ ^[0-9a-f]{64}$ ]]; then
        echo "error: failed to compute build cache key" >&2
        return 1
    fi

    local src_id="src-${llama_version}-${llama_src_sha256}"
    local src_tgz="$cache_dir/${src_id}.tar.gz"
    local src_dir="$cache_dir/${src_id}"
    local bin_cache_dir="$cache_dir/bins/${arch}-${llama_version}-${build_key:0:16}"

    if all_bins_executable "$bin_cache_dir"; then
        echo "[llama-cpp] reusing cached static binaries in $bin_cache_dir" >&2
        resolved_bin_dir="$bin_cache_dir"
        return 0
    fi

    download_cached "$llama_src_url" "$src_tgz" "$llama_src_sha256" || return 1

    if [[ ! -f "$src_dir/CMakeLists.txt" ]]; then
        local src_stage="$work_tmp/${src_id}"
        rm -rf "$src_stage" || return 1
        mkdir -p "$src_stage" || return 1
        tar -xzf "$src_tgz" --strip-components=1 -C "$src_stage" || return 1
        if [[ ! -f "$src_stage/CMakeLists.txt" ]]; then
            echo "error: extracted source missing CMakeLists.txt: $src_tgz" >&2
            return 1
        fi
        publish_dir_atomically "$src_stage" "$src_dir" || return 1
    fi

    local -a generator_args=()
    if command -v ninja >/dev/null 2>&1; then
        generator_args=(-G Ninja)
    fi

    local build_stage="$work_tmp/build-${arch}-${llama_version}-${build_key:0:16}"
    rm -rf "$build_stage" || return 1

    echo "[llama-cpp] building ${llama_version} (${llama_src_sha256:0:12}) for ${arch} using ${resolved_musl_cxx} ..." >&2
    cmake -S "$src_dir" -B "$build_stage" "${generator_args[@]}" \
        -DCMAKE_C_COMPILER="$resolved_musl_cc" \
        -DCMAKE_CXX_COMPILER="$resolved_musl_cxx" \
        "${cmake_common_flags[@]}" \
        "${cmake_arch_flags[@]}" >&2 || return 1

    local jobs=4
    if command -v nproc >/dev/null 2>&1; then
        jobs="$(nproc)"
    fi
    cmake --build "$build_stage" --target llama-cli llama-server llama-embedding -j"$jobs" >&2 || return 1

    local publish_stage="$work_tmp/publish-${arch}-${llama_version}-${build_key:0:16}"
    rm -rf "$publish_stage" || return 1
    mkdir -p "$publish_stage" || return 1

    local bin_name
    for bin_name in "${required_bins[@]}"; do
        if [[ ! -x "$build_stage/bin/$bin_name" ]]; then
            echo "error: build succeeded without producing executable $bin_name" >&2
            return 1
        fi
        install -Dm0755 "$build_stage/bin/$bin_name" "$publish_stage/$bin_name" || return 1
    done

    publish_dir_atomically "$publish_stage" "$bin_cache_dir" || return 1
    resolved_bin_dir="$bin_cache_dir"
    return 0
}

if [[ -n "${LLAMA_BIN_DIR:-}" ]]; then
    resolved_bin_dir="$LLAMA_BIN_DIR"
else
    build_binaries || exit 1
fi

if [[ -n "${LLAMA_MODEL_PATH:-}" ]]; then
    main_model="$LLAMA_MODEL_PATH"
else
    main_model="$cache_dir/SmolLM2-135M-Instruct-Q4_0.gguf"
    download_cached "$llama_model_url" "$main_model" "$llama_model_sha256" || exit 1
fi

if [[ -n "${LLAMA_TINY_MODEL_PATH:-}" ]]; then
    tiny_model="$LLAMA_TINY_MODEL_PATH"
else
    tiny_model="$cache_dir/stories260K.gguf"
    download_cached "$llama_tiny_model_url" "$tiny_model" "$llama_tiny_model_sha256" || exit 1
fi

for bin_name in "${required_bins[@]}"; do
    [[ -x "$resolved_bin_dir/$bin_name" ]] || { echo "error: missing required binary $resolved_bin_dir/$bin_name" >&2; exit 1; }
done
[[ -f "$main_model" ]] || { echo "error: missing main model $main_model" >&2; exit 1; }
[[ -f "$tiny_model" ]] || { echo "error: missing tiny model $tiny_model" >&2; exit 1; }

for bin_name in "${required_bins[@]}"; do
    install -Dm0755 "$resolved_bin_dir/$bin_name" "$overlay_dir/opt/llama/$bin_name"
done
install -Dm0644 "$main_model" "$overlay_dir/opt/llama/tiny-llm-q4_0.gguf"
install -Dm0644 "$tiny_model" "$overlay_dir/opt/llama/stories260K.gguf"
install -Dm0755 "$app_dir/llama-cpp-test.sh" "$overlay_dir/usr/bin/llama-cpp-test.sh"

echo "[llama-cpp] overlay ready in $overlay_dir"
