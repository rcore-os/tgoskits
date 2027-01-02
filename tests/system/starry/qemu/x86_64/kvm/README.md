# StarryOS x86_64 KVM 接口回归

这里验证[设备入口与执行顺序](../../../../../../docs/design/starry-kvm-entry.md)。先检查没有硬件虚拟化支持时的行为，再用同一份 C 程序对照 Linux 和 StarryOS。要启动完整内核，见 [nested-qemu](../../../../../../apps/starry/nested-qemu/README.md)。

## 1. 普通开发环境

默认构建关闭 `starry/kvm`。普通开发机可以用 TCG 分别检查设备是否可见，以及不同功能组合下的内核行为。

### 1.1 隐藏硬件能力

这条命令启用 `starry/kvm`，同时让[外层 QEMU](qemu-x86_64.toml) 隐藏 VMX 和 SVM，避免 TCG 的 CPU 模型提供另一种虚拟化扩展。[探测程序](c/src/main.c) 必须在打开 `/dev/kvm` 时得到 `ENOENT`，才会输出原有的成功标记 `KVM_NO_VMX_PASSED`。

```sh
cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm
```

### 1.2 内核功能组合

三条命令依次验证默认内存路径、启用宿主适配后的授权与执行生命周期，以及设备和 VMX 状态处理。它们都不要求宿主机开启嵌套虚拟化。

```sh
cargo xtask ktest qemu -p starry --arch x86_64
cargo xtask ktest qemu -p starry --arch x86_64 --features virt
cargo xtask ktest qemu -p starry --arch x86_64 --features kvm
```

## 2. 真实 VMX 执行

在允许嵌套 VMX 的 x86_64 Linux 主机上给开发容器传入 `--device /dev/kvm`。需要对该设备有读写权限。手动运行[双核用例](../kvm-vmx/qemu-x86_64.toml)，它不会进入默认测试批次。脚本返回 77 表示硬件条件不足，不能算通过。

```sh
bash tests/system/starry/qemu/x86_64/kvm-vmx/run.sh
```

[测试程序](../kvm-vmx/c/src/main.c) 在 StarryOS 中带 `--starry` 执行。只有全部断言通过才输出 `KVM_VMX_PASSED`。

| 场景 | 观察点 |
| --- | --- |
| 设备和权限 | 检查版本、能力、描述符标志和 MSR 列表。降权或进入子用户命名空间后，继承系统 fd 也不能创建 VM |
| TSS 地址上界 | `check_guest` 确认三页预留区恰好止于 4 GiB 时可用，越界一页返回 `EINVAL` |
| 退出与恢复 | 端口输入只完成一次，中断在恢复后投递。信号打断关闭中断的循环后还能继续执行 |
| CPUID 地址宽度 | `check_cpuid_widths` 检查默认 36/48，拒绝 40/48、32/48 和 36/57 并逐项读回原表。重复的冲突叶也要拒绝，缺少地址叶的表可原样读回。通过后输出 `KVM_CPUID_WIDTHS_PASSED` |
| CR3 边界 | `check_long_mode` 先导入 `(1ULL << 36) - 4096`，再尝试将 CR3 设为 `1ULL << 36`。后者返回 `EINVAL`，读回的 CR3 仍是前一个值 |
| 64 位入口 | `check_long_mode` 比较直接导入和保护模式切换两条路径。端口输入 0x42 后均须在 `RIP=0xffff800000001230` 停机，检查 `EFER=0x500` 和 `R8=0x0807060504030743`。缺少 PAE 或 LMA 的导入返回 `EINVAL` 且保留原值。客户机清除 CR4.PAE 时，`check_long_fault` 核对 `#GP(0)` 的异常栈和故障 RIP |
| 长模式设备访问 | `check_long_syscall` 检查 SYSCALL 的入口与标志掩码、SWAPGS 和 CR2、CR8。CR8 从 3 降至 1 时，核对 `KVM_EXIT_SET_TPR` 及下一条指令的 RIP，恢复后执行 HLT。让用户态依次补全 MOV、TEST、OR、AND，覆盖以 R12 为基址访问 I/O APIC 的选择和数据寄存器、以缩放索引读取本地 APIC 中断位图，核对每次 MMIO 的 GPA、方向、长度、写回值及最终寄存器 |
| 异常投递 | `check_resume` 核对非法 MSR 触发的 `#GP` 和 `UD2` 触发的 `#UD`。后者必须从栈中读出故障地址 `0x120d`，在处理程序停机后得到 `RIP=0x1302` |
| 中断状态 | `check_mmio` 在首次进入前通过共享页置位 IF 并立即退出。`check_mmio_fragments` 在两次写分片之间通过 `KVM_SET_REGS` 清除 IF。两次都核对 `if_flag` 和 `ready_for_interrupt_injection` |
| 临时中断屏蔽 | `check_interrupt_shadow` 核对 `STI; HLT` 和 `MOV SS; HLT` 返回时 IF 和 ready 均为 1。第一次 HLT 后排入的中断应先于下一条普通指令执行。`STI; IN` 补全后立即退出，不再次进入客户机也应看到 ready 为 1 |
| 内存 | 两个 GPA 访问同一页，移动 slot 冲突保留原映射。再检查写时复制、运行中撤权、重映射和恢复 |
| 并发与释放 | 同一 vCPU 上第二个运行者得到 `EBUSY`。两台 VM 各自输出 K、V，撤销第一台的访问权后第二台还能停机。关闭 fd 后仍能读已映射的运行页 |
| 跨页 MMIO | 核对通用寄存器同步。错误掩码提前返回 `EINVAL`。跨页读取优先报告第二段，补全后才返回 `EINTR`，再次调用不重复写回 |
| 临时信号掩码 | 线程先屏蔽并挂起 SIGUSR1。为 vCPU 设置全零掩码，无效更新不得覆盖它。运行应返回 EINTR 且 RIP 不变，线程原掩码恢复。用空指针清除覆盖后再运行，客户机能执行 HLT |
| 直接注入中断 | 0、8、15、255 均能入队，256 返回 EINVAL。`check_irq_delivery` 验证立即退出和进入前内存授权失败时保留待投递中断 |
| 中断投递后的退出错误 | 客户机处理一次中断，修改 ES 后执行 `OUTSB`。StarryOS 返回 `EOPNOTSUPP`，Linux 返回端口写退出。两边都要读到新的 ES，恢复执行后计数仍为 1，下一向量也能投递一次 |
| 非整宽 MMIO 分片 | 从 0x6ffd 读 4 字节，写到 0x7ffd。每次访问分成长度为 3 和 1 的两段。逐段检查地址和字节，最后确认 EAX 为 0x44332211 |

撤销运行中页权限时，客户机正在循环执行 CMP 和 JNE。Linux 发生数据访问错误时停在 CMP。StarryOS 还可能在 CMP 与 JNE 之间收到核间中断，卸载后因整张二级页表无法重新授权而返回 EFAULT。这种情况下只接受零标志已清除、即将跳回 CMP 的 JNE。恢复权限后必须读到 0x64，零标志置位并精确停在 HLT 后一字节。

## 3. Linux 对照

在可访问 Linux KVM 的 x86_64 主机上运行下列命令。保留 MSR 的异常检查需要 `ignore_msrs=0`。不要传 `--starry`，该参数还会检查 StarryOS 特有的权限、撤权错误码、并发调用和中断路由。

```sh
src=tests/system/starry/qemu/x86_64/kvm-vmx/c/src/main.c
bin=$(mktemp)
trap 'rm -f "$bin"' EXIT
x86_64-linux-musl-gcc -std=c11 -pthread -static -O2 -Wall -Wextra -Werror "$src" -o "$bin" && timeout 40 "$bin"
```

Linux 的结果只作为接口对照。只有第二节能证明 StarryOS 完成了嵌套硬件执行。

## 4. 双后端对照

比较 VMX 和 SVM 时，先固定内核和用户程序的版本，再分别记录实际执行方式。两个版本都打印通过标记，也可能只因旧程序少检查了一个条件。对照时要保留测试用例的输出和外层 QEMU 命令。

### 4.1 确认测试输入

在两台主机上分别从仓库根目录记录提交、工作区差异、处理器和嵌套开关。两端应编译同一份[用户程序](../kvm-vmx/c/src/main.c)。如果使用了本地补丁，还需保留补丁或对应的源码树编号。

```bash
git rev-parse HEAD
git status --short
sha256sum tests/system/starry/qemu/x86_64/kvm-vmx/c/src/main.c
grep -m1 'model name' /proc/cpuinfo
grep -H . /sys/module/kvm_*/parameters/nested
qemu-system-x86_64 --version
```

Intel 运行第 2 节的 `kvm-vmx/run.sh`。含 SVM 后端的版本在 AMD 上运行 `bash tests/system/starry/qemu/x86_64/kvm-svm/run.sh`。若当前版本缺少对应入口，记录未提供。若脚本因缺少嵌套能力返回 77，记录跳过。外层 QEMU 使用 `accel=tcg` 时，即使客户机能看到 SVM，也只记录软件模拟结果。

### 4.2 核对执行结果

每个后端单列一份结果。下表的 SVM 入口和通过标记来自 [AMD 后端 PR #3746](https://github.com/rcore-os/tgoskits/pull/3746)。把[设备层](../../../../../../kernels/starry/src/pseudofs/dev/kvm/mod.rs)的 `extension` 返回值与功能实测分开。比如外层 `-smp 2` 可以用来检查并发进入同一个 vCPU，不能证明一台内层 VM 支持两个 vCPU。

| 核对项 | VMX 硬件运行 | SVM 硬件运行 |
| --- | --- | --- |
| 外层 QEMU | `accel=kvm`、`host,+vmx` | `accel=kvm`、`host,+svm` |
| 共享用例 | `KVM_VMX_PASSED` | `KVM_SVM_PASSED` |
| 中断计数与时序 | `count=1` 和三个时序值均为 1 | 与 VMX 相同 |
| 嵌套启动 | 简易 VMM、内层 KVM 和 TCG 分开记录 | 与 VMX 相同 |

`check_irq_delivery` 确认中断只投递一次。`check_interrupt_shadow` 还检查中断有没有迟到。若 `count=1` 但 `IRQ first=0`，说明 HLT 后的第一条普通指令还没看到这次中断。同时核对 `HLT ready=1` 和 `IN ready=1`，分别检查停机和输入补全后是否已解除临时屏蔽。

按 [nested-qemu 的启动步骤](../../../../../../apps/starry/nested-qemu/README.md) 运行 `--kvm`。[check.c](../../../../../../apps/starry/nested-qemu/kvm/check.c) 先后调用 [boot_qemu](../../../../../../apps/starry/nested-qemu/kvm/qemu.c) 两次，每次启动一个 QEMU 进程。第一次只指定 `-enable-kvm`，第二次指定 `-accel tcg`。两次都应输出 `FQK` 并以 85 退出。单看 `FQK` 无法判断走了哪条路径，也无法说明加速幅度。

### 4.3 复跑 AxVisor

在同一台主机上选定对应后端，用同样的配置分别运行基线和待测版本。Intel 使用 `vmx`，AMD 使用 `svm`。两边共用 smoke 和 functional，VMX 另有 web-ui。

```bash
backend=vmx
cases="qemu/x86_64/$backend/smoke,qemu/x86_64/$backend/functional"
if [ "$backend" = vmx ]; then
    cases="$cases,qemu/x86_64/vmx/web-ui"
fi
cargo xtask axvisor test qemu --arch x86_64 --test-case "$cases"
```

对照日志中的内核和 initramfs 校验值、QEMU 参数、退出码及最后到达的检查点。functional 按 [VMX 顺序](../../../../axvisor/qemu/x86_64/vmx/functional/boot-group.toml) 或 [SVM 顺序](../../../../axvisor/qemu/x86_64/svm/functional/boot-group.toml) 共用一次启动。若首项超时，后续未执行项单列。即使两个版本在相同位置超时，该组也没有通过。
