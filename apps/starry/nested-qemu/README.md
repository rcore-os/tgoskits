# 在 x86_64 Starry 里启动 RISC-V、x86_64、AArch64 或 LoongArch64 Starry

外层 Starry 运行 QEMU。内层默认启动 RISC-V Starry，也可以选择 x86_64、AArch64 或 LoongArch64 Starry。内层内核启动后，PID 1 做进程和文件读写测例，随后关机。外层检查串口输出和 QEMU 退出状态，确认本次测例确实执行完毕。RISC-V 场景可以直接运行，也可以让外层的 Codex CLI 执行命令并读回结果。

## 1. 启动方式

在项目的 x86_64 Linux 开发容器内，从仓库根目录执行 [run.sh](run.sh)。[prebuild.sh](prebuild.sh) 把容器中的 QEMU、对应固件、加载器和动态库复制到本轮客机专用目录。

### 1.1 启动 RISC-V 内层客机

默认场景需要 `riscv64-linux-musl-gcc` 和 `qemu-system-riscv64`。脚本通过 `cargo xtask starry build --arch riscv64 --preset qemu-riscv64 --smp 1` 编译内层内核，打包带有本次启动标识的 initramfs，再用 `cargo xtask starry app qemu` 启动外层。已有内层镜像时，可将 `NESTED_KERNEL` 设为 `starry.bin` 的路径。

```bash
bash apps/starry/nested-qemu/run.sh --inner-arch riscv64
```

省略 `--inner-arch` 时仍默认选择 `riscv64`。

[外层配置](qemu-x86_64.toml) 优先使用宿主 KVM，也可回退到 TCG。[内层 QEMU](boot.sh) 始终使用单核 TCG 和 RISC-V [virt 机器](https://www.qemu.org/docs/master/system/riscv/virt.html)。内层没有网卡和磁盘，用指令计数推进虚拟时钟，便于在双层软件模拟下运行。

### 1.2 启动 x86_64 内层客机

需要 `x86_64-linux-musl-gcc`、`qemu-system-x86_64`（含配套的 QEMU 数据目录）、`objcopy` 和项目的 OVMF 固件缓存。冷缓存时由 `cargo xtask ovmf` 准备固件。

```bash
bash apps/starry/nested-qemu/run.sh --inner-arch x86_64
```

[目标构建配置](inner-x86_64.toml)通过 `qemu-x86_64` preset 构建一份单核 EFI 内核，产物放在独立的 `target/nested-qemu-inner/`，避免与外层的同名 x86_64 内核共用输出路径。脚本从 ELF 取出 EFI 映像，写入同一 ESP 的 `EFI/BOOT/BOOTX64.EFI`、`cmdline.txt` 与 `initramfs.cpio`。已有目标时，`NESTED_KERNEL` 接受按上述 preset 生成的 x86_64 ELF。内层使用 q35、单核 TCG 和 512 MiB 内存。OVMF VARS 与可写 FAT 启动盘都使用逐轮副本。

本场景用 `console=ttyS0` 选择 q35 上按运行时编号注册的串口。TGOSKits 中的编号选择与 PID 1 控制台初始化分别由 #3517 和 #3521 更新。内层启动时可在串口核对 `/dev/console` 绑定到 `ttyS0`，随后由 PID 1 输出测例标记。此内层目标使用直接运行模式。

### 1.3 启动 AArch64 内层客机

需要在 x86_64 Linux 上提供 `qemu-system-aarch64`、`aarch64-linux-musl-gcc`
以及仓库指定的 Rust 目标 `aarch64-unknown-none-softfloat`。

```bash
bash apps/starry/nested-qemu/run.sh --inner-arch aarch64
```

脚本使用 `qemu-aarch64` preset 构建单核 `starry.bin`。已有镜像时，可用
`NESTED_KERNEL` 指定同一 preset 生成的 `.bin`。内层使用 `virt`、`cortex-a53`、
单核 TCG 和 512 MiB 内存，直接加载内核和 initramfs。虚拟时钟按指令计数推进，
以便在双层软件模拟下运行。内核通过 PL011
串口（`console=ttyAMA0`）报告启动和测例结果。PID 1 等串口发送完毕再关机，
确保外层收到完整结果。此内层目标使用直接运行模式。

### 1.4 启动 LoongArch64 内层客机

需要 `qemu-system-loongarch64`、`loongarch64-linux-musl-gcc`、`llvm-objcopy`
（也可使用 Rust 工具链中的 `llvm-tools`）和 LoongArch64 OVMF 固件。
冷缓存时由 `cargo xtask ovmf --arch loongarch64` 准备固件。

```bash
bash apps/starry/nested-qemu/run.sh --inner-arch loongarch64
```

脚本用 `qemu-loongarch64` preset 构建单核 `loongarch64-unknown-none-softfloat`
内核。已有镜像时，`NESTED_KERNEL` 接受同一 preset 生成的 `starry` ELF。
脚本用 `llvm-objcopy --strip-all -O binary` 导出 `EFI/BOOT/BOOTLOONGARCH64.EFI`，
并在同一 ESP 目录放置 `cmdline.txt` 与 `initramfs.cpio`。内层用 `virt`、
`la464`、单核 TCG 和 512 MiB 内存启动。OVMF CODE 只读，VARS 和可写
FAT ESP 使用逐轮副本。内层超时为 780 秒，外层超时为 960 秒（见
[qemu-x86_64.toml](qemu-x86_64.toml)），为较慢宿主上的双层 TCG 启动和测例
留出时间。PID 1 经 `console=ttyS0` 输出测例结果。此目标使用直接运行模式。

### 1.5 通过 Codex 运行 RISC-V 内层客机

[本地模拟服务](codex.py) 复用 [Codex CLI 测试驱动](../codex-cli/tests/run.py) 的 Responses API 消息格式。外层客机通过 QEMU 用户网络访问宿主回环地址。实际运行的 Codex CLI 先启动内层 QEMU，再读取日志最后两行。模型回复由测试驱动给出，无需 API 密钥。

```bash
bash apps/starry/nested-qemu/run.sh --codex
```

首次使用需下载 Codex 应用固定版本的资产。[codex.sh](codex.sh) 在临时目录内自动执行命令并核对最终回答，仅适合隔离的测试客机。

## 2. 结果判定

每次运行生成一个由 32 个十六进制字符组成的启动标识。内核参数、归档、用户态测例和外层返回值都要与本次运行一致。RISC-V、x86_64 和 AArch64 的内层超时为 300 秒，LoongArch64 为 780 秒。外层直接运行的超时预算见 [qemu-x86_64.toml](qemu-x86_64.toml)。即使 QEMU 返回 0，成功标记缺失、重复或标识不匹配也会让宿主命令失败。

直接模式下，宿主从外层配置模板生成本轮临时配置，用宿主生成的架构与启动标识匹配整行完成记录。外层在测例通过后读取实际部署的架构与标识，输出 `NESTED_BOOT_PASSED arch=<arch> boot=<id>`。即使一套旧资产的参数和归档相互匹配，宿主也会因为标识不同而拒绝验收。Codex 模式沿用独立的结果检查和固定完成行。

### 2.1 内层测例

[init.c](init.c) 的 `check_boot` 检查所选目标架构、PID 1 和启动标识。子进程独占创建临时文件，写入标识后以 42 退出。父进程调用 `waitpid` 核对退出码，读回并删除文件，然后输出结果并关机。

### 2.2 外层检查

[boot.sh](boot.sh) 先检查 QEMU 退出值，再核对内层标记。出现 `NESTED_INIT_FAILED` 时，步骤 1、2 对应身份和启动标识，步骤 3 至 5 对应创建子进程、等待和文件回读。

串口判定读取内层 QEMU 的输出。x86_64、AArch64 和 LoongArch64 都要求唯一的 `NESTED_INIT_STARTED` 先于唯一且完整匹配的 `NESTED_INIT_OK`，并持续扫描到输出结束。成功行之后如有失败标记，本轮仍判定失败。验收确认匹配启动参数和归档标识的 PID 1 完成了测例。内核日志等级与横幅供排障时参考，镜像摘要由 `run.sh` 在启动前记录。

串口判定失败时，`NESTED_JUDGE` 输出架构及测例开始行和成功行的计数，分别为 `started` 和 `count`。`bad=1` 表示检测到标记顺序错误、成功行内容不匹配或失败标记。

| 标记 | 含义 |
| --- | --- |
| `NESTED_INIT_OK` | 内层 PID 1 已通过测例 |
| `NESTED_QEMU_EXIT 0` | 模拟器正常退出，仍需检查内层结果 |
| `NESTED_RETURNED` | 外层核对了唯一且匹配的内层成功标记 |
| `NESTED_BOOT_PASSED` | 外层脚本全部检查通过 |
| `NESTED_CODEX_PASSED` | Codex 模式下宿主服务已确认工具返回的结果 |

## 3. x86 硬件虚拟化

仅在可信的 x86_64 Linux 环境中运行。宿主机需允许嵌套虚拟化，开发容器需传入
`--device /dev/kvm` 并具备读写权限。[启动脚本](kvm/run.sh) 根据 `/proc/cpuinfo`
设置 `NESTED_KVM_EXT`，外层 QEMU 在 Intel 上要求 `+vmx`，在 AMD 上要求 `+svm`。
两者都不可用时脚本直接报错。内层使用 StarryOS 的 `/dev/kvm`，需要对应的内核后端。
本次提供 VMX 后端，AMD 上运行还需要交付项 F 的 SVM 实现。
本演示验证指定负载。共享页和运行中撤权由[接口回归](../../../tests/system/starry/qemu/x86_64/kvm/README.md)单独验证。

### 3.1 准备镜像

先在独立的 Ubuntu 22.04 x86_64 环境安装发行版的 `qemu-system-x86`。
[打包脚本](kvm/bundle.sh) 与原有场景共用[加载器与动态库收集逻辑](copy-libs.sh)，
另为 x86_64 复制同版本的 TCG 模块和 `kvmvapic.bin`。实测版本为 `1:6.2+dfsg-2ubuntu6.32`。
从仓库根目录执行，输出目录需为空。

```bash
bash apps/starry/nested-qemu/kvm/bundle.sh /tmp/qemu62
curl -fL https://codeload.github.com/FreeRTOS/FreeRTOS-Kernel/tar.gz/refs/tags/V11.2.0 -o /tmp/freertos.tar.gz
```

把整个 `qemu62` 目录和压缩包带到开发容器。构建需要 `gcc`、`objcopy`、
`x86_64-linux-musl-gcc`、`debugfs` 和项目工具链。BusyBox 镜像使用 tgosimages 下载缓存。

### 3.2 启动与判定

从仓库根目录执行下方命令，按实际情况替换三个路径。[启动脚本](kvm/run.sh)
校验 FreeRTOS 源码 SHA-256，编译原版 `tasks.c`、`queue.c`、`list.c` 和
[IA-32 移植](kvm/port/kernel.c)，生成 64 KiB 固件。默认执行 B3，即 100 万次队列交接后再做 1 亿次整数递推。

```bash
bash apps/starry/nested-qemu/run.sh --kvm /tmp/qemu62 /tmp/freertos.tar.gz \
    "$TGOS_IMAGE_DOWNLOAD_DIR/rootfs-x86_64-busybox.img.tar.xz"
```

每次只运行一档。把 `FREERTOS_CASE=A1` 加在上面命令的 `bash` 前，可以仅验证一次队列交接。
要在没有应用队列的情况下检查整数递推，改用 `FREERTOS_CASE=C2`。

| FREERTOS_CASE | 应用任务 | 队列交接次数 | 整数递推次数 |
| --- | --- | --- | --- |
| A1、A2、A3、A4 | 发送、接收 | 依次为 1、1 万、100 万、1000 万 | 0 |
| B1、B2、B3、B4 | 发送、接收 | 同 A 组 | 1 亿 |
| C1 | 单任务 | 不创建队列 | 0 |
| C2 | 单任务 | 不创建队列 | 1 亿 |

C1 只检查调度器启动、任务进入和正常退出。原有的 `QUEUE_ROUNDS=1000000` 和
`QUEUE_ROUNDS=10000000` 分别对应 B3 和 B4。请只设置一种选择变量，两个变量同时设置或档位无效时脚本以状态码 2 退出。

脚本在临时磁盘中注入并回读核对文件，使用 `cargo xtask starry test qemu` 的外部配置入口
指定[启用 KVM 的构建配置](kvm/build-x86_64-unknown-none.toml)和[运行参数](kvm/run.toml)。
这样能保持普通 RISC-V 应用的构建不变，也无需将固件或 QEMU 放进常规系统用例。

1. [简易 VMM](kvm/boot.c) 读取 `FQK` 和退出值 42，再检查保护模式下的段状态，
   成功时输出 `FREERTOS_VMM_PASSED`。F 表示应用任务已创建。A、B 组在全部队列序号校验通过后输出 Q，
   C 组在单任务入口输出 Q。B 组和 C2 还需验证递推结果等于 `0xcf434901`，才能输出 K。
   A 组和 C1 跳过递推，直接输出 K。
2. [QEMU 检查](kvm/check.c) 分别使用 `-enable-kvm` 和 `-accel tcg` 启动同一份固件。
   [启动和校验函数](kvm/qemu.c) 要求标准输出恰好是 `FQK`，进程退出值为 85。
   KVM 使用用户态中断控制器，初始化失败直接报错，禁止回退。

两个启动器和两种加速方式都通过后才输出 `QEMU_NESTED_KVM_PASSED`。这项检查只验证启动和运行结果，不比较耗时。

## 4. 用同一份 x86_64 StarryOS 对照 TCG 和 KVM

这个按需运行的实验沿用 1.2 的 q35 和 OVMF。先在 Linux 上验证客机和 QEMU，
再把同样的启动脚本放进启用 Intel VMX 的 StarryOS，检查其 `/dev/kvm` 能否启动
64 位客机。两个入口均需要读写宿主的 `/dev/kvm`，QEMU 需支持
`-trace enable=kvm_create_vcpu,file=...`。下列命令在仓库根目录执行。

```bash
app=apps/starry/nested-qemu
bash "$app/run.sh" --compare-x86_64 linux

# StarryOS 外层还需要嵌套 VMX、debugfs、mkfs.ext4 和项目的 Alpine 镜像。
work=$(mktemp -d)
tar -xJf "$TGOS_IMAGE_DOWNLOAD_DIR/rootfs-x86_64-alpine.img.tar.xz" \
    -C "$work" rootfs-x86_64-alpine.img
bash "$app/run.sh" --compare-x86_64 starry "$work/rootfs-x86_64-alpine.img"
```

默认按 1.2 构建内核。复验已有的自编译内核时，在运行前设置
`export NESTED_KERNEL=/path/to/starry`，指向 x86_64 ELF。
[外层启动脚本](kvm/compare.sh) 只从 Alpine 镜像读取 BusyBox 和 musl 加载器，
用独立的临时磁盘运行测试。每次调用生成新的启动标识，输出内核、initramfs、
固件与命令行的 SHA-256。一次调用内两轮共用这些输入，分别复制可写 ESP 和 VARS。
两轮均使用 1 个 vCPU、192 MiB、`qemu64,svm=off,enforce`，由内核选择控制台。

- 先跑单线程 TCG，再显式指定 `-accel kvm`。任一轮失败立即退出。
- PID 1 核对启动标识、子进程退出码 42、管道数据和重命名后的文件内容。
  两轮都要求 QEMU 正常退出，KVM 轮另查独立跟踪文件中的 `kvm_create_vcpu`。
- `NESTED_TIME` 记录执行环境的 `/proc/uptime` 差值，覆盖每轮
  `boot.sh` 的文件准备、启动、测例、关机和校验。两轮均通过才输出
  `NESTED_PAIR_PASSED boot=<本次标识>`。

在 `df069981` 和 QEMU 11.1.1 上，Linux 对照两轮通过。StarryOS 内的 TCG 轮通过，
KVM 轮在初始化时报缺少 `KVM_CAP_INTERNAL_ERROR_DATA`，QEMU 退出码为 1。
该组合可用于复现这个问题，目前没有 StarryOS 内的 KVM 耗时。
