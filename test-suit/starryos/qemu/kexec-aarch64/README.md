# AArch64 StarryOS kexec 回归

此用例在单核 QEMU virt 的同一次启动中，用 StarryOS 的 PID 1 装载第二份
`Image` 和 initramfs，再执行 `reboot(KEXEC)`。接收端必须以 PID 1 运行，并把
内核命令行传来的标识与自身 initramfs 中的标识核对一致。发送端同时检查卸载、
空镜像执行、非特权调用及无效镜像替换时的可观察结果；另一次不使用
`starry.kexec=1` 的启动验证缺少许可时返回 `EOPNOTSUPP`。
测试使用无网卡、无磁盘的 EL1 环境。

从仓库根目录在构建容器中运行，依赖 `aarch64-linux-musl-gcc`、
`qemu-system-aarch64` 和仓库工具链。先构建并保存候选内核的 AArch64 raw `Image`：

```sh
cargo xtask starry build -c test-suit/starryos/qemu/standard/build-aarch64-unknown-none-softfloat.toml --arch aarch64 --smp 1
cp target/aarch64-unknown-none-softfloat/release/starryos.bin /tmp/starry-kexec-arm64.bin
```

使用同一构建配置编译未含改动的基线内核并照做，可得到基线 `Image`。随后指定发送端、
接收端镜像和新的输出目录运行：

```sh
python3 test-suit/starryos/qemu/kexec-aarch64/kexec-aarch64-handoff.py BASELINE_IMAGE RECEIVER_IMAGE OUT_RED --expect-unsupported
python3 test-suit/starryos/qemu/kexec-aarch64/kexec-aarch64-handoff.py CANDIDATE_IMAGE RECEIVER_IMAGE OUT_GREEN
```

如果构建仅生成 ELF，用仓库工具链的
`rust-objcopy --strip-all -O binary STARRY_ELF IMAGE` 生成 raw Image。
内核命令行不传入 `console=ttyAMA0`：QEMU virt 的设备树只通过
`/chosen/stdout-path` 暴露 PL011，没有 `serial0` 别名。基线在
`kexec_file_load` 处报告 `ENOSYS` 并输出 `STARRY_KEXEC_FIXTURE_FAILED`；
`--expect-unsupported` 将该精确错误作为基线探针核对。候选内核必须输出
`STARRY_KEXEC_HANDOFF_PASSED`，并同时验证缺少 `starry.kexec=1` 时返回
`EOPNOTSUPP`。输出目录保存本次 initramfs、接收端冷启动对照、禁用许可探针
和发送端的完整串口日志。

本用例要求替换内核并结束原客机，且依赖第二份 Image，使用独立启动，
不加入共享的 `qemu/system` 批次。
