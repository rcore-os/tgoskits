# SG2002 麦克风采集

`sg200x-audio` 通过 `rdif-audio` v0.2 提供板载 ADC 左声道的单声道 S16_LE 采集，支持 16 kHz 和 48 kHz。固件时钟需要能精确生成对应的 AUD0/AUD3 时钟。驱动沿用 #2497 的默认模拟增益 40 dB。

## 平台接入

平台映射 `Resources`、分配 `DmaRoute` 对应的通道和握手、初始化共享路由，再调用 `Sg200xAudio::new(resources, route, allocator, now_ns)`。`now_ns` 返回单调纳秒计数。平台负责串行化共享 DMAC、CRG、复位和 AIAO 寄存器的探测配置，并保证使用期间的音频时钟及 DMAC 全局使能和 IRQ 门控稳定。

平台可在设备登记前通过 `clock_registers()` 读取固件留下的晶振频率、PLL 状态、APLL synthesizer 和 AUD0/AUD3 分频寄存器。Sophgo SG200x FSBL 的 ND 和 OD 都用 `0x249fa000` 表示标称 98.304 MHz 的 APLL 合成参考，按寄存器公式计算约低 66.7 ppm。驱动识别该配置并按固件标称分频，其他时钟配置仍须满足整比分频。驱动只设置本设备使用的 AUD0/AUD3 分频。[Sophgo SG200x FSBL](https://github.com/sophgo/fsbl/blob/sg200x-dev/plat/cv181x/platform.c) · [Sipeed SDK FSBL](https://github.com/sipeed/LicheeRV-Nano-Build/blob/d4003f15b35d43ad4842f427050ab2bba0114fa5/fsbl/plat/cv181x/platform.c)

`AudioDevice::into_parts()` 返回一个 capture stream、一个 capture data group，以及两个可移动的 `HardIrq`。平台按下表注册不可重入的回调，并在开始采集前启用注册。物理 DMAC IRQ 可以由多个通道共享，每个消费者只确认自己占用的通道状态。

| `IrqSourceId` | 固件中断 | 硬中断处理 |
| --- | --- | --- |
| `0` | 系统 DMAC | 对所分配通道的 DMA 错误位执行 W1C |
| `1` | I2S0 | 对本 I2S 的 FIFO 错误位执行 W1C |

两条回调各自读取并确认自己的故障寄存器，再发布 capture group 工作。任务侧 `DataGroup::service()` 采样 DMA 目的地址、同步故障并更新 `progress()` 快照。**两条 IRQ 均已注册时也需要定时调用 `service()`。** `DataGroup::service_interval()` 返回 1 ms。连续观察跨越一圈的可能性或未读数据进入 DMA 覆盖范围时，驱动报告 `Xrun` 并请求停止本通道。上层负责定时、唤醒以及从错误后回收会话。控制方法返回 `RetryAfter` 时，调用方应等待后重试同一个操作。对任务侧共享状态的访问是非阻塞的，数据调用遇到竞争可能返回 `Again`。

## DMA 和会话

每个周期为 64 帧的倍数，范围 64 到 8192 帧。缓冲区有 2 到 16 个完整周期，最多 32768 帧，且大于一个周期加一个 DMA 块。描述符按 64 字节对齐，音频 DMA 缓冲区使用 32 位对齐的存储和完整的 32 位传输，每个 DMA 块搬运 128 字节。`DataGroup::read` 可向字节切片写入完整的 16 位帧，返回值以帧计数。它在复制前后确认采集进度，复制失败时调用方应丢弃该次输出。

`configure` 预备已停止的会话，`start` 开始采集，`finish(Abort)` 确认停止并使该 `Run` 失效。启动失败且硬件已确认停稳时，驱动保留失败的 `Run`，供上层执行 `finish(Abort)` 后重新配置。设备和会话分别持有自己的状态，旧代际和其他设备的 `Run` 会被拒绝。平台正常卸载时先停止会话，再调用 `quiesce_irqs()`，禁用、同步并释放自己的 IRQ 注册，最后重试 `shutdown()` 至完成。控制端点或队列端点先被丢弃时，也会请求设备停止。硬件寄存器映射保持有效，直到最后一个可能访问它的端点被释放。

停止时只为本通道写入 `CH_EN=0` 和对应的写使能，保持 I2S 可用直到 DMA 停稳。Synopsys Databook §2.15.4 规定，正常禁用在完成在途 AXI 访问并排空通道后置 `CH_DISABLED`，随后清除 `CH_EN`。CVITEK Linux SDK 的 `dwc_chan_disable` 同时请求 `CH_ABORT`，而 SG2002 TRM 第 11 章明确指出强制中止可能留下在途 AXI 事务。驱动走正常禁用路径。[SG2002 TRM](https://github.com/sophgo/sophgo-doc/releases/tag/sg2002-trm-v1.02) · [Synopsys DW_axi_dmac Databook 1.02a](https://picture.iczhiku.com/resource/eetop/wyKEEOUFJDggQnvB.pdf#page=91) · [CVITEK Linux SDK](https://github.com/sipeed/LicheeRV-Nano-Build/blob/d4003f15b35d43ad4842f427050ab2bba0114fa5/linux_5.10/drivers/dma/cvitek/cvitek-dma.c#L513)

启动前，驱动启用 `CH_DISABLED` 状态锁存，清除并核对上一代留下的状态。该位的硬中断信号始终屏蔽，故障回调只清除错误位。对已经发出启用命令的会话，停稳须同时满足当前代的 `CH_DISABLED` 已锁存、`CH_EN` 有效回读为零、DMAC 仍使能，以及无中止请求或 `CH_ABORTED`。`CH_ABORTED` 仅用于读诊断，`CHx_INTCLEARREG[31]` 是保留位。确认 DMA 停稳后，驱动关闭 I2S 并校验回读。证据缺失超时或回读失效时，驱动返回 `ShutdownUnconfirmed` 并隔离音频缓冲区及描述符，平台须继续保留该通道。未发出启用命令的会话可直接回收。RV64 的 `fence iorw, iorw` 将寄存器访问和内存访问按序约束。[SG2002 TRM §11.5.4 表 11.46、11.50、11.58](https://github.com/sophgo/sophgo-doc/releases/tag/sg2002-trm-v1.02)

## 来源和验证

寄存器序列、DMA 环和原始验证源自 uranox（Utopia-V）在 #2497 的实现，固定于 `f167523e6d1f03381b1a18efb79b900c2487a581`。原实现版权归 CVITEK 等作者，本软件包采用 GPL-2.0-or-later。[#2497](https://github.com/rcore-os/tgoskits/pull/2497)

寄存器配置参考 Sipeed SDK 提交 `d4003f15b35d43ad4842f427050ab2bba0114fa5`。[ADC](https://github.com/sipeed/LicheeRV-Nano-Build/blob/d4003f15b35d43ad4842f427050ab2bba0114fa5/linux_5.10/sound/soc/cvitek/cv181xadc.c) · [I²S](https://github.com/sipeed/LicheeRV-Nano-Build/blob/d4003f15b35d43ad4842f427050ab2bba0114fa5/linux_5.10/sound/soc/cvitek/cv1835_i2s.c) · [DMA](https://github.com/sipeed/LicheeRV-Nano-Build/blob/d4003f15b35d43ad4842f427050ab2bba0114fa5/linux_5.10/drivers/dma/cvitek/cvitek-dma.c)

#2497 记录了 LicheeRV Nano 上的两档 `arecord` 采集和生命周期诊断，以及首次录音约两秒的启动瞬态。本次迁移在 LicheeRV Nano 上通过 StarryOS PCM 运行两档诊断。测试从临时 FIT initramfs 启动，覆盖采集、停止与重新打开。 [录音诊断](../../../apps/starry/sg2002-audio/README.md)
