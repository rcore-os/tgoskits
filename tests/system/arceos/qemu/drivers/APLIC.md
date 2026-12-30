# APLIC 延期完成测试

本用例通过 `somehal::irq` 和 `ax_plat::irq::riscv64_hv` 的生产接口，验证客户机取得物理中断完成责任后，APLIC 的屏蔽与退休约束。它运行真实 ArceOS 调度器和双核 QEMU APLIC/IMSIC，不创建状态机替身。

## 1. 来源生命周期

`src/aplic.rs` 独占 QEMU virt 未接线的来源 42，以边沿触发配置到 CPU1。IRQ sink 将平台签发的单次令牌移交给固定在 CPU0 的测试任务，并记录接收核和计数。`complete_guest_external_claim` 通过同步 IPI 在 CPU1 完成确认，并在本地中断重新开放前归还槽和发布空闲状态。用例同时核对实际接收核与完成发布核。

### 1.1 完成责任转移

CPU0 关闭本地中断后，向独占的未接线来源 43 和 44 注入 MSI。[测试](src/aplic.rs)通过 `somehal::irq::handle_irq` 和 `ActiveIrq::forward_external` 取得真实认领，验证丢弃时的自动完成、槽冲突时保留原认领以及同槽复用。另一签发槽即使持有相同来源的真实认领，也无法经正式平台槽完成。失败会返回原令牌，仍可在原槽中完成。测试只在等待硬件 MSI 时轮询，等待上限为三秒。

### 1.2 延期与宿主屏蔽

CPU0 领取来源 43 的第一次 MSI 后，在屏蔽前再次触发同一来源。只读 `stopei` 确认第二次 MSI 已到达 IMSIC。第一次完成前，宿主领取这条 MSI 后将边沿写回已屏蔽的 APLIC 待处理位。第一次完成后，无需再次注入即可领取第二次中断。多个尚未处理的边沿共用一个待处理位，测试不要求逐次计数。

宿主不能禁用客户机持有的来源。收到中断后检查实际 SETIE 位已清零，延期期间的宿主启用请求也必须返回 `Busy`。完成后重新开放，测试入口不再持有可重复使用的令牌。

单独屏蔽空闲来源后，客户机仍可申请该来源。宿主已登记但尚未启用的共享来源要等最后一个动作释放后才能分配。共享登记失败也必须归还本次预留。

### 1.3 退休与迟到完成

`GuestIrqLease::mask` 可以在客体完成前退休来源。来源 44 在 IMSIC 认领与平台移交之间被退休，此时尝试释放必须返回 `Busy`。迟到完成后再次释放应成功，SETIE 必须保持关闭。来源 42 完成后，宿主重新注册和客户机重新申请都必须返回 `Busy`。

### 1.4 首次开放后的目标固定

来源 45 通过普通宿主控制接口配置。首次启用前可以在 CPU0 与 CPU1 间选择目标；向 CPU0 发出 MSI 后，即使屏蔽来源，改投 CPU1 也必须返回 `Busy`，等价的 `Any` 与 CPU0 设置仍可成功。原 MSI 必须由 CPU0 正常领取；领取完成后仍不得迁移，也不能通过客户机激活接口改投 CPU1。该检查验证 `SourceState::Enabled` 和 `SourceState::Masked` 都会保留首次启用时的目标，恢复旧实现时在“masked source migrated with an old MSI outstanding”处失败。

### 1.5 批量申请失败

先用 `GuestIrqLease` 成组申请空闲的来源 43 和宿主的来源 45。申请须返回 `Busy`，并且 43 仍处于屏蔽状态。随后申请 43 和 44，两路都须成功。逐个启用再回滚会退休 43，导致第二次申请失败。

## 2. 执行入口

构建、发现和 QEMU 执行共用项目运行器。RISC-V CPU 合约 CI 同时选择本 drivers 用例，panic 和超时都会使外层命令失败。

### 2.1 定向运行

在仓库根目录执行下面的入口，运行器从 `suite.toml` 选择 `riscv-aia` 批次的构建与 QEMU 配置。`src/aplic.rs::run()` 完成所有断言后返回，由统一薄入口输出当前批次与选择对应的 `DRIVERS_BATCH_OK`。成员中的 `APLIC_DEFERRED_STATE_OK` 只保留为诊断标记。

```bash
cargo xtask arceos test qemu --arch riscv64 --test-group drivers --test-case aplic
```

### 2.2 证明边界

此用例验证边沿注入的真实中断链路及完成交错。客户机物理磁盘 IRQ 与持续电平重采样由 `tests/system/axvisor/qemu/riscv64/aplic-passthrough` 验证。设备 DMA 停稳和 K3 实板时序需要独立证据。
