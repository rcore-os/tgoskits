# Rockchip NPU 硬件核心

`rockchip-npu` 是 `no_std` 的 RK3588 寄存器与命令提交核心。它接收已映射的 MMIO 窗口、任务描述符快照和单调时钟，检查命令字段能否编码到硬件，并跟踪每个已发布分块的匹配完成事件。GEM、内存分配、DMA 地址翻译、缓存维护、句柄和配额不属于核心。`ioctrl` 保留 RKNN 的 C ABI 布局。

## 提交和回收

- `ax-driver::rknpu` 在探测时绑定并收紧 `DeviceDma`。支持已验证的 Direct 窗口及设备树要求的 IOMMU 路由；要求转换时不会退回直连。只有这一层答复 `GetIommuEn`。
- Starry 检查 `CAP_SYS_RAWIO`、解析句柄与任务快照，并在绑定前复用同一后备的登记。`RegisteredBuffer::dma_addr()` 是命令地址，不是 CPU 物理地址。
- 原始命令无法列出它可能访问的全部对象。适配层在每次提交前从同一个有界池取得所有存活登记的双向访问，并在核心写入第一条命令前接管批次。清除登记只影响最后一个强引用，不会回收在途使用的页或地址。
- 超时不等于设备停机。适配层通过任务上下文定时器轮询已发布分块，不重启未发布工作、不更新已经返回给调用方的任务。迟到完成经确认后归还访问；若观察到故障、无法调度回收或在 1 秒宽限内仍无法确认停机，则隔离并拒绝接纳，不释放仍可能被访问的后备。
- 最后一个登记释放时，日志 `RK3588 NPU DMA mapping_candidates_total=… registrations_total=… pool_creations=… registrations_peak=… registrations_live=0 submissions_total=…` 可用于比较同等板测工作量。候选数统计设备收到的有效预绑定视图，登记数统计其中新增的唯一视图。提交复用登记和池，两者都不应随重复提交增长。

详见[共享 DMA 设计](../../../docs/design/shared-dma.md)和[RK3588 NPU 的设备地址转换](../../../docs/design/rk3588-npu-iommu.md)。板测在 Orange Pi 5 Plus 启用与禁用 IOMMU 的两份设备树上复用 `native-hardware-smoke,rknpu-resources` 批次；软件测试不能代替硬件完成、IOTLB 失效和实际 DMA 停止的证据。
