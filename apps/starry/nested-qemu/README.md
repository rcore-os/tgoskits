# 在 x86_64 StarryOS 里启动 RISC-V StarryOS

外层 StarryOS 运行 `qemu-system-riscv64`。内层内核启动后，PID 1 做进程和文件读写测例，随后关机。外层检查串口输出和 QEMU 退出状态，确认本次测例确实执行完毕。可以直接运行，也可以让外层的 Codex CLI 执行命令并读回结果。

## 1. 普通启动

在项目的 x86_64 Linux 开发容器内，从仓库根目录执行 [run.sh](run.sh)。[prebuild.sh](prebuild.sh) 把容器中的 QEMU、OpenSBI、加载器和动态库复制到本轮客机专用目录。需要 `riscv64-linux-musl-gcc` 和 `qemu-system-riscv64`。普通启动使用当前仓库编译的内核，无需额外的 kexec 分支。

### 1.1 直接运行

脚本通过 `cargo xtask starry build --arch riscv64 --preset qemu-riscv64 --smp 1` 编译内层内核，打包带有本次启动标识的 initramfs，再用 `cargo xtask starry app qemu` 启动外层。已有内层镜像时，可将 `NESTED_KERNEL` 设为 `starryos.bin` 的路径。

```bash
bash apps/starry/nested-qemu/run.sh
```

[外层配置](qemu-x86_64.toml) 优先使用宿主 KVM，也可回退到 TCG。[内层 QEMU](boot.sh) 始终使用单核 TCG 和 RISC-V [virt 机器](https://www.qemu.org/docs/master/system/riscv/virt.html)。普通启动时内层没有网卡和磁盘，用指令计数推进虚拟时钟，便于在双层软件模拟下运行。

### 1.2 通过 Codex 运行

[本地模拟服务](codex.py) 复用 [Codex CLI 测试驱动](../codex-cli/tests/run.py) 的 Responses API 消息格式。外层客机通过 QEMU 用户网络访问宿主回环地址。实际运行的 Codex CLI 先启动内层 QEMU，再读取日志最后两行。模型回复由测试驱动给出，无需 API 密钥。

```bash
bash apps/starry/nested-qemu/run.sh --codex
```

首次使用需下载 Codex 应用固定版本的资产。[codex.sh](codex.sh) 在临时目录内自动执行命令并核对最终回答，仅适合隔离的测试客机。

## 2. 内核切换

可选的 `--kexec` 模式在同一个内层 QEMU 进程中从内核 A 切换到 B。内核侧实现来自 [silicalet 的 PR #3343](https://github.com/rcore-os/tgoskits/pull/3343)，本应用提供用户态加载程序和验证流程。该模式需要额外准备对应版本的 RISC-V 内核和启动配置，建议为外层启用宿主 KVM。

### 2.1 准备内核

把 `NESTED_KEXEC_TREE` 设为可信的独立检出目录。下例在同一开发容器中编译两份内核，分别使用 Warn 和 Info 日志级别辨认启动顺序。为降低构建时的内存峰值，这里只在该子进程中关闭发布构建的 LTO。

```bash
export NESTED_KEXEC_TREE=/path/to/kexec-checkout
images=$(mktemp -d)
export NESTED_KERNEL="$images/cold.bin" NESTED_NEXT_ELF="$images/next.elf"
(
    set -eu
    cd "$NESTED_KEXEC_TREE"
    test "$(git rev-parse HEAD)" = 7e722957808848a3012ee1ebf5727abe07a8790f
    export CARGO_BUILD_JOBS=3 CARGO_PROFILE_RELEASE_LTO=off AXBUILD_NO_SNAPSHOT=1
    profile=test-suit/starryos/qemu/standard/build-riscv64gc-unknown-none-elf.toml
    output=${CARGO_TARGET_DIR:-target}/riscv64gc-unknown-none-elf/release
    cargo xtask starry build --arch riscv64 --config "$profile"
    cp "$output/starryos.bin" "$NESTED_KERNEL"
    sed 's/^log = "Warn"$/log = "Info"/' "$profile" > "$images/next.toml"
    cargo xtask starry build --arch riscv64 --config "$images/next.toml"
    cp "$output/starryos" "$NESTED_NEXT_ELF"
)
```

[prepare.sh](kexec/prepare.sh) 在临时目录中为内层制作 ext4 磁盘，仅对 B 的副本移除调试信息。该步骤还需要 `riscv64-linux-musl-objcopy` 和 `mkfs.ext4`。[profile.py](kexec/profile.py) 执行指定检出目录中的启动前检查，并逐字节对比送入客机的 QEMU 和固件。

### 2.2 执行切换

保持上一步的三个环境变量，在本应用所在仓库根目录运行下列命令。省略 `--codex` 可直接执行切换。

```bash
bash apps/starry/nested-qemu/run.sh --kexec --codex
```

内核 A 的 [PID 1](kexec/switch.c) 先确认磁盘上没有 `/boot/config`，再通过 `kexec_file_load` 装载 B 和包含本次标识的归档，调用 `reboot(KEXEC)`。B 解包后才能通过 `/boot-id` 链接读到 `/boot/config`。外层按顺序检查装载标记、kexec 入口、Info 日志级别和 B 的测例结果。切回普通模式前请执行 `unset NESTED_KERNEL NESTED_NEXT_ELF NESTED_KEXEC_TREE`。复跑结束后可以清理上面的临时镜像目录。

## 3. 结果判定

每次启动生成独立的 32 位十六进制标识。内核参数、归档、用户态测例和外层返回值都要与本次运行一致。内层超时为 300 秒，超时或缺少成功标记都会让宿主命令失败。

### 3.1 内层测例

[init.c](init.c) 的 `check_boot` 检查 RISC-V 架构、PID 1 和启动标识。子进程独占创建临时文件，写入标识后以 42 退出。父进程调用 `waitpid` 核对退出码，读回并删除文件，然后输出结果并关机。

### 3.2 外层检查

[boot.sh](boot.sh) 先检查 QEMU 退出值，再核对内层标记。出现 `NESTED_INIT_FAILED` 时，步骤 1、2 对应身份和启动标识，步骤 3 至 5 对应创建子进程、等待和文件回读。

| 标记 | 含义 |
| --- | --- |
| `NESTED_HANDOFF_LOADED` | 切换模式下 A 已完成装载 |
| `NESTED_INIT_OK` | 内层 PID 1 已通过测例 |
| `NESTED_QEMU_EXIT 0` | 模拟器正常退出，仍需检查内层结果 |
| `NESTED_RETURNED` | 外层核对了唯一且匹配的内层成功标记 |
| `NESTED_BOOT_PASSED` | 外层脚本全部检查通过 |
| `NESTED_CODEX_PASSED` | Codex 模式下宿主服务已确认工具返回的结果 |
