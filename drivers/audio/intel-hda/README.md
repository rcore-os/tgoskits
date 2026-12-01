# Intel HDA 可移植驱动

`intel-hda` 提供 `no_std` 的 Intel HDA 控制器、模拟编解码器路由和 `rdif-audio` v0.2 PCM 能力。平台拥有 PCI 枚举、BAR 映射、设备级 DMA、计时和 IRQ 注册。平台使用 `identify` 接纳 Intel PCI 04:03:00 功能，再调用 `unsafe { Controller::new(MappedHdaIo::new(mmio, clock), device, dma, enable_dma) }` 复位并配置设备。调用方保证 BAR 可访问且由驱动独占、BME 初始关闭、DMA 能力属于同一 PCI 功能，以及停机回读可信。驱动确认全局复位和旧 DMA 引擎停止后才执行 `enable_dma`。`rdif` 默认启用。

初始化从 GCAP 选择第一个专用输入 descriptor 和第一个专用输出 descriptor，并只公布有受支持模拟路由的方向。QEMU `hda-duplex` 的播放链路为 pin 3 到 DAC 2，采集链路为 ADC 4 到 pin 5。每个方向公布 48 kHz、双声道交错 `S16Le`、每 period 1024 帧、共 8 个 period，各自使用 BDL、PCM 内存和 `Run` 代际。

`AudioDevice::into_parts` 生成单一控制端点、每个方向的数据组，以及唯一的 INTx 处理器（source 0）。运行时在启动前将该处理器移入不可重入的共享 IRQ 回调。控制和析构通过同一个寄存器所有权状态写 `INTCTL`。硬中断读取 `INTSTS` 汇总并用字节访问确认采样到的 `SDnSTS` 位，再向对应数据组发布进度线索。同步 codec 命令在端点拆分前完成，RIRB 响应状态保持生成，`INTCTL.CIE` 屏蔽投递。

配置后可预填播放缓冲，`start` 才开启 DMA。运行时需持续消费 `IrqAck.groups` 并服务对应数据组。每次 IRQ 可覆盖多个 period。流在写入格式后读取 FIFO 深度。采集以 HDA 1.0a §3.3.32 的 DMA Position Buffer 确认全局可见的帧数，用 LPIB 判断覆盖风险。采集 DMA 初始为非零值，因此 QEMU `none` 后端的静音测试会检查 ADC 实际写入。控制器级位置表在命令 DMA 启动前编程，所有流和 CORB/RIRB 都确认停止后才禁用。在停止或禁用无法确认时保留位置表基址、DMA 和映射。

连续播放先预填 PCM，并根据退役进度及时补充。运行中的播放写入先进入 CPU 暂存区。已消费的 IOC 证明目标区域在上一圈已退役时，可在本次调用内提交，窗口必须覆盖 FIFO 和已知 QEMU 编解码器的最大 8192 字节突发。每段检查及复制最多 256 帧，平台在这段期间屏蔽本地普通中断和任务抢占。DMA 仍可继续，QEMU 宿主也可能暂停客机。复制后的位置读数检测是否错过窗口，无法撤回已取样的 PCM。整圈无法区分、流出错或窗口失效时，驱动请求停止故障流，调用方仍可用原 `Run` 执行 `Abort`。

播放 Drain 封住新写入，每次有界重试可消费一份已发布的 IRQ 快照，直到确认最后有效 PCM 及足量的后续静音通过 DMA，覆盖控制器 FIFO 和 QEMU 编解码器的暂存队列。Drain 成功后保留最后一次 `progress()` 快照，直到该方向重新配置。Abort 可打断 Drain，采集使用 Abort。一侧停止只清除其 descriptor 的 RUN 和中断位，确认 RUN 回读后才能重配该侧。数据组析构只停止对应流，IRQ 端点析构屏蔽中断并停止各流。若启动等操作已取得寄存器所有权，由该所有者保留资源并完成停止，再移交所有权。正常关闭时先停止各流，再 `quiesce_irqs`，由平台禁用、同步和注销 IRQ，最后 `shutdown`。IRQ 端点先释放后仍可调用 `shutdown`。任何仍可能被设备访问的 DMA 和映射在停止无法确认时留在隔离域。

宿主 fake 提供合并 IOC、整圈歧义、旧代际隔离与停止回读失败的确定性验证。QEMU 用例覆盖 PCI INTx、DMA、WAV 波形和双工继续推进。实体控制器、物理音频输出、HDMI/DP 和用户态音频接口不在本驱动验收范围。
