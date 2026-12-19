# 在 StarryOS 里运行 KVM 客机

此用例只覆盖 x86_64 的实验性 `starry-kernel/kvm` 功能。外层 Linux 必须允许嵌套 VMX，外层 QEMU 用 `-cpu host,+vmx,-la57,enforce` 启动 StarryOS。内层运行原版 QEMU 6.2 和一个简单的用户态 VMM。两者都通过 StarryOS 的 `/dev/kvm` 启动同一份 FreeRTOS 内核。

## 先检查没有 VMX 的机器

```sh
cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm
```

常规测试用 TCG 隐藏 VMX，即使内核打开了功能开关，程序也必须得到 `ENOENT`。通过标记为 `KVM_NO_VMX_PASSED`。普通 CI 不需要嵌套虚拟化。

## 在有 VMX 的机器上验证

先在宿主上检查 `/dev/kvm` 可读写，`/sys/module/kvm_intel/parameters/nested` 为 `Y` 或 `1`。容器运行时还要传入 `--device /dev/kvm`。参见 [Linux 嵌套虚拟化文档](https://docs.kernel.org/virt/kvm/x86/running-nested-guests.html)。

### 准备内层 QEMU

在独立的 Ubuntu 22.04 x86_64 环境安装发行版的 `qemu-system-x86`。下面的命令收集可执行文件、同版本 TCG 模块、固件和动态库。在空目录执行，将整个 `qemu62` 拷贝到构建环境。实测版本为 `1:6.2+dfsg-2ubuntu6.32`。新版 QEMU 可能要求更多 KVM 能力。

```bash
set -eu
mkdir -p qemu62/lib
cp -L /usr/bin/qemu-system-x86_64 qemu62/
cp -L "$(find /usr/lib -name accel-tcg-x86_64.so -print -quit)" qemu62/
cp -L "$(find /usr/share -name kvmvapic.bin -print -quit)" qemu62/
cp -L /lib64/ld-linux-x86-64.so.2 qemu62/lib/
ldd /usr/bin/qemu-system-x86_64 | awk '$2 == "=>" && $3 ~ /^\// {print $3}' |
    xargs -r cp -L -t qemu62/lib/
```

### 构建并运行

在包含 `gcc`、`objcopy`、`x86_64-linux-musl-gcc`、`debugfs` 和项目工具链的环境中，从仓库根目录执行。把以下三个参数换成实际路径。BusyBox 镜像沿用项目的 tgosimages 下载缓存。

```bash
curl -fL https://codeload.github.com/FreeRTOS/FreeRTOS-Kernel/tar.gz/refs/tags/V11.2.0 -o /tmp/freertos.tar.gz
case_dir=test-suit/starryos/qemu/x86_64/kvm
bash "$case_dir/nested/run.sh" /path/to/qemu62 /tmp/freertos.tar.gz \
    "$TGOS_IMAGE_DOWNLOAD_DIR/rootfs-x86_64-busybox.img.tar.xz"
```

脚本校验源码包的 SHA-256，从 [FreeRTOS-Kernel V11.2.0](https://github.com/FreeRTOS/FreeRTOS-Kernel/tree/V11.2.0) 编译原版 `tasks.c`、`queue.c` 和 `list.c`，链接本目录的 IA-32 协作式移植。内核从复位向量进入保护模式，使用静态内存和两个任务，不依赖时钟中断。脚本每次新建临时磁盘，逐个回读核对注入的文件，再用 `cargo xtask starry test qemu` 运行。原镜像保持不变。

1. `KVM_VMX_PASSED` 要求两台独立虚拟机分别输出 K 和 V，核对端口输入、内存回写、CPUID 表与实际指令结果、寄存器、单次中断投递、HLT、跨地址空间拒绝和描述符关闭后的映射。第一次用 `KVM_INTERRUPT`，第二次通过受限 MSI 路由注入。Linux 上可单独编译 `c/src/main.c` 并无参数运行，采用两次直接注入。
2. `FREERTOS_VMM_PASSED` 要求简单 VMM 收到完整的 `FQK` 和退出值 42，并读回保护模式的段状态。F 代表创建好任务和队列，Q 代表两任务逐个核对了队列传递的序号，K 代表整数运算校验通过。
3. `QEMU_NESTED_KVM_PASSED` 要求内层 QEMU 的 `-enable-kvm` 和 `-accel tcg` 每次都输出 `FQK`，通过 `isa-debug-exit` 退出并返回 85。KVM 使用用户态中断控制器，任一启动失败都会中止。没有自动回退。

两组均使用同一份固件、1 个 vCPU、8 MiB RAM 和 486 CPU 模型。默认每次进行一千万次队列传递，也可以在命令前加 `QUEUE_ROUNDS=1000000` 复跑短负载。每组先预热一次，随后交替运行五次。在 StarryOS 内从 fork 前到 waitpid 返回，用单调时钟测量全程，单位为微秒。排除 sample=0 后分别取中位数，TCG 中位数除以 KVM 中位数为加速比。正确性标记不代表性能达标。

## 使用边界

- 默认构建关闭此功能。仅允许初始用户命名空间中有 `CAP_SYS_ADMIN` 的调用者创建 VM。只在可信实验环境使用。
- 单 vCPU，32 个内存槽，总计最多 256 MiB。用户内存通过受检复制按页导入，退出时写回。运行期间不要在其他线程修改或取消映射，不能依赖并发共享内存语义。
- 仅验证实模式和 32 位保护模式、普通端口 I/O、有限的 CPUID/MSR 和中断接口。MSI 仅支持投递到 CPU 0 的固定向量。没有完整的内核中断控制器、通用 MMIO、迁移或 64 位通用操作系统支持。接口范围参见 [Linux KVM API](https://docs.kernel.org/virt/kvm/api.html)。
- 关闭 `starry-kernel/kvm` 重新构建并启动即可回退。设备不会修改固件的 VMX 授权。
