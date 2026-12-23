# 在 x86_64 StarryOS 里启动内层客机

默认场景由外层 StarryOS 运行 `qemu-system-riscv64`。内层内核启动后，PID 1 做进程和文件读写测例，随后关机。外层检查串口输出和 QEMU 退出状态，确认本次测例确实执行完毕。可以直接运行，也可以让外层的 Codex CLI 执行命令并读回结果。

显式选择 `--kvm` 时，简易 VMM 和原版 x86_64 QEMU 启动同一份 FreeRTOS 固件。
这个独立实验需要嵌套 VMX，不影响下方 RISC-V 路径的默认构建。详见第 3 节。

## 1. 启动方式

在项目的 x86_64 Linux 开发容器内，从仓库根目录执行 [run.sh](run.sh)。[prebuild.sh](prebuild.sh) 把容器中的 QEMU、OpenSBI、加载器和动态库复制到本轮客机专用目录。需要 `riscv64-linux-musl-gcc` 和 `qemu-system-riscv64`。

### 1.1 直接运行

脚本通过 `cargo xtask starry build --arch riscv64 --preset qemu-riscv64 --smp 1` 编译内层内核，打包带有本次启动标识的 initramfs，再用 `cargo xtask starry app qemu` 启动外层。已有内层镜像时，可将 `NESTED_KERNEL` 设为 `starryos.bin` 的路径。

```bash
bash apps/starry/nested-qemu/run.sh
```

[外层配置](qemu-x86_64.toml) 优先使用宿主 KVM，也可回退到 TCG。[内层 QEMU](boot.sh) 始终使用单核 TCG 和 RISC-V [virt 机器](https://www.qemu.org/docs/master/system/riscv/virt.html)。内层没有网卡和磁盘，用指令计数推进虚拟时钟，便于在双层软件模拟下运行。

### 1.2 通过 Codex 运行

[本地模拟服务](codex.py) 复用 [Codex CLI 测试驱动](../codex-cli/tests/run.py) 的 Responses API 消息格式。外层客机通过 QEMU 用户网络访问宿主回环地址。实际运行的 Codex CLI 先启动内层 QEMU，再读取日志最后两行。模型回复由测试驱动给出，无需 API 密钥。

```bash
bash apps/starry/nested-qemu/run.sh --codex
```

首次使用需下载 Codex 应用固定版本的资产。[codex.sh](codex.sh) 在临时目录内自动执行命令并核对最终回答，仅适合隔离的测试客机。

## 2. 结果判定

每次启动生成独立的 32 位十六进制标识。内核参数、归档、用户态测例和外层返回值都要与本次运行一致。内层超时为 300 秒。即使 QEMU 返回 0，成功标记缺失、重复或标识不匹配也会让宿主命令失败。

### 2.1 内层测例

[init.c](init.c) 的 `check_boot` 检查 RISC-V 架构、PID 1 和启动标识。子进程独占创建临时文件，写入标识后以 42 退出。父进程调用 `waitpid` 核对退出码，读回并删除文件，然后输出结果并关机。

### 2.2 外层检查

[boot.sh](boot.sh) 先检查 QEMU 退出值，再核对内层标记。出现 `NESTED_INIT_FAILED` 时，步骤 1、2 对应身份和启动标识，步骤 3 至 5 对应创建子进程、等待和文件回读。

| 标记 | 含义 |
| --- | --- |
| `NESTED_INIT_OK` | 内层 PID 1 已通过测例 |
| `NESTED_QEMU_EXIT 0` | 模拟器正常退出，仍需检查内层结果 |
| `NESTED_RETURNED` | 外层核对了唯一且匹配的内层成功标记 |
| `NESTED_BOOT_PASSED` | 外层脚本全部检查通过 |
| `NESTED_CODEX_PASSED` | Codex 模式下宿主服务已确认工具返回的结果 |

以上标记只对应 RISC-V 场景。下面的 x86 实验单独检查保护模式、队列传递和模拟器退出值。

## 3. x86 硬件虚拟化

仅在可信的 x86_64 Linux 环境中运行。确保 `/dev/kvm` 可读写、允许嵌套 VMX，
开发容器需传入 `--device /dev/kvm`。内层由 StarryOS 自己的 `/dev/kvm` 执行。
本演示验证指定负载。共享页和运行中撤权由[接口回归](../../../test-suit/starryos/qemu/x86_64/kvm/README.md)单独验证。

### 3.1 准备镜像

先在独立的 Ubuntu 22.04 x86_64 环境安装发行版的 `qemu-system-x86`。
[打包脚本](bundle.sh) 和 RISC-V 场景共用加载器与动态库的收集逻辑，
另为 x86_64 复制同版本的 TCG 模块和 `kvmvapic.bin`。实测版本为 `1:6.2+dfsg-2ubuntu6.32`。
从仓库根目录执行，输出目录需为空。

```bash
bash apps/starry/nested-qemu/bundle.sh x86_64 /tmp/qemu62
curl -fL https://codeload.github.com/FreeRTOS/FreeRTOS-Kernel/tar.gz/refs/tags/V11.2.0 -o /tmp/freertos.tar.gz
```

把整个 `qemu62` 目录和压缩包带到开发容器。构建需要 `gcc`、`objcopy`、
`x86_64-linux-musl-gcc`、`debugfs` 和项目工具链。BusyBox 镜像使用 tgosimages 下载缓存。

### 3.2 启动与判定

从仓库根目录执行下方命令，按实际情况替换三个路径。[启动脚本](kvm/run.sh)
校验 FreeRTOS 源码 SHA-256，编译原版 `tasks.c`、`queue.c`、`list.c` 和
[IA-32 移植](kvm/port/kernel.c)，生成 64 KiB 固件。默认执行 100 万次队列传递。

```bash
bash apps/starry/nested-qemu/run.sh --kvm /tmp/qemu62 /tmp/freertos.tar.gz \
    "$TGOS_IMAGE_DOWNLOAD_DIR/rootfs-x86_64-busybox.img.tar.xz"
```

脚本在临时磁盘中注入并回读核对文件，使用 `cargo xtask starry test qemu` 的外部配置入口
指定[启用 KVM 的构建配置](kvm/build-x86_64-unknown-none.toml)和[运行参数](kvm/run.toml)。
这样能保持普通 RISC-V 应用的构建不变，也无需将固件或 QEMU 放进常规系统用例。

1. [简易 VMM](kvm/boot.c) 读取 `FQK` 和退出值 42，再检查保护模式下的段状态，
   成功时输出 `FREERTOS_VMM_PASSED`。F 表示创建好任务和队列，Q 表示队列序号通过，
   K 表示整数运算校验通过。
2. [QEMU 检查](kvm/check.c) 分别使用 `-enable-kvm` 和 `-accel tcg` 启动同一份固件。
   [启动和校验函数](kvm/qemu.c) 要求标准输出恰好是 `FQK`，进程退出值为 85。
   KVM 使用用户态中断控制器，初始化失败直接报错，禁止回退。

全部通过才输出 `QEMU_NESTED_KVM_PASSED`。需要测量耗时时使用
[独立基准](../../../benchmarks/starry/qemu/nested-qemu/README.md)。
硬件接口的正确性由[直接测试](../../../test-suit/starryos/qemu/x86_64/kvm/README.md)单独判断。
