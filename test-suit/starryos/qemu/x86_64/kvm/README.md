# StarryOS x86_64 KVM 接口回归

这组用例直接访问 `/dev/kvm`。无 VMX 时检查设备注册，有嵌套 VMX 时实际运行客机并核对寄存器和用户内存。
完整启动演示见 [nested-qemu](../../../../../apps/starry/nested-qemu/README.md)，
计时见[嵌套虚拟化基准](../../../../../benchmarks/starry/qemu/nested-qemu/README.md)。
当前按[首版验证范围](https://github.com/rcore-os/tgoskits/issues/3462#issuecomment-8015800439)测试共享内存。
撤销映射时可能暂停同一地址空间的其他 VM。硬件卸载持续失败会停止宿主，
详见[执行与故障处理](../../../../../docs/design/starry-kvm.md)。

## 1. 普通环境

这里需要区分两种设备不可用的原因。常规 system 配置没有打开 `starry-kernel/kvm`。
本用例专门打开该功能并让外层 QEMU 隐藏 VMX，才能检查内核是否按硬件条件决定创建设备。
两种内核的构建选项不同，无法通过同一内核上的分组启动覆盖。

### 1.1 设备注册

在仓库根目录运行原有的无 VMX 用例。它只检查 [open](c/src/main.c) 的结果，
不需要宿主支持硬件虚拟化。

```sh
cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm
```

[运行配置](qemu-x86_64.toml) 强制使用 TCG 和 `-vmx`。只有打开 `/dev/kvm` 失败且
`errno` 为 `ENOENT` 时才会输出 `KVM_NO_VMX_PASSED`。例如权限拒绝不能算作通过。

### 1.2 内核规则

现有 x86_64 内核测试批次还检查移动槽时发生冲突是否保留原槽，以及写入非法 PAT 后能否保留旧值。
另用真实地址空间和 EPT 观察降权、解除映射和最后一个强引用释放。降权后两个别名
都必须失效，另一用户页保留。最后撤销该页并关闭 EPT，MM 留下的弱引用不能使其继续存活。
这些内核检查不需要真实 VMX。

```sh
cargo xtask ktest qemu -p starry-kernel --arch x86_64 --features kvm
```

模块内测试不能证明客机可以进入，也不能证明 VMM 和客机共享同一份数据。

## 2. 嵌套 VMX 环境

需使用允许嵌套 VMX 的 x86_64 Linux 主机，并向开发容器传入 `--device /dev/kvm`。
[硬件配置](../kvm-vmx/qemu-x86_64.toml) 设置了 `[axbuild] standalone = true`，
可在 `--list` 中找到，默认测试批次不运行。按需发现依赖 [#3421](https://github.com/rcore-os/tgoskits/pull/3421)
引入的配置支持。它通过现有 CMake 和根文件系统叠加层安装程序。

### 2.1 执行与结果

优先使用[前置检查脚本](../kvm-vmx/run.sh)。脚本在缺少硬件条件时打印
`KVM_VMX_SKIPPED` 并返回 77，表示未验证。设备权限不足时报告错误。
已确认硬件条件时也可以直接运行下方第二条命令。

```sh
bash test-suit/starryos/qemu/x86_64/kvm-vmx/run.sh
cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm-vmx
```

执行期间不允许 TCG 回退。只有全部断言通过并完成清理才打印 `KVM_VMX_PASSED`。
程序非零退出会触发 `KVM_TEST_FAILED` 并使 `xtask` 失败，启动失败或超时也不能视为跳过。
外层 StarryOS 配置两个 CPU，内层客机使用单个 vCPU。

在 StarryOS 上，两个子进程继承父进程打开的设备，分别降权到普通用户和进入子用户命名空间。
两者都能查询 API 版本，但 `KVM_CREATE_VM` 必须返回 `EPERM`。随后父进程用同一个描述符创建并运行客机。
这项权限策略只在传入 `--starry` 时检查。

### 2.2 内存槽

[check_memory](../kvm-vmx/c/src/main.c) 先通过 `0x4000` 读取用户页，停机后删除并复用
槽号，移动到 `0x3000`。再尝试移到已占用的 `0x2000`，要求返回 `EEXIST`，且原位置仍可访问。

VMM 把用户页改为 `0x31`，随后一次 `KVM_RUN` 内，客机先读 `0x3000`，再从 `0x2000` 写入
`0x5a`，读回两处并停机。以下四个值都需要核对。

```text
KVM memory: before=0x31 direct=0x5a alias=0x5a after_exit=0x5a
```

若只有 `alias` 仍为 `0x31`，说明退出前两处内容不同。旧复制实现会在这里失败。
后续检查沿用已经访问过这些页的 vCPU 和内存槽。

1. `check_revocation` 先用 `mprotect(PROT_NONE)` 禁止访问，期望 `KVM_RUN` 返回
   `EFAULT` 且指令指针停在原位置。用 `MAP_FIXED` 替换同一地址，恢复运行必须先读到新页的值。
   随后 `fork`，让客机在父进程首次写入，子进程应仍读到原值。
2. `check_live_access` 让客机写入 `0x61`，另一线程读到后回复 `0x62`。
   客机从另一个 GPA 收到回复，再写入 `0x63`。线程此时撤权，客机应停在第二条比较指令。
   恢复权限并写入 `0x64` 后继续原指令，检查读数和停机原因。整个过程有 10 秒闹钟保护。

在 StarryOS 专用的 `--starry` 模式下，第二个线程读到 `0x61` 之后还会对同一个
vCPU 调用 `KVM_RUN`，应立即返回 `EBUSY`。未完成的第一轮仍须收到回复并进入撤权检查。
Linux 对照只测双向读写和权限变化。任一步超时或读数出错都会使整个用例失败。

### 2.3 运行与恢复

另外两个 VM 分别输出 K 和 V，检查未知能力返回 0、重复创建、跨地址空间访问、
端口输入输出、实际 CPUID、中断和关闭 FD 后的运行区映射。StarryOS 用例的第二台 VM
使用受限 MSI 路由，Linux 对照使用两次直接中断注入。

两台 VM 都在端口输入退出后排队一个中断，再设置 `immediate_exit`，连续两次调用
`KVM_RUN`。两次都应返回 `EINTR`。第一次回复应已写入 `RAX`，第二次故意改写回复区，
寄存器仍应保留第一次的值。两次 `RIP` 都指向尚未执行的 `HLT`，`RBX` 为零，栈指针不动。
清除取消标志后，中断处理程序将 `RBX` 加到 1，客机在 `HLT` 后退出。

日志中 `KVM execution: pending IN completed once, IRQ delivered on resume` 表示两台 VM
已完成上述检查，后面仍有第 2.2 节的内存检查。完整通过以 `KVM_VMX_PASSED` 为准。
同一程序还检查以下行为。

- 用户态管理 LAPIC 时，`KVM_GET_MP_STATE` 返回 `RUNNABLE`，设置 `HALTED` 返回 `EINVAL`。
- 客机写入并读回 `IA32_SYSENTER_CS`，VMM 用 `KVM_GET_MSRS` 核对同一个值。读取保留索引时，客机的 `#GP` 处理程序取回故障指令地址。
- VMM 一次写入两项 MSR，第二项使用非法 PAT。返回值应为 1，再次读取时第一项已更新，PAT 仍为原值。
- 客机关闭中断后执行有界循环。宿主进程收到 `SIGALRM` 时，`KVM_RUN` 必须返回 `EINTR`，指令指针应位于循环内。随后缩短循环并重新进入客机，确认它能正常停机。

Linux 上需使用 `ignore_msrs=0`，否则保留 MSR 的异常行为会改变。使用同一份源码复测时从仓库根目录执行。

```sh
src=test-suit/starryos/qemu/x86_64/kvm-vmx/c/src/main.c
bin=$(mktemp)
x86_64-linux-musl-gcc -std=c11 -pthread -static -O2 -Wall -Wextra -Werror "$src" -o "$bin" && timeout 40 "$bin"
```

Linux 对照不经过 StarryOS，不能将它的成功标记算入硬件用例的通过数。

## 3. 已知限制

功能默认关闭，实验范围和已知问题见 [#3462](https://github.com/rcore-os/tgoskits/issues/3462)。
共享页的授权与回收顺序见[设计说明](../../../../../docs/design/starry-kvm.md)。

- 默认构建关闭此功能。仅允许初始用户命名空间中有 `CAP_SYS_ADMIN` 的调用者创建 VM。只在可信实验环境使用。
- 单 vCPU，32 个内存槽，总计最多 256 MiB。EPT 只使用 MM 授权的用户页。同一地址空间内的各台 VM 可独立运行。修改映射前先等待所有旧执行者完成本地失效和卸载。旧页等 TLB 确认完成并解锁后才释放。
- 宿主定时器等外部中断能让客机退出，即使客机已清除 IF。当前没有单独启用 VMX 抢占定时器，依赖宿主中断能正常送达，无法承诺最长响应时间。中断通知发出后仍需等待原 CPU 完成卸载。
- `KVM_INTERRUPT` 和已配置路由的非零电平 `KVM_IRQ_LINE` 共用一个待投递向量。已有向量尚未消费时，再次入队返回 `EEXIST`。MSI 只支持固定投递到 CPU 0。
- 已验证的异常用例是非法 MSR 访问后注入 `#GP`。这里将 VMX 异常位图设为全 1，未处理的异常退出可能返回 `KVM_EXIT_UNKNOWN`。不能据此推断任意客机异常或软件中断均可正常处理。
- 仅验证实模式和 32 位保护模式、普通端口 I/O、有限的 CPUID/MSR 和中断接口。没有完整的内核中断控制器、通用 MMIO、迁移或 64 位通用操作系统支持。接口范围参见 [Linux v6.18 KVM API](https://docs.kernel.org/6.18/virt/kvm/api.html)。
- 关闭 `starry-kernel/kvm` 重新构建并启动即可回退。设备不会修改固件的 VMX 授权。
