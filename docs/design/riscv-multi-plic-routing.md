# RISC-V 多 PLIC 中断路由

## 1. 实例与 CPU 路由

每个 PLIC 由自己的 `IrqDomain` 标识，domain 的 owner 对应设备树中的控制器设备；domain 相同的硬件 source 才是同一个 IRQ。`irq::domain_by_kind_fast(RiscvPlic)` 仅在 PLIC 唯一时返回 domain，多实例时返回 `None`，避免调用方按 kind 猜选控制器；已知 domain 则由 `intc_by_domain()` 定位对应 owner。

### 1.1 Context 身份

`parse_supervisor_contexts()` 保留原始 `interrupts-extended` pair 顺序：每读完一组 phandle/interrupt pair，context ordinal 前进一次，包括非 S-mode external pair。只有能通过 `someboot::smp::cpu_id_to_idx()` 映射到逻辑 CPU 的 S-mode external context 才加入该 PLIC 的 CPU/context 表。一个 CPU 在同一 PLIC 或不同 PLIC 上重复绑定都必须拒绝。

### 1.2 路由冻结

`probe_plic()` 在 PreKernel 阶段清理来源使能并复位已识别的 PLIC contexts，同时登记该实例的 domain 与 CPU/context 表。`irq::init_boot_irqs()` 在 PreKernel IRQ 探测完成后调用 `PlatOp::finish_boot_irq_probe()`；RISC-V 实现此时一次性发布不可变 CPU→PLIC 路由。只有发布成功且当前 CPU 有 endpoint 后才开放 `sie.SEXT`。运行时外部 IRQ 按当前逻辑 CPU 选中唯一 endpoint，不在硬中断路径查找 rdrive 或获取控制器锁。

## 2. Claim 与完成所有权

普通 PLIC claim 由 `PlicRouting::claim_current()` 选中实例后调用该实例原有的 `claim_current()`。`PlicClaim` 保存完成所需的 `PlicIrqHandler`、domain、context 和 source，`ActiveIrq` 正常销毁时通过同一 handler 完成原 claim；affinity 与 source 校验则通过 `IrqId.domain` 在控制面定位实例。

### 2.1 普通 ArceOS 路径

`irq::domain_is_kind()` 对已知 PLIC domain 逐实例判断；其他控制器仍遵循单实例规则。`domain_by_kind()` 在多个 PLIC 时不返回任一实例。这样 IRQ identity、claim ownership 和控制器操作都不会依赖设备探测顺序或裸 source 的全局唯一性。

### 2.2 Hypervisor 限制

当前 Axvisor/HV 延迟转交的 `RiscvPlicClaim` 只携带 source/context，完成接口没有 PLIC controller identity。因而 `probe_plic()` 在 `hv` 下明确拒绝第二个 PLIC；不能把普通 ArceOS 的多实例路由误认为 HV 已支持多实例。未来若扩展该能力，必须先让转交与完成契约共同携带 controller/domain identity。
