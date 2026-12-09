# 在 StarryOS 上运行 oh-my-pi

本应用在 x86_64 QEMU 客机中运行 [oh-my-pi v19.4.9](https://github.com/can1357/oh-my-pi/releases/tag/v19.4.9) 的 `omp --version` 和 `omp --help`，不需要模型凭据。后续阶段见 [开发计划](docs/plan.md)。

## 1. 离线运行

从仓库根目录显式选择 `oh-my-pi`。该应用不参与 `starry app qemu --all`，避免批量运行时下载约 312 MB 的上游二进制。

```bash
cargo xtask starry app qemu -t oh-my-pi --arch x86_64
```

### 1.1 宿主机准备

`prebuild.sh` 首次运行时从 GitHub 下载 `omp-linux-musl-x64`，之后复用 `target/oh-my-pi/` 中 SHA-256 校验通过的缓存。宿主机下载与客机离线运行是两个阶段。脚本把二进制安装到本次运行的 Alpine rootfs 叠加层，不把 `omp` 写入共享基础镜像。

### 1.2 客机验收

`qemu-x86_64.toml` 不配置网卡。`offline-smoke.sh` 使用临时 `HOME`，检查两条命令均正常退出，并验证版本为 `omp/19.4.9`、帮助包含 `$omp [COMMAND]`。两项都通过才输出 `STARRY_OMP_SMOKE_PASSED`；检查失败时输出 `STARRY_OMP_SMOKE_FAILED` 并以非零状态退出。本阶段不验证模型请求、工具调用或交互界面。
