# AArch64 Linux kexec 接收用例

这个用例在同一个 QEMU `virt` 实例里先启动 Linux，再由 Linux 通过
`kexec_file_load` 装载本仓库构建的 StarryOS `Image`。StarryOS 的 PID 1 必须
确认新的启动参数、读到第二份 initramfs 中的文件，并在输出
`STARRY_LINUX_KEXEC_PASSED` 后关机。

它保护 AArch64 `Image` 头的 `image_size` 必须覆盖 BSS 和启动栈：Linux arm64
把 initrd 放在 `kernel + image_size`，如果该字段只覆盖文件数据，initrd 会落进
内核 BSS，StarryOS 在内存图冲突处 panic。

## 前置条件

- `qemu-system-aarch64`
- `aarch64-linux-musl-gcc`
- 一个启用了 `CONFIG_KEXEC_FILE` 的 arm64 Linux `Image`

## 构建 Linux

```bash
linux_src=/path/to/linux-7.1
linux_out=$(mktemp -d)
make -C "$linux_src" O="$linux_out" ARCH=arm64 CROSS_COMPILE=aarch64-linux-musl- \
  KCONFIG_ALLCONFIG="$PWD/test-suit/starryos/qemu/linux-kexec-aarch64/linux-arm64.config" allnoconfig
make -C "$linux_src" O="$linux_out" ARCH=arm64 CROSS_COMPILE=aarch64-linux-musl- -j"$(nproc)" Image
```

## 运行

```bash
bash test-suit/starryos/qemu/linux-kexec-aarch64/run.sh "$linux_out/arch/arm64/boot/Image"
```

成功时依次出现 `LINUX_KEXEC_LOADED` 和 `STARRY_LINUX_KEXEC_PASSED`。脚本使用
`-no-reboot`，真实硬件复位会结束运行；StarryOS 自己关机是预期路径。

## 自动检查

CI 的 `test-starry-aarch64-linux-kexec` 检查在 `starry:aarch64` 变更时运行
[ci.sh](ci.sh)。脚本按固定 SHA-256 下载 Linux v7.1 和 GNU bc 1.07.1，使用
`linux-arm64.config` 构建 arm64 `Image` 后调用 `run.sh`；本地也可用
`TGOS_LINUX_KEXEC_IMAGE` 指向已有镜像。

## 边界

这个用例只验证 Linux → StarryOS 的接收端，不验证由 StarryOS 发起的 kexec，
也不加入默认 `starry test qemu` 批次，因为该批次先启动 StarryOS；该场景由
`test-starry-aarch64-linux-kexec` 单独运行。x86_64 的交接入口缺失不属于本用例范围。
