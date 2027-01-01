# ArceOS Arm SMMUv3 PCI DMA 设计

本设计以 QEMU 11.1.1 的 Arm `virt,iommu=smmuv3` 和本地 Linux 7.1 的 Arm SMMUv3 Stage 1 驱动为首轮边界。目标是让 ArceOS 中固件声明受 IOMMU 管理的 PCI 设备通过 `dma-api` 获得真实 IOVA，并让 NVMe 数据 DMA 与 MSI-X 写入都经过同一个设备域。该能力属于内存隔离和 `unsafe` 生命周期的高风险变更，合入前需要 DMA、PCI、中断和 Arm SMMU 领域审查。

## 1. 行为与范围

`virt` 的 PCI root complex 通过 `iommu-map` 将 requester ID 路由到 SMMU StreamID。PCI 适配层根据固件路由选择 `DeviceDma` 的 Direct 或 Translated 后端，NVMe 等驱动只接收设备 DMA 能力。首轮运行基准是单个 FDT PCI root complex、4 KiB 页、Stage 1、SSID 0 和 QEMU 实现。PASID、stall、热换域和其他 IOMMU 后端不在本轮承诺内。

DMA 0.11 增加 ACPI 发现入口，复用同一硬件后端，不把固件解析当成实机验收。只接管 IORT 描述的、由 PCI 独占的单个通用 SMMUv3。控制器仍在运行、与非 PCI 设备共享、有保留映射或需型号特例时，不重置控制器。硬件必须支持一致的表遍历；这与端点数据是否一致是两件事。

按段号、实际桥路径和 RID 查表，只有 ITS 路由时不能据此判为地址转换。命中 SMMUv3 时先关闭端点总线主控，检查 `_CCA` 和 IORT 数据一致性是否冲突、是否另需尚不支持的 `_DMA` 窗口组合，再按控制器资源及 StreamID 绑定域。设备地址须同时满足根桥 `MemoryAddressLimit`、后端 IOVA 范围与设备掩码。缺提供者或绑定失败均不得切换到直连。DMAR 可以识别需要 VT-d 的设备，但本轮不提供 VT-d 后端。

### 1.1 成功标准

NVMe 在 SMMU 域中完成实际读写，`DeviceDma::info()` 表示 `Translated`，设备看到的 IOVA 与物理地址不同，且无意外 SMMU fault。`iommu-testdev` 在映射存在时访问成功、映射不存在或已解除时访问被拒绝，EVTQ 记录可解释的故障。固件给设备指定 IOMMU 时，控制器初始化、StreamID 解析或绑定失败必须令该设备探测失败，不能退回 Direct DMA。

### 1.2 方案选择

保持 Direct DMA 只能满足未启用 IOMMU 的旧配置；只改 `DmaDomainId` 元数据会把物理地址错当 IOVA；只做 SMMU 表项而不接入 `dma-api` 则无法覆盖 NVMe 真实缓冲区。选用独立的可移植 SMMUv3 硬件驱动、窄 IOMMU 域能力和 ArceOS PCI 适配层，使页表、设备发现和 DMA 缓冲区分别有清楚的所有者。

## 2. 所有权与地址流

SMMUv3 驱动持有 CMDQ、EVTQ、Stream Table、ASID、Context Descriptor 与 Stage 1 页表。PCI 适配层解析 FDT 并为每个 RID 取得 StreamID，绑定后保存该设备独立的 `AttachedDomain`。`dma-api` 的设备后端持有域的共享引用及 IOVA 分配记录，DMA 资源的销毁必须先解除翻译并同步 TLB，再交还 IOVA 和物理页。

可移植 `Smmu` 只通过 `&mut self` 执行绑定、映射、失效同步和 EVTQ 排空，不实现内部自旋锁或共享域对象。ArceOS 的 PCI 适配层用 `ax-sync::RawSpinLock` 串行化这些事务，并实现 `rdif-iommu` 的共享控制器和域接口；`AttachedDomain` 保存 StreamID 与绑定时取得的域标识。当前 EVTQ 只在任务上下文排空，没有硬中断调用该锁。锁持有期间不调用上层回调；SMMU 启用后控制内存不能在没有设备停止协议时释放，因此驱动保留其控制内存至启动周期结束。

### 2.1 正常数据路径

下图中的 `PciInfo`、`DeviceDma`、`AttachedDomain` 是边界对象。`dma-api` 返回的 `DmaAddr` 始终是设备可见地址；SMMU 控制队列自身使用物理地址，不能递归通过受管理的 PCI 域。

```mermaid
flowchart LR
    FDT[PCI iommu-map] --> PCI[PciInfo 与 RID]
    PCI --> BIND[AttachedDomain]
    BIND --> DMA[DeviceDma 共享后端]
    DMA --> IOVA[IOVA 分配和映射记录]
    IOVA --> PT[Stage 1 页表]
    PT --> DEV[NVMe 或测试设备]
```

控制器先建立控制队列与 Stream Table；设备绑定时发布 CD[0] 和 STE，完成配置失效与 `CMD_SYNC`。后续 DMA 分配先取得物理页和符合设备 mask 与域 aperture 的 IOVA；由于 PTE 暴露整页，OS 适配层在发布任何 PTE 前清零并同步全部物理页，包括请求长度之外的尾部，再建立逐页映射。PCI bus mastering 只在绑定成功后启用。Streaming DMA 在设备访问前后仍根据 `DmaCoherency` 和方向执行缓存同步。映射返回失败时逐步撤销已建 PTE；只有失效同步成功后才释放地址或缓冲区。

S1 叶描述符从同一 Context Descriptor MAIR 选择三种实际内存类型：普通 WB RAM、Normal NC RAM 和 Device MMIO。普通非一致 WB 分配在写第一个 PTE 前 clean 整个已清零的映射范围，后续数据访问另按 DMA 方向维护。NC 请求必须同时有真实 Host 属性 owner 和域的 NC 映射能力；这个 SMMUv3 模式使用 MAIR[0] `0x44` 与 Normal Inner Shareable，不支持该属性的域在分配前明确拒绝，不回退为 WB 或 Device。平台未接实际 NC provider 时，不能把编码检查当作 NC 端到端验收。

### 2.2 MSI-X 路径

`PciIrqLease` 在 MSI-X 表可对设备生效前，为中断控制器 doorbell 物理页建立写入映射。`rdif-msi::MsiMessage.address` 的页内偏移保持不变，表项中写入映射后的 IOVA。`allocate()` 与后续 `enable()` 或 `enable_source()` 重新编程表项时使用同一映射。首版的 PCI 域常驻，租约释放后也保留 doorbell 映射至域结束；仅屏蔽向量无法证明在途 MSI 写入已经排空。Linux 7.1 的 `iommu_dma_prepare_msi()` 与 `iommu_dma_compose_msi_msg()` 采用相同职责划分。

Stage 1 的页表 AP 位无法表达仅写权限，因此 doorbell 请求 `WRITE` 时实际页表允许读写；本实现与 Linux 7.1 的 Arm LPAE Stage 1 映射一致。域仅暴露目标 doorbell 页，调用方不能把 `WRITE` 当作禁止设备读取该页的安全保证。

## 3. 故障与生命周期

绑定 StreamID 是单次所有权转移。重复绑定、SID 越界、能力缺失、队列超时和表项配置失败都返回类型化错误。根页表、CD 或二级流表分配失败时，尚未发布的域内存由所有权自动回收，StreamID 与 ASID 可重试。STE 发布后若配置失效或 `CMD_SYNC` 失败，控制器保留未激活域及其 ASID、CD 和页表；再次绑定相同 StreamID 会重新同步 STE 与 CD，成功后才交付域，避免在硬件可能仍读取表项时释放内存。`iommu-map` 的 requester ID 基址若含掩码忽略的位，整张路由表在 PCI 控制器探测时被拒绝，避免永远无法命中的条目让设备落入 Direct DMA。SMMU 初始化只接受能表达首轮 Stage 1 语义的 IDR 能力；不接受无法保障命令同步与故障读取的控制器。首版校验 FDT 中断描述并通过任务上下文主动读取 EVTQ，不注册异步故障中断处理器。设备探测在绑定失败时停止，不能把固件约束降级为物理直通。

### 3.1 资源状态

一个 DMA 分配或 streaming 映射依次经历保留 IOVA、页表提交、设备可见、撤销中、已同步释放。提交失败时，若回滚的 IOTLB 同步也失败，记录连同物理资源进入隔离状态；释放失败同理。隔离资源不能被重分配，避免设备仍持有翻译时的 use-after-free。EVTQ 中的 SID、IOVA 与 fault 原因用于定位意外访问，不把 fault 当作自动恢复信号。EVTQ 溢出时先向硬件确认新的 overflow epoch，再报告丢失事件，使后续诊断仍可继续读取队列。

### 3.2 缓冲区借用

安全 `StreamingMap` 必须持有原缓冲区的可变借用直至解除映射。需要异步设备跨调用保持原始指针时，调用方使用单独的 `unsafe` 构造入口，承担缓冲区在 DMA 完成和失效同步前始终有效且不被 CPU 并发访问的责任。旧调用点必须在同一改动中迁移。

## 4. 兼容性与验证

无 `iommu-map` 路由的设备仅在主桥和实际请求者的直连窗口、一致性与寻址限制已核实时使用 Direct DMA；命中路由的设备以实际域能力构造 `DeviceDma`。现有 NVMe、AHCI、网络和 USB 调用方需随 `dma-api` 的错误与生命周期签名修改，不能留下一个返回物理地址却宣称 `Translated` 的入口。VirtIO PCI 不得绕过请求者的 DMA 绑定，不能支持的转换路径须拒绝探测。

### 4.1 可运行证据

独立 AArch64 QEMU 用例用 `virt,iommu=smmuv3`、NVMe 和 `iommu-testdev`，检查读写、拒绝访问、EVTQ、边界和重复绑定。该用例还启用 `ax-driver/iommu-dma-test`：用真实 ArceOS 物理页分配器和可控域验证部分映射失败后的同步回滚、IOVA 复用，以及失效失败后的资源隔离。无 IOMMU 的现有 DMA 用例用于回归。代码完成后运行 `cargo fmt`、受影响软件包的 `cargo xtask clippy`、适用的 `cargo xtask test`，以及 `cargo xtask arceos test qemu --arch aarch64 --test-group rust --test-case iommu-dma`，并核对最终成功标记确实来自该用例。

### 4.2 性能与回滚

每次映射和解除映射增加 IOVA 分配、页表操作及 SMMU 命令同步，首轮以正确性优先。ArceOS 适配层目前在持有 `RawSpinLock<Smmu>` 时分配页表、轮询 `CMD_SYNC`；物理页分配器不回调 IOMMU，SMMU 没有使用这把锁的硬中断路径。该临界区会延长关抢占时间，批量失效及更合适的 OS 串行化策略需要后续在相同 QEMU 配置下测量 NVMe 吞吐与延迟。回滚时关闭 QEMU `iommu=smmuv3` 配置并回到 Direct DMA 路径；不存在持久格式迁移。运行中不热切换域，必须重启客体，避免旧 IOVA 与设备队列继续活动。
