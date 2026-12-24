# AArch64 StarryOS kexec 回归

此用例在单核 QEMU virt 的同一次启动中，用 StarryOS 的 PID 1 装载第二份
`Image` 和 initramfs，再执行 `reboot(KEXEC)`。接收端必须以 PID 1 运行，并把
内核命令行传来的标识与自身 initramfs 中的标识核对一致。发送端同时检查卸载、
空镜像执行及无效镜像替换时的可观察结果。测试使用无网卡、无磁盘的 EL1 环境。

从仓库根目录在构建容器中运行，依赖 `aarch64-linux-musl-gcc`、
`qemu-system-aarch64` 和仓库工具链。可先构建并保存旧版和候选内核的
AArch64 raw `Image`，再指定新的输出目录：

```sh
cargo xtask starry build -c apps/starry/node-lib/build-aarch64-unknown-none-softfloat.toml --arch aarch64 --smp 1
python3 test-suit/starryos/qemu/kexec-aarch64/kexec-aarch64-handoff.py OLD_IMAGE RECEIVER_IMAGE OUT_RED
python3 test-suit/starryos/qemu/kexec-aarch64/kexec-aarch64-handoff.py CANDIDATE_IMAGE RECEIVER_IMAGE OUT_GREEN
```

如果构建仅生成 ELF，用仓库工具链的
`rust-objcopy --strip-all -O binary STARRY_ELF IMAGE` 生成 raw Image。
旧版的正常模式应在 `kexec_file_load` 处报告 `ENOSYS` 并退出非零。
参数 `--expect-unsupported` 可将该精确错误作为基线探针单独核对。
候选内核必须输出 `STARRY_KEXEC_HANDOFF_PASSED`。输出目录会保存本次
initramfs、接收端冷启动对照与发送端的完整串口日志。

本用例要求替换内核并结束原客机，且依赖第二份 Image，使用独立启动，
不加入共享的 `qemu/system` 批次。
