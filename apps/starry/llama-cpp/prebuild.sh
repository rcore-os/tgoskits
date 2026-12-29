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

for tool in cmake sha256sum tar install; do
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

cache_dir="${LLAMA_CACHE_DIR:-$workspace/target/llama-cpp-cache}"
mkdir -p "$cache_dir"
work_tmp="$(mktemp -d "$cache_dir/.tmp.XXXXXX")"

cleanup() {
    local saved_rc=$?
    rm -rf "$work_tmp"
    return "$saved_rc"
}
trap cleanup EXIT INT TERM

verify_sha256() {
    local file="$1"
    local expected="$2"
    if [[ -z "$expected" ]]; then
        echo "error: missing expected sha256 checksum for $file" >&2
        return 1
    fi
    local actual
    actual="$(sha256sum "$file" | awk '{print $1}')"
    if [[ "$actual" != "$expected" ]]; then
        echo "error: sha256 mismatch for $file: expected $expected, got $actual" >&2
        return 1
    fi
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
        rm -f "$dest"
    fi

    local tmp="$work_tmp/$(basename "$dest").download"
    rm -f "$tmp"
    echo "[llama-cpp] downloading $url ..." >&2
    if command -v curl >/dev/null 2>&1; then
        curl -fSL --retry 3 -o "$tmp" "$url"
    else
        wget -O "$tmp" "$url"
    fi
    verify_sha256 "$tmp" "$expected_sha"
    mv -f "$tmp" "$dest"
}

find_musl_toolchain() {
    local target_arch="$1"
    local prefix="${target_arch}-linux-musl"
    local cc_name="${prefix}-gcc"
    local cxx_name="${prefix}-g++"

    if command -v "$cc_name" >/dev/null 2>&1 && command -v "$cxx_name" >/dev/null 2>&1; then
        echo "$(command -v "$cc_name") $(command -v "$cxx_name")"
        return 0
    fi

    local candidate
    for candidate in \
        "/opt/${prefix}-cross/bin" \
        "/usr/local/${prefix}-cross/bin" \
        "$cache_dir/toolchains/${prefix}-cross/bin"; do
        if [[ -x "$candidate/$cc_name" && -x "$candidate/$cxx_name" ]]; then
            echo "$candidate/$cc_name $candidate/$cxx_name"
            return 0
        fi
    done

    local tc_sha="${LLAMA_MUSL_TOOLCHAIN_SHA256:-}"
    if [[ -z "$tc_sha" ]]; then
        case "$target_arch" in
            x86_64)  tc_sha="c5d410d9f82a4f24c549fe5d24f988f85b2679b452413a9f7e5f7b956f2fe7ea" ;;
            aarch64) tc_sha="c909817856d6ceda86aa510894fa3527eac7989f0ef6e87b5721c58737a06c38" ;;
            riscv64) tc_sha="db0bc413bd4a93f2012cc74b9ba0c4af29d8bc18b88e9c61998738ccb918604b" ;;
        esac
    fi

    local tc_dir="$cache_dir/toolchains"
    local tc_tgz="$tc_dir/${prefix}-cross.tgz"
    local tc_url="https://github.com/arceos-org/setup-musl/releases/download/prebuilt/${prefix}-cross.tgz"
    mkdir -p "$tc_dir"
    download_cached "$tc_url" "$tc_tgz" "$tc_sha"

    local tc_stage="$work_tmp/tc-${prefix}"
    mkdir -p "$tc_stage"
    tar -xzf "$tc_tgz" -C "$tc_stage"
    if [[ -x "$tc_stage/${prefix}-cross/bin/$cc_name" && -x "$tc_stage/${prefix}-cross/bin/$cxx_name" ]]; then
        rm -rf "$tc_dir/${prefix}-cross"
        mv -fT "$tc_stage/${prefix}-cross" "$tc_dir/${prefix}-cross"
        echo "$tc_dir/${prefix}-cross/bin/$cc_name $tc_dir/${prefix}-cross/bin/$cxx_name"
        return 0
    fi

    echo "error: failed to locate musl cross toolchain for $target_arch" >&2
    exit 1
}

build_binaries() {
    local bin_dir="$cache_dir/build-${arch}-${llama_version}/bin"
    if [[ -x "$bin_dir/llama-cli" && -x "$bin_dir/llama-server" && -x "$bin_dir/llama-embedding" ]]; then
        echo "[llama-cpp] reusing cached static binaries in $bin_dir" >&2
        echo "$bin_dir"
        return 0
    fi

    local src_tgz="$cache_dir/${llama_version}.tar.gz"
    local src_dir="$cache_dir/src-${llama_version}"
    local build_dir="$cache_dir/build-${arch}-${llama_version}"
    local build_stage="$work_tmp/build-${arch}-${llama_version}"

    if [[ "$llama_version" != "b5092" && -z "${LLAMA_SRC_SHA256:-}" ]]; then
        echo "error: LLAMA_SRC_SHA256 is required when overriding LLAMA_VERSION ($llama_version)" >&2
        exit 1
    fi
    download_cached "$llama_src_url" "$src_tgz" "$llama_src_sha256"

    if [[ ! -f "$src_dir/CMakeLists.txt" ]]; then
        local src_stage="$work_tmp/src-${llama_version}"
        mkdir -p "$src_stage"
        tar -xzf "$src_tgz" --strip-components=1 -C "$src_stage"
        rm -rf "$src_dir"
        mv -fT "$src_stage" "$src_dir"
    fi

    local tc_pair musl_cc musl_cxx
    tc_pair="$(find_musl_toolchain "$arch")"
    musl_cc="${tc_pair%% *}"
    musl_cxx="${tc_pair##* }"

    local cmake_arch_flags=()
    case "$arch" in
        x86_64)
            cmake_arch_flags=(
                -DGGML_SSE42=ON
                -DGGML_AVX=OFF
                -DGGML_AVX2=OFF
                -DGGML_FMA=OFF
                -DGGML_F16C=OFF
                -DCMAKE_EXE_LINKER_FLAGS="-static -static-libgcc -static-libstdc++"
            )
            ;;
        aarch64)
            cmake_arch_flags=(
                -DCMAKE_EXE_LINKER_FLAGS="-static -static-libgcc -static-libstdc++"
            )
            ;;
        riscv64)
            cmake_arch_flags=(
                -DGGML_RVV=OFF
                -DCMAKE_EXE_LINKER_FLAGS="-static -static-libgcc -static-libstdc++ -no-pie"
            )
            ;;
    esac

    local generator_args=()
    if command -v ninja >/dev/null 2>&1; then
        generator_args=(-G Ninja)
    fi

    echo "[llama-cpp] building ${llama_version} for ${arch} using ${musl_cxx} ..." >&2
    cmake -S "$src_dir" -B "$build_stage" "${generator_args[@]}" \
        -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_C_COMPILER="$musl_cc" \
        -DCMAKE_CXX_COMPILER="$musl_cxx" \
        -DBUILD_SHARED_LIBS=OFF \
        -DLLAMA_CURL=OFF \
        -DLLAMA_BUILD_TESTS=OFF \
        -DLLAMA_BUILD_EXAMPLES=ON \
        -DLLAMA_BUILD_SERVER=ON \
        -DGGML_OPENMP=OFF \
        -DGGML_NATIVE=OFF \
        "${cmake_arch_flags[@]}" >&2

    local jobs=4
    if command -v nproc >/dev/null 2>&1; then
        jobs="$(nproc)"
    fi
    cmake --build "$build_stage" --target llama-cli llama-server llama-embedding -j"$jobs" >&2

    rm -rf "$build_dir"
    mv -fT "$build_stage" "$build_dir"
    echo "$bin_dir"
}

if [[ -n "${LLAMA_BIN_DIR:-}" ]]; then
    bin_dir="$LLAMA_BIN_DIR"
else
    bin_dir="$(build_binaries)"
fi

if [[ -n "${LLAMA_MODEL_PATH:-}" ]]; then
    main_model="$LLAMA_MODEL_PATH"
else
    main_model="$cache_dir/SmolLM2-135M-Instruct-Q4_0.gguf"
    download_cached "$llama_model_url" "$main_model" "$llama_model_sha256"
fi

if [[ -n "${LLAMA_TINY_MODEL_PATH:-}" ]]; then
    tiny_model="$LLAMA_TINY_MODEL_PATH"
else
    tiny_model="$cache_dir/stories260K.gguf"
    download_cached "$llama_tiny_model_url" "$tiny_model" "$llama_tiny_model_sha256"
fi

for bin_name in llama-cli llama-server llama-embedding; do
    [[ -x "$bin_dir/$bin_name" ]] || { echo "error: missing required binary $bin_dir/$bin_name" >&2; exit 1; }
done
[[ -f "$main_model" ]] || { echo "error: missing main model $main_model" >&2; exit 1; }
[[ -f "$tiny_model" ]] || { echo "error: missing tiny model $tiny_model" >&2; exit 1; }

for bin_name in llama-cli llama-server llama-embedding; do
    install -Dm0755 "$bin_dir/$bin_name" "$overlay_dir/opt/llama/$bin_name"
done
install -Dm0644 "$main_model" "$overlay_dir/opt/llama/tiny-llm-q4_0.gguf"
install -Dm0644 "$tiny_model" "$overlay_dir/opt/llama/stories260K.gguf"
install -Dm0755 "$app_dir/llama-cpp-test.sh" "$overlay_dir/usr/bin/llama-cpp-test.sh"

echo "[llama-cpp] overlay ready in $overlay_dir"
