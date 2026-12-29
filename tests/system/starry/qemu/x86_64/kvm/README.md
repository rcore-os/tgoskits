# StarryOS x86_64 KVM 接口回归

这里验证[设备入口与执行顺序](../../../../../../docs/design/starry-kvm-entry.md)。先检查没有 VMX 时的行为，再用同一份 C 程序对照 Linux 和 StarryOS。要启动完整内核，见 [nested-qemu](../../../../../../apps/starry/nested-qemu/README.md)。

## 1. 普通开发环境

默认构建关闭 `starry/kvm`。下面第一条命令专门启用此功能，同时让[外层 QEMU](qemu-x86_64.toml) 通过 TCG 隐藏 VMX。[探测程序](c/src/main.c) 必须在打开 `/dev/kvm` 时得到 `ENOENT` 才会输出 `KVM_NO_VMX_PASSED`。后面三条分别验证默认内存路径、仅启用宿主适配时的授权和执行生命周期、以及设备和 VMX 状态处理。三种配置均可在没有嵌套 VMX 的主机上运行。

```sh
cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm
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
| 退出与恢复 | 端口输入只完成一次，中断在恢复后投递，非法 MSR 引发客户机异常。信号打断关闭中断的循环后还能继续执行 |
| 内存 | 两个 GPA 访问同一页，移动 slot 冲突保留原映射。再检查写时复制、运行中撤权、重映射和恢复 |
| 并发与释放 | 同一 vCPU 上第二个运行者得到 `EBUSY`。两台 VM 各自输出 K、V，撤销第一台的访问权后第二台还能停机。关闭 fd 后仍能读已映射的运行页 |
| 跨页 MMIO | 核对通用寄存器同步。错误掩码提前返回 `EINVAL`。跨页读取优先报告第二段，补全后才返回 `EINTR`，再次调用不重复写回 |
| 临时信号掩码 | 线程先屏蔽并挂起 SIGUSR1。为 vCPU 设置全零掩码，无效更新不得覆盖它。运行应返回 EINTR 且 RIP 不变，线程原掩码恢复。用空指针清除覆盖后再运行，客户机能执行 HLT |
| 直接注入中断 | 0、8、15、255 均能入队，256 返回 EINVAL。实际投递由已有的直注用例验证 |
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
