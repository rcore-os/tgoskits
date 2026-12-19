# 在 StarryOS 里运行 KVM 客机

此用例覆盖 x86_64 的实验性 `starry-kernel/kvm` 功能。没有 VMX 的机器也可以跑常规检查。要验证硬件执行，外层 Linux 必须允许嵌套 VMX，外层 QEMU 用 `-cpu host,+vmx,-la57,enforce` 启动 StarryOS。内层的原版 QEMU 6.2 和简易用户态 VMM 都通过 StarryOS 的 `/dev/kvm` 启动同一份 FreeRTOS 内核。

接口取舍、内存所有权和中断处理见[设备设计](../../../../../docs/design/starry-kvm.md)。

## 常规 CI 可以验证什么

```sh
cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm
cargo xtask ktest qemu -p starry-kernel --arch x86_64 --features kvm
```

第一条命令用 TCG 隐藏 VMX。即使内核打开了功能开关，打开设备也必须得到 `ENOENT`。通过标记为 `KVM_NO_VMX_PASSED`。

第二条命令在现有的 x86_64 内核测试批次中运行两项回归。移动内存槽发生冲突时，原槽应保留，删除后同一地址才可复用。客机写入非法 PAT 时，原先的 64 位值应保持不变，供 VMM 恢复状态用的占位 MSR 也不能被客机读出。

普通 CI 无法验证硬件进出客机、EPT 写回和内层 QEMU 启动。修改这些路径时还要在有嵌套 VMX 的机器上运行下面的脚本。相关方案见 [#3462](https://github.com/rcore-os/tgoskits/issues/3462)。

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

### 最小客机停机后的检查

- 用户态管理 LAPIC 时，`KVM_GET_MP_STATE` 返回 `RUNNABLE`，设置 `HALTED` 返回 `EINVAL`。
- 客机写入并读回 `IA32_SYSENTER_CS`，VMM 用 `KVM_GET_MSRS` 核对同一个值。读取保留索引时，客机的 `#GP` 处理程序取回故障指令地址。
- VMM 一次写入两项 MSR，第二项使用非法 PAT。返回值应为 1，再次读取时第一项已更新，PAT 仍为原值。
- 客机关闭中断后执行有界循环。宿主进程收到 `SIGALRM` 时，`KVM_RUN` 必须返回 `EINTR`，指令指针应位于循环内。随后缩短循环并重新进入客机，确认它能正常停机。

如果在 Linux 上单独对照，需使用 KVM 默认的 `ignore_msrs=0` 策略。忽略未知 MSR 的主机会改变保留索引的异常行为。

### 内层 QEMU 的性能对照

两组均使用同一份固件、1 个 vCPU、8 MiB RAM 和 486 CPU 模型。默认每次进行一千万次队列传递，也可以在命令前加 `QUEUE_ROUNDS=1000000` 复跑短负载。每组先预热一次，随后交替运行五次。在 StarryOS 内从 fork 前到 waitpid 返回，用单调时钟测量全程，单位为微秒。排除 sample=0 后分别取中位数，TCG 中位数除以 KVM 中位数为加速比。正确性标记不代表性能达标。

## 使用边界

- 默认构建关闭此功能。仅允许初始用户命名空间中有 `CAP_SYS_ADMIN` 的调用者创建 VM。只在可信实验环境使用。
- 单 vCPU，32 个内存槽，总计最多 256 MiB。用户内存通过受检复制按页导入，退出时写回。运行期间不要在其他线程修改或取消映射，不能依赖并发共享内存语义。
- 宿主定时器等外部中断能让客机退出，即使客机已清除 IF。当前没有单独启用 VMX 抢占定时器，依赖宿主中断能正常送达，无法承诺最长响应时间。运行未结束时，同一台 VM 的内存槽修改会等待。
- 仅验证实模式和 32 位保护模式、普通端口 I/O、有限的 CPUID/MSR 和中断接口。MSI 仅支持投递到 CPU 0 的固定向量。没有完整的内核中断控制器、通用 MMIO、迁移或 64 位通用操作系统支持。接口范围参见 [Linux KVM API](https://docs.kernel.org/virt/kvm/api.html)。
- 关闭 `starry-kernel/kvm` 重新构建并启动即可回退。设备不会修改固件的 VMX 授权。
