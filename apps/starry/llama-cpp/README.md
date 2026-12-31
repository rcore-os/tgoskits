# llama.cpp Alpine/musl 兼容性测试

在 StarryOS 上验证 `llama.cpp`（默认固定为 `b5092`）静态 musl 可执行文件的兼容性与常见使用场景，覆盖 CLI 参数与错误处理、`--no-mmap` 与默认 `mmap` 权重加载一致性、多线程推理、文件 prompt 与采样参数、向量 embedding 以及 `llama-server` 本地 HTTP API 与 `SIGTERM` 优雅退出。

## 前置条件与自动准备

`prebuild.sh` 会自动完成交叉构建、模型下载、SHA-256 校验与 overlay 注入，无需手动往 Alpine rootfs 预置文件。宿主机需要提供：

- `bash`、`cmake`、`sha256sum`、`tar`、`install`、`awk`、`mktemp`，以及 `curl` 或 `wget`（可选 `ninja` 加速构建）。
- 若 `PATH`、`/opt/<arch>-linux-musl-cross/bin` 或 `/usr/local/<arch>-linux-musl-cross/bin` 中没有 `<arch>-linux-musl-gcc/g++`，脚本会自动下载并缓存 `setup-musl` 预编译工具链。

默认固定资源与缓存位置（`${LLAMA_CACHE_DIR:-$workspace/target/llama-cpp-cache}`，源码与构建缓存按源码 SHA-256、目标架构、工具链和 CMake 配置共同键控；任一下载、校验、解压或构建失败都会非零退出且不覆盖已有可用缓存）：

| 资源 | 版本 / 文件 | SHA-256 |
| --- | --- | --- |
| 源码 | `ggml-org/llama.cpp` `b5092` | `d5a49636319a5399a53b2429f06cd6e28032da8af3531a52b8088e4f72dabbf9` |
| 主模型（注入为 `tiny-llm-q4_0.gguf`） | `SmolLM2-135M-Instruct-Q4_0.gguf`（88 MiB） | `bcc3af2849ad6095af57e9b5cd43775256efdc66e306acb529172f92d0c04b03` |
| 轻量模型（`stories260K.gguf`） | `ggml-org/tiny-llamas` `stories260K.gguf`（1.2 MiB） | `047bf46455a544931cff6fef14d7910154c56afbc23ab1c5e56a72e69912c04b` |
| 工具链（按需下载） | `setup-musl` `x86_64-linux-musl-cross.tgz` | `c5d410d9f82a4f24c549fe5d24f988f85b2679b452413a9f7e5f7b956f2fe7ea` |
| 工具链（按需下载） | `setup-musl` `aarch64-linux-musl-cross.tgz` | `c909817856d6ceda86aa510894fa3527eac7989f0ef6e87b5721c58737a06c38` |
| 工具链（按需下载） | `setup-musl` `riscv64-linux-musl-cross.tgz` | `db0bc413bd4a93f2012cc74b9ba0c4af29d8bc18b88e9c61998738ccb918604b` |

常用环境变量覆盖：`LLAMA_BIN_DIR`（须同时包含 `llama-cli`、`llama-server`、`llama-embedding`）、`LLAMA_MODEL_PATH`、`LLAMA_TINY_MODEL_PATH`、`LLAMA_CACHE_DIR`、`LLAMA_VERSION`、`LLAMA_SRC_URL`、`LLAMA_SRC_SHA256`（覆盖 `LLAMA_VERSION` 时必填）、`LLAMA_MODEL_URL`、`LLAMA_MODEL_SHA256`、`LLAMA_TINY_MODEL_URL`、`LLAMA_TINY_MODEL_SHA256`、`LLAMA_MUSL_TOOLCHAIN_SHA256`。

## 运行方式

在仓库根目录执行（`xtask` 会自动读取本目录对应的 `build-*.toml` 和 `qemu-*.toml`）：

```bash
cargo xtask starry app qemu -t llama-cpp --arch x86_64
cargo xtask starry app qemu -t llama-cpp --arch aarch64
cargo xtask starry app qemu -t llama-cpp --arch riscv64
```

也可以在 Linux 宿主机上直接运行同一套测试脚本作为对照基线：

```bash
LLAMA_DIR=/path/to/stage/opt/llama /bin/sh apps/starry/llama-cpp/llama-cpp-test.sh
```

## 测试阶段与判定标记

脚本 `llama-cpp-test.sh` 按顺序执行 L0–L7，任一阶段失败立即打印 `LLAMA_TEST_FAILED: <stage>` 并返回非零退出码；全部通过时打印 `LLAMA_TEST_PASSED`。每个阶段通过后会输出 `LLAMA_STAGE_PASSED <stage>`。

| 阶段 | 名称 | 验证内容与断言 |
| --- | --- | --- |
| L0 | `help-version` | `llama-cli --help` 与 `--version` 退出码为 0，且输出包含用法/版本信息 |
| L1 | `error-handling` | 缺失模型与损坏 GGUF 均以非零且非信号退出码（`0 < rc < 128`）退出，并输出错误关键字 |
| L2 | `no-mmap-smollm` | `SmolLM2-135M-Instruct-Q4_0.gguf` 使用 `--no-mmap -no-cnv --temp 0 -s 42` 生成非空输出 |
| L3 | `mmap-smollm` | 使用默认 `mmap` 与相同贪心参数加载同一 88 MiB 模型，并断言输出与 L2 逐字节一致 |
| L4 | `multi-thread` | `stories260K.gguf` 在 `-t 1`、`-t 2`、`-t 4` 下均正常退出并生成非空输出 |
| L5 | `prompt-file-sampling` | 通过 `-f` 读取 prompt 文件，并启用 `top-k`、`top-p`、`repeat-penalty` 等采样参数完成生成 |
| L6 | `embedding` | 强制执行 `llama-embedding`（`-c 128 -b 128 -ub 128`，`b5092` 要求 `n_batch >= n_ctx`），校验 JSON 输出包含 `"object": "embedding"` 与非空数值向量 `"embedding": [...]` |
| L7 | `server-http` | 强制执行 `llama-server` 监听 `127.0.0.1:18080`，依次验证 `GET /health`、`GET /v1/models`、`POST /completion`，最后发送 `SIGTERM` 并确认进程干净退出 |

注：`b5092` 对带 Instruct 模板的模型默认启用交互模式（`-cnv`），非交互脚本统一传入 `-no-cnv` 并重定向 `< /dev/null`。`L7` 在没有 `curl` 的 Alpine 环境下自动回退到 `wget` / `nc`。

## 架构配置说明

| Arch | CPU flag | `uefi` | `to_bin` | 备注 |
| --- | --- | --- | --- | --- |
| `x86_64` | `max` | `true` | `true` | 显式传入 `-DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR=x86_64` 与 `-DGGML_NATIVE=OFF`，开启 `GGML_SSE42=ON`（需 `-cpu max`），关闭 AVX/AVX2/FMA/F16C/BMI2，静态链接 |
| `aarch64` | `cortex-a53` | 见 `qemu-aarch64.toml` | `true` | 显式传入 `-DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR=aarch64` 与 `-DGGML_NATIVE=OFF`，关闭 x86 指令集开关，静态链接 `static-pie` |
| `riscv64` | `rv64` | 见 `qemu-riscv64.toml` | `true` | 显式传入 `-DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR=riscv64` 与 `-DGGML_NATIVE=OFF`，关闭 x86 指令集开关及 `GGML_RVV=OFF`，`-no-pie`；见 `riscv64-static-pie.md` 历史说明 |

## 构建依赖

`build-x86_64-unknown-none.toml` 开启的驱动特性包括 `ax-driver/nvme`、`ax-driver/virtio-net`、`ax-driver/virtio-gpu`、`ax-driver/virtio-input`、`ax-driver/virtio-socket`。当前 `qemu-x86_64.toml` 保持 `-m 512M` 与默认单核配置。
