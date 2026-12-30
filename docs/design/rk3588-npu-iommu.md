# RK3588 NPU 的设备地址转换

设备通用的映射、访问批次与失效契约见[共享 DMA 设计](shared-dma.md)。`obj_addr` 为不透明对象令牌；只有设备视图提供设备地址。

Starry 的 RKNN 程序需要把同一个缓冲区交给 CPU 和 NPU。CPU 通过自己的页表访问内存，NPU 则使用设备地址。把两种地址当成同一个数会让开启分页的 NPU 读错指令，或让 `mmap` 暴露错误的物理页。这里以 NPU 为第一个使用者，把设备树的路由选择和设备地址的生命周期分开处理。

## 1. 启动选择

Orange Pi 5 Plus 的普通版和机器人版设备树都把 `npu@fdab0000` 的 `iommus` 指向 `iommu@fdab9000`。该节点用 `rockchip,iommu-v2` 描述四组寄存器，三条中断线和时钟与 NPU 共享。板上另外两个 `arm,smmu-v3` 节点与这条路径无关，不能用打开 PCI 功能代替本驱动。

### 1.1 设备树约定

`ax-driver` 在平台设备探测时解析当前设备树。仅显式使用此入口的设备改变策略。`iommus` 是按 phandle 解析的引用，不是布尔开关；提供者的 `#iommu-cells` 决定其参数数量。首版只接单个零参数提供者，四组寄存器不是四条独立路由。

| 输入 | 结果 |
| --- | --- |
| 消费者 `status = "disabled"` | 不探测设备 |
| 无 `iommus`，或合法引用的提供者为 `disabled` | 设备允许且确认所有相关分页已关闭时，申请现有 Direct DMA 能力 |
| 提供者 `status` 缺省、`okay` 或 `ok` | 验证资源并绑定转换域，成功后才注册 NPU |
| 无效状态、坏引用、布局不支持、缺少驱动或任何一组初始化失败 | 拒绝绑定，报告具体阶段，不重试为 Direct |

关闭转换时，只改启动用设备树副本的提供者状态，例如 `fdtput -t s off.dtb /iommu@fdab9000 status disabled`，保留 NPU 本身启用。恢复原 DTB 并重启即可开启。不要直接修改运行中设备的映射模式。回退代码时使用原版本的内核与配套 DTB，不在活动命令流上切换。

### 1.2 硬件边界

按 [Rockchip 77168c8 的设备树](https://github.com/rockchip-linux/kernel/blob/77168c8d5ab82399f65a80e9f807b50ba37cf483/arch/arm64/boot/dts/rockchip/rk3588s.dtsi) 和[厂商 IOMMU 实现](https://github.com/rockchip-linux/kernel/blob/77168c8d5ab82399f65a80e9f807b50ba37cf483/drivers/iommu/rockchip-iommu.c) 核对寄存器与地址编码。[上游 v6.12 绑定](https://github.com/torvalds/linux/blob/v6.12/Documentation/devicetree/bindings/iommu/rockchip,iommu.yaml) 也规定零参数，但列举的兼容字符串和寄存器数量不同，不能据此假设本板只有两组。

由 NPU 适配层统一上电、供钟、复位和映射三段寄存器窗口。验证提供者的四段 `reg` 实际对应这些窗口内的 MMU 后，交由 `rockchip-iommu` 统一管理，不重复申请重叠区域或抢占共享中断。只在所有组读回正确分页状态后发布一个设备域。任务上下文检查故障状态，超时有界，不在中断内分配页表。

## 2. 地址所有权

`rdif-iommu` 的 `IommuDomain` 已能表达页映射和同步撤销，`IommuDma` 负责分配和回收设备虚拟地址（IOVA）。复用这一层，而不是复制另一套分配器。PCI 原有 `iommu-map`、请求者标识、MSI 绑定和 SMMUv3 的流管理仍属 PCI 路径。

### 2.1 共享缓冲区

`Card1File` 通过本次打开的句柄表找到 GEM 对象。参照 [Rockchip GEM](https://github.com/rockchip-linux/kernel/blob/77168c8d5ab82399f65a80e9f807b50ba37cf483/drivers/rknpu/rknpu_gem.c)，在返回 `dma_addr` 前就必须取得稳定的设备映射，不能等到提交时另分配一个地址。创建和导入都保留后备内存所有者，物理页由原分配者释放。

```mermaid
flowchart LR
    GEM[GEM 对象或导入的 dma-buf] --> RAM[原始后备页]
    CPU[CPU mmap] --> RAM
    GEM --> Map[设备映射与访问守卫]
    Map --> DMA[DeviceDma]
    DMA -->|Direct| RAM
    DMA -->|Translated| PT[四组 MMU 共用页表]
    PT --> RAM
```

`task_obj_addr` 用于查找 CPU 侧对象，不当作任意用户指针；命令和数据地址按设备侧范围检查。对同一分配的多次导入按所有者和设备域维护映射。映射存活与一次作业的访问权分开，仍须按方向完成非一致缓存同步；不把 NPU 的 IOVA 发给其他设备。保留 `CAP_SYS_RAWIO`、提交快照和每次打开的范围检查。单个设备域不隔离进程，也不能保证指令流只访问当前句柄的内存。

Rockchip v2 的页表不改变 CPU 缓存属性。NPU 的共享内存以读写权限映射，不把这个能力当作通用 `NORMAL_NC` 页表属性，也不用会改变设备地址的临时拷贝。CPU 非缓存映射由原所有者维护，写回映射通过同一个访问门交接。`MEM_SYNC` 以对象内偏移加请求偏移确定范围，长度为零时取剩余部分；AArch64 对未对齐的失效边界做清理和失效，保留相邻脏字节。同一缓存行不能由 CPU 与设备并发写入。`DMA_BUF_IOCTL_SYNC` 负责整缓冲区的缓存交接，不是跨进程互斥锁。沿用同步提交，不新增异步 fence 协议。

### 2.2 映射与失效

可移植驱动只处理 Rockchip v2 的 4 KiB 两级页表、寄存器和协议。IOVA 为 32 位，物理页按 v2 的 40 位格式编码，不能截断。映射前检查权限、对齐、溢出和冲突，先使页表写入对设备可见，再让各组失效旧翻译。每个二级表覆盖 4 MiB；除根表外，每个使用的目录项需要 4 KiB 表空间，映射与失效增加缓存维护和寄存器访问。

新映射在写入页表前完成所有可能出错的步骤。已撤销的地址在复用前做过完整失效，所以新映射只需按[厂商实现](https://github.com/rockchip-linux/kernel/blob/77168c8d5ab82399f65a80e9f807b50ba37cf483/drivers/iommu/rockchip-iommu.c#L985-L994)刷新可能与相邻映射共享缓存行的首尾地址。撤销时清空页表项，暂停所有组，再逐页或整组失效，读回状态，解除暂停。导入页的所有者和 IOVA 存在同一个记录中，失效失败时一起保留，不能仅凭软件句柄消失释放。已分配的二级表留到设备域结束，不在仍可能被遍历时拆除。

任务路径按打开文件的操作锁、设备状态、DMA 映射、转换域的顺序更新，底层不能回调上层获取反向锁。提交完成或确认停机后才能结束访问，撤销映射并同步全部组后才可复用 IOVA 和物理页。部分初始化或映射失败须回滚；无法证明硬件已停止或失效完成时，隔离仍可达的资源并拒绝后续不安全使用。超时不是停机证明。首版不支持热拔插、动态换域或用户选择任意域。

## 3. 验收边界

首先验证合法路由、无效引用拒绝、页表边界、权限和回滚。再运行 ArceOS 的 `iommu-dma` 回归，确认共用映射层没有破坏 PCI。QEMU 的 SMMUv3 成功不能证明 Rockchip MMU 工作。

### 3.1 板级验证

使用 `cargo xtask starry test board --board orangepi-5-plus` 的 `rknpu-resources` 和 `native-hardware-smoke` 入口。普通板同一内核分别使用原 DTB 和关闭提供者的副本。核对四组分页状态、`GetIommuEn`、实际缓冲区的设备地址与物理地址关系、重复释放和真实 RKNN 三图推理结果。只有注册成功或 `GetIommuEn` 为真都不充分。

复现时使用 `cargo xtask starry test board --board orangepi-5-plus --test-case native-hardware-smoke,rknpu-resources`。要查看诊断，两次启动的构建配置都用 `log = "Info"`。可使用 `cargo xtask starry test board` 的 `--dtb-file <路径>`（统一覆盖同批次用例并记录路径与 SHA-256 摘要）与 `--case-param dma_mode=direct`（批次级作用域：键只需被本次选中的至少一个用例声明，其他未声明用例会跳过该键并继续严格校验自身参数与占位符；无人声明的键仍会报错；`dma_mode` 默认值 `translated`，经 `board-orangepi-5-plus.toml` 的 `[params]` 与 `${caseParam:dma_mode}` 注入）。参数只设置预期值，不控制驱动。对照 ELF 与 Image 的 SHA-256，并核对 FIT 实际读取的 DTB。检查启动行 `mmu_bank=0..3`、`paging`、`rawstat` 以及第一次成功命令的 `dma_ne_pa`。完整成功标记为 `UVC_RKNN_IMAGE_PASS images=3`、`STARRY_NATIVE_HARDWARE_OK`、`STARRY_RKNPU_CACHE_PATTERN_OK`（仅证明 CPU 侧子范围模式与相邻字节保留；非一致设备观察者的 PoC 可见性由 NPU 提交路径与 `ax-mm` 确定性缓存模型测试共同覆盖）和 `STARRY_RKNPU_RESOURCES_OK`。

### 3.2 故障定位

若 NPU 未注册，先核对本次实际 DTB、引用和四组资源，再检查上电、页目录和分页读回。若首次提交失败，核对 GEM 返回的地址和任务使用的地址、缓存同步、故障组和错误状态。板测对照同一输入的耗时与退出标记，不把单次结果当成性能保证。独立审查需特别检查 DMA 仍在进行时的退出、错误回滚和复位后页表有效性。
