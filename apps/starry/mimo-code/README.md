# StarryOS MiMo Code Harness（离线级）

在 StarryOS x86_64 QEMU 中运行 [MiMo Code](https://github.com/XiaomiMiMo/MiMo-Code)（小米的终端 AI 编码助手）。
本目录是阶段三 Harness 适配的第1级：**离线运行**——`mimo --version` 与 `mimo --help` 在客人机内正常输出。
非交互（单次任务 + 模拟大模型 API）与交互（TUI 多轮）级别在后续提交中逐级补齐。

## 资产与准备

`prebuild.sh` 下载固定版本 `v0.1.18` 的 `mimocode-linux-x64-baseline-musl.tar.gz`
（优先 gh-proxy 镜像、失败回退直连，SHA-256 校验），解出 `mimo` 二进制到
`target/mimo/assets/`，并注入 overlay：

- `/usr/local/bin/mimo` — 主二进制（musl 动态链接，依赖根文件系统自带的
  `ld-musl-x86_64.so.1`、`libstdc++.so.6`、`libgcc_s.so.1`，Alpine 基础镜像均已包含）
- `/usr/local/bin/mimo-offline-smoke.sh` — 离线冒烟脚本

## 离线冒烟

```bash
cargo xtask starry app qemu -t mimo-code --arch x86_64
```

成功判定：客人机内 `mimo --version` 输出锁定版本号、`mimo --help` 输出命令表，
末行打印 `STARRY_MIMO_OFFLINE_HELP_OK`（qemu toml 的 `success_regex`）。

## 后续级别（计划）

1. **非交互**：`mimo run "<单次任务>"` 走固定回复的模拟大模型 API，验证文件读写、
   shell 执行等工具调用（参考 codex-cli 的 mock 套件写法）。
2. **交互**：TUI 显示与多轮对话驱动。
