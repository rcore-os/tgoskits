# pip + uv 离线测试 (4-arch)

在 StarryOS 的 Alpine musl 根文件系统中，使用 `apk add python3` 提供的解释器验证 Python 包管理器 **pip 26.1.2** 与 **uv 0.11.19** 的常用操作。覆盖 x86_64 / aarch64 / riscv64 / loongarch64 四个架构：stages 1–17 使用本地 wheel 和本地 uv 二进制离线运行，stages 18–20 通过 QEMU 用户网络从宿主本地 wheel 索引下载，不访问外网。

## 测试内容

`test_pipuv.sh` 分多个阶段，覆盖 pip 与 uv 的日常离线使用场景：

**pip（从 ensurepip 内置 wheel 自举 26.1.2）**
- `python3 --version`（apk 提供的解释器，验证版本为 3.12.16）/ `pip3 --version`（26.1.2）
- `test_pipuv.sh` 在 Python 自检阶段用 `xml.parsers.expat` 解析 XML 并检查列号，验证客机加载的 `libexpat` 与 `pyexpat` 兼容。
- pip list / show / freeze / check
- `pip3 install --no-index --find-links /opt/wheels setuptools wheel`（本地 build backend）
- `pip3 wheel` / `pip3 download`（离线，针对本地 fixture 包）
- `python3 -m venv --without-pip` + 在 venv 内以同进程方式直装 pip / setuptools

**uv（本地二进制 0.11.19）**
- `uv --version`（0.11.19）/ `uv --help`
- `uv venv`（缓存放磁盘 `/root/.uvcache`，非 tmpfs）
- `uv pip install --no-index --find-links /opt/wheels ...` / `uv pip list`
- `uv run --no-project python3 -c ...`
- `uv run --no-project --script`（PEP 723 `# /// script` 内联元数据）

## 运行测试

```bash
# 单核 qemu, 逐架构 (x86_64 / aarch64 / riscv64 / loongarch64):
cargo xtask starry app qemu -t pip-uv --arch x86_64
```

该应用不在默认应用列表和批量运行中，请用上面的 `-t pip-uv` 显式选择。

## 关于 test_pipuv.sh

`test_pipuv.sh` 是 **guest 内**脚本：由上面的 app 框架复制到 rootfs 的 `/usr/bin/`，在 QEMU 启动后由 guest 执行。它按 guest 环境写死路径（`/opt/wheels`、`/root/.uvcache`、`/root/v`）、设置 `PIP_BREAK_SYSTEM_PACKAGES=1` 并执行 `pip3 install` / `pip3 uninstall`，因此**不要在 Linux 主机上直接 `sh` 它**——在主机上要么失败、要么污染主机的 Python 环境。只想离机审阅逻辑请直接阅读该源文件。

## 资产准备

测试在 guest 内运行，镜像构建脚本 `prebuild.sh` 会自动准备以下资产。`prebuild.sh` 把缓存命中项复制到本次构建的私有目录，再用固定的 SHA-256 校验。损坏的缓存不会被直接使用或删除；新下载通过校验后才原子替换共享缓存。旧的无版本号 uv tarball 校验通过后仍可复用；缓存目录可写时，脚本会另存为带版本号的文件。Alpine apk 按精确版本（含修订号）固定；无有效缓存且 APKINDEX 已不再提供该版本时构建直接报错，而不会静默下载与 `test_pipuv.sh` 版本检查不符的新版本。因此 CI 只需能访问 PyPI、GitHub Releases 和 Alpine 镜像，无需预置这些资产。

| 资产 | 版本 | 默认路径 | 来源 URL |
|---|---|---|---|
| pip wheel（架构无关） | 26.1.2 | `$HOME/rcore/pipuv-work/offline-wheels/pip-26.1.2-py3-none-any.whl` | PyPI：`https://pypi.org/pypi/pip/26.1.2/json` → `files.pythonhosted.org` 上的 `.whl` |
| uv（x86_64，静态 musl） | 0.11.19 | `$HOME/rcore/download/pip-uv/uv-0.11.19-x86_64-unknown-linux-musl.tar.gz` | `https://github.com/astral-sh/uv/releases/download/0.11.19/uv-x86_64-unknown-linux-musl.tar.gz` |
| uv（aarch64，静态 musl） | 0.11.19 | `$HOME/rcore/download/pip-uv/uv-0.11.19-aarch64-unknown-linux-musl.tar.gz` | `https://github.com/astral-sh/uv/releases/download/0.11.19/uv-aarch64-unknown-linux-musl.tar.gz` |
| uv（riscv64，静态 musl） | 0.11.19 | `$HOME/rcore/download/pip-uv/uv-0.11.19-riscv64gc-unknown-linux-musl.tar.gz` | `https://github.com/astral-sh/uv/releases/download/0.11.19/uv-riscv64gc-unknown-linux-musl.tar.gz` |
| uv（loongarch64，动态 musl） | 0.11.19-r2（精确固定） | `$HOME/rcore/download/pip-uv/uv-loongarch64-0.11.19-r2.apk` | `<alpine镜像>/v3.24/community/loongarch64/`（astral-sh 官方不发布 loong 二进制，故取 Alpine community 同版本原生构建；镜像基地址见下方环境变量） |
| libbz2（loongarch64） | 1.0.8-r6（精确固定） | `$HOME/rcore/download/pip-uv/libbz2-loongarch64-1.0.8-r6.apk` | `<alpine镜像>/v3.24/main/loongarch64/` |
| build-backend wheels | setuptools 82.0.1 / wheel 0.47.0 / packaging 26.4 / six 1.17.0 | `$HOME/rcore/pipuv-work/offline-wheels/*.whl` | PyPI 固定版本，缺失时自动下载 |

资产路径可用环境变量覆盖（不在默认位置时）：

| 环境变量 | 默认值 | 含义 |
|---|---|---|
| `PIPUV_DOWNLOAD_DIR` | `$HOME/rcore/download/pip-uv` | per-arch uv tarball/apk 和 loongarch64 libbz2 apk |
| `PIPUV_WHEELS_DIR` | `$HOME/rcore/pipuv-work/offline-wheels` | pip 与离线 build-backend wheels |
| `PIPUV_APK_MIRROR` | 空 | 本应用单独的 Alpine 镜像基地址（不含 `/v3.24` 前缀），优先级最高 |
| `STARRY_APK_MIRROR` / `STARRY_APK_REGION` | 空 / `us` | 与 axbuild 共享的 apk 镜像配置（见 `scripts/axbuild/src/starry/apk.rs`）：`STARRY_APK_MIRROR` 直接指定基地址；`STARRY_APK_REGION` 支持 `china`/`cn`、`local`/`lan`、`us`/`usa`，非法值直接报错。重写 repositories 时保留基础镜像的 release 路径（如 `v3.23/main`），只替换镜像源前缀；显式 mirror/region 在文件中找不到可识别的未标记 `main` 条目时直接报错。loongarch64 的 uv/libbz2 下载与 `apk add python3` 走同一镜像，保证受限网络下行为一致；只有 uv/libbz2 的独立下载固定使用 Alpine v3.24 |

校验（uv 静态二进制可在 host 直跑；loong 动态需在 rootfs 内验）：

```bash
tar -xzf "$HOME/rcore/download/pip-uv/uv-0.11.19-x86_64-unknown-linux-musl.tar.gz" -C /tmp  # x86_64 静态二进制可解出后在 host 直跑
/tmp/uv-x86_64-unknown-linux-musl/uv --version      # uv 0.11.19 (x86_64-unknown-linux-musl)
strings <uv-bin> | grep -oE '0\.11\.19'   # 4-arch 二进制均命中 0.11.19
python3 -c "import zipfile; print('pip-26.1.2' in zipfile.ZipFile('pip-26.1.2-py3-none-any.whl').namelist()[0])"
```

## 工作原理

1. `prebuild.sh` 被 xtask 框架调用，通过 `qemu-user-static` 在 staging rootfs 中执行原生 `apk` 安装 `python3`（使用 `--no-scripts` 跳过 busybox trigger），并用 `readelf` 解析运行时依赖复制到 overlay。
2. 复用或从 PyPI 下载 **pip wheel**（`pipuv-work/offline-wheels/pip-26.1.2-py3-none-any.whl`），校验 SHA-256 后写入 rootfs 的 ensurepip 内置 wheel 目录与 `/opt/wheels`，使 guest 可离线自举 pip 26.1.2。
3. 复用或从 PyPI 下载固定的 **build-backend wheels**（setuptools / wheel / packaging / six），校验 SHA-256 后复制到 rootfs 的 `/opt/wheels`。
4. 将 **按架构对应的 uv 0.11.19 二进制**复制到 rootfs 的 `/usr/local/bin/uv`（x86_64 / aarch64 / riscv64 取自 astral-sh 官方 musl tar.gz；loongarch64 取自 Alpine v3.24 community apk（通过 `APKINDEX.tar.gz` 解析），因 astral-sh 官方不发布 loong 二进制）。
5. `test_pipuv.sh` 被复制到 overlay 的 `/usr/bin/`。
6. overlay 被注入到 rootfs 镜像中，QEMU 启动后执行 `/usr/bin/test_pipuv.sh`。

## 判定标准

- **通过**: 输出匹配 `STARRY_PIPUV_TESTS_PASSED`
- **失败**: 输出匹配 `STARRY_PIPUV_STAGE_.*_FAILED`，或出现 panic / page fault / segmentation fault
- **超时**: x86_64 = 1800 秒；aarch64 = 3600 秒；riscv64 / loongarch64 = 10800 秒。

## 测试范围：离线（stages 1–17）+ 在线（stages 18–20）

**stages 1–17（离线功能覆盖）**：pip / uv 的全命令族（install / list / show / freeze / check / wheel / download / uninstall / venv / `python3 -m pip` / `uv pip` / `uv run` / PEP 723）均以 `--no-index --find-links /opt/wheels`（pip）与本地二进制 + 本地 wheel（uv）的离线形式验证。

**stages 18–20（在线安装，真实 TCP，走本地 wheel 索引，无外网）**：额外覆盖在线安装的**完整真实网络路径**。测试框架按各 `qemu-*.toml` 的 `[host_http_server]` 配置，在宿主 `127.0.0.1:18390` 起一个静态 wheel 索引（目录 `online-index/`，仅含数个小的纯 Python wheel）；guest 经 QEMU user-mode 网络（SLIRP）以 `10.0.2.2:18390` 直连宿主，真实经过 TCP 握手 + HTTP 下载 + 依赖解析 + 安装 + import：

- stage 18 `pip install`（markdown-it-py，真实拉取其依赖 mdurl）
- stage 19 `python3 -m pip install`（six，无依赖）
- stage 20 `uv pip install`（markdown-it-py，装入 uv venv）

该在线测试是**自包含（hermetic）**的：不依赖外网 / DNS / PyPI 可达性，在 CI 中确定性可复现。注意 pip 对纯 HTTP 索引需 `--trusted-host`；安装目标置于 ext4 磁盘（`/root`）而非 RAM 盘 `/tmp`（tmpfs 读回会损坏已安装文件）。
