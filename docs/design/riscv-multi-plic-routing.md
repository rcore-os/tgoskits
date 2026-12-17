# RISC-V 多 PLIC 中断路由

普通操作系统可以使用多个 PLIC。每个控制器都有自己的 `IrqDomainId`，`IrqId` 则由域和控制器本地来源号组成。两个域上的同号来源是两个不同的 IRQ；CPU 的 `scause` 和客户机的虚拟来源号也不属于这两个域。

## 1. 实例与路由

`somehal::irq::init_boot_irqs()` 先同步探测并注册控制器，再发布 CPU 入口。运行时控制面和硬中断依赖同一套身份，但使用不同的查找路径。

### 1.1 控制面

FDT 来源经实际的 interrupt-parent 解析到 `rdif_intc::Intc`。`intc_by_domain()` 通过域定位 owner，并核对能力的 `Intc::domain()`，不按控制器 kind 或探测顺序猜实例。静态控制器根域在启动探测后封口；运行时 MSI 域和路由不随静态拓扑封口。

### 1.2 CPU 入口

PLIC 保留 `interrupts-extended` 中所有 pair 的原始序号；只把可用的 S-mode external context 按逻辑 CPU 绑定进 `CpuEndpoints`。启动先清理固件遗留使能位和阈值，发布表后才允许有 endpoint 的 CPU 开启 `sie.SEXT`。`claim_external_irq()` 直接查询当前 CPU 的 endpoint，不搜索 rdrive 或控制面注册表；现有级联路由另有 IRQ-save 同步。

## 2. 完成与验收

完成操作属于取得 claim 的控制器和 context，而不属于发起完成操作的 CPU。亲和性改变或屏蔽来源都不会把已取得的 claim 迁到另一个 context。

### 2.1 宿主与客户机

`RiscvPlicClaim` 持有宿主 `IrqId` 和原始完成目标。普通宿主 IRQ 在处理结束后完成；HV 直通经显式 host/guest 绑定转交 claim，客户机 EOI 或停止清理消费原 claim，不能用虚拟来源号反查宿主。HV 仍限单 PLIC，不能把普通系统的多实例支持理解为多 PLIC 直通支持。

### 2.2 验收边界

ArceOS 的 `plic0-uart-rx` 和 `virtio-plic-routing` 使用双 socket QEMU 的 NS16550 和 VirtIO-MMIO，在两台不同的 PLIC 上分别验证 CPU 路由和连续中断。本地两例通过。StarryOS 用板卡 initramfs 在 QEMU 设备树上进入过 shell；该夹具在部分启动 hart 排列下出现过命令回显后交互未完成的偶发，需与实板结果分开判断。高 DDR 实际分配、实体板卡各 hart 上线和真实 HV 设备直通未验收。
