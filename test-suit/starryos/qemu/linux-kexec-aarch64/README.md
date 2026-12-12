# AArch64 Linux kexec 接收用例

这个用例在同一个 QEMU `virt` 实例里先启动 Linux，再由 Linux 通过
`kexec_file_load` 装载本仓库构建的 StarryOS `Image`。StarryOS 的 PID 1 必须
确认新的启动参数、读到第二份 initramfs 中的文件，并在输出
`STARRY_LINUX_KEXEC_PASSED` 后关机。

它保护 AArch64 `Image` 头的 `image_size` 必须覆盖 BSS 和启动栈：Linux arm64
把 initrd 放在 `kernel + image_size`，如果该字段只覆盖文件数据，initrd 会落进
内核 BSS，StarryOS 在内存图冲突处 panic。

## 1. 前置条件

用例需要一台能运行 AArch64 模拟器的主机，以及一个启用 kexec 文件装载的 arm64
Linux 内核。前者由本地工具链提供，后者由第 2 节的配置构建。

### 1.1 主机工具

宿主机的 `qemu-system-aarch64` 负责启动 Linux 和接收内核，
`aarch64-linux-musl-gcc` 负责把两份静态 init 编译进各自的 initramfs：

- `qemu-system-aarch64`
- `aarch64-linux-musl-gcc`

### 1.2 Linux 镜像

`run.sh` 只接受一个启用了 `CONFIG_KEXEC_FILE` 的 arm64 Linux `Image` 作为
参数；`linux-arm64.config` 是生成该配置的最小输入。

## 2. 构建 Linux

`linux-arm64.config` 通过 `KCONFIG_ALLCONFIG` 传给 `allnoconfig`，`O=` 让构建
产物留在独立目录，不污染 Linux 源码树。

```bash
linux_src=/path/to/linux-7.1
linux_out=$(mktemp -d)
make -C "$linux_src" O="$linux_out" ARCH=arm64 CROSS_COMPILE=aarch64-linux-musl- \
  KCONFIG_ALLCONFIG="$PWD/test-suit/starryos/qemu/linux-kexec-aarch64/linux-arm64.config" allnoconfig
make -C "$linux_src" O="$linux_out" ARCH=arm64 CROSS_COMPILE=aarch64-linux-musl- -j"$(nproc)" Image
```

## 3. 运行

`run.sh` 调用仓库的 `xtask` 构建 StarryOS，打包两份 initramfs，然后在一个
QEMU 实例中完成 Linux → StarryOS 的交接。脚本优先使用 `XTASK_BIN` 指定的
`tg-xtask`，否则回退到 `cargo xtask`。

### 3.1 启动用例

把第 2 节得到的 `Image` 作为唯一参数传入；脚本会拒绝缺失或为空的镜像文件。

```bash
bash test-suit/starryos/qemu/linux-kexec-aarch64/run.sh "$linux_out/arch/arm64/boot/Image"
```

### 3.2 成功判定

串口必须先出现 `LINUX_KEXEC_LOADED`，再出现 `STARRY_LINUX_KEXEC_PASSED`，
脚本才以 0 退出。QEMU 使用 `-no-reboot`，真实硬件复位会结束运行；StarryOS
自己关机是预期路径。

## 4. 自动检查

CI 的 `test-starry-aarch64-linux-kexec` 检查在 `starry:aarch64` 变更时运行，
用固定的 Linux 版本重复这条交接流程。

### 4.1 CI 触发

检查由 [ci.sh](ci.sh) 执行，入口配置位于
`.github/ci/checks/starry.toml`。

### 4.2 脚本行为

`ci.sh` 按固定 SHA-256 下载 Linux v7.1 和 GNU bc 1.07.1，使用
`linux-arm64.config` 构建 arm64 `Image`，然后调用 `run.sh`。本地已有镜像时
可用 `TGOS_LINUX_KEXEC_IMAGE` 跳过下载与构建。

## 5. 范围与限制

这个用例只验证 Linux → StarryOS 的接收端；发起 kexec、默认 QEMU 批次和
x86_64 交接不在范围内。

### 5.1 覆盖范围

覆盖范围包括 `kexec_file_load` 之后的启动参数、第二份 initramfs 的内容读取，
以及 StarryOS PID 1 的关机路径。

### 5.2 未覆盖场景

它不验证由 StarryOS 发起的 kexec，也不加入默认 `starry test qemu` 批次，
因为该批次先启动 StarryOS；该场景由 `test-starry-aarch64-linux-kexec` 单独
运行。x86_64 的交接入口缺失在 #3322 跟踪，不属于本用例。
