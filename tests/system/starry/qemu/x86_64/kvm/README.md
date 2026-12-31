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

三条命令依次验证默认内存路径、启用宿主适配后的授权与执行生命周期，以及设备与 VMX/SVM 状态和四级 NPT 契约。它们都不要求宿主机开启嵌套虚拟化。

```sh
cargo xtask ktest qemu -p starry --arch x86_64
cargo xtask ktest qemu -p starry --arch x86_64 --features virt
cargo xtask ktest qemu -p starry --arch x86_64 --features kvm
```

## 2. 真实 VMX 与 SVM 执行

在允许嵌套 VMX 或嵌套 SVM（需同时具备 `npt` 与 `nrip_save`）的 x86_64 Linux 主机上给开发容器传入 `--device /dev/kvm`。需要对该设备有读写权限。按宿主处理器手动运行对应的双核用例（[VMX](../kvm-vmx/qemu-x86_64.toml) 或 [SVM](../kvm-svm/qemu-x86_64.toml)），两者均不会进入默认测试批次。脚本返回 77 表示硬件条件不足，不能算通过。

```sh
bash tests/system/starry/qemu/x86_64/kvm-vmx/run.sh
bash tests/system/starry/qemu/x86_64/kvm-svm/run.sh
```

两个入口编译同一份[测试程序](../kvm-vmx/c/src/main.c)并在 StarryOS 中带 `--starry` 执行。只有全部断言通过才分别输出 `KVM_VMX_PASSED` 或 `KVM_SVM_PASSED`。

| 场景 | 观察点 |
| --- | --- |
| 设备和权限 | 检查版本、能力、描述符标志和 MSR 列表。降权或进入子用户命名空间后，继承系统 fd 也不能创建 VM |
| TSS 地址上界 | `check_guest` 确认三页预留区恰好止于 4 GiB 时可用，越界一页返回 `EINVAL` |
| 退出与恢复 | 端口输入只完成一次，中断在恢复后投递。信号打断关闭中断的循环后还能继续执行 |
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
