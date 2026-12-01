# Intel HDA 可移植驱动

`intel-hda` 提供 `no_std` 的 Intel HDA 控制器、模拟编解码器路由和 `rdif-audio` v0.2 PCM 能力。平台拥有 PCI 枚举、BAR 映射、设备级 DMA、计时和 IRQ 注册。平台使用 `identify` 接纳 Intel PCI 04:03:00 功能，再调用 `unsafe { Controller::new(MappedHdaIo::new(mmio, clock), device, dma) }` 复位并配置设备。调用方保证 BAR 的独占访问、同一 PCI 功能的 coherent DMA 能力和可信的 DMA 停机回读。`rdif` 默认启用。

初始化从 GCAP 选择第一个专用输入 descriptor 和第一个专用输出 descriptor，并只公布有受支持模拟路由的方向。QEMU `hda-duplex` 的播放链路为 pin 3 到 DAC 2，采集链路为 ADC 4 到 pin 5。每个方向公布 48 kHz、双声道交错 `S16Le`、1024 帧每 period、4 个 period 的配置，各自使用 BDL、PCM 内存和 `Run` 代际。

`AudioDevice::into_parts` 生成单一控制端点、每个方向的数据组，以及唯一的 INTx 处理器（source 0）。运行时在启动前将该处理器移入不可重入的共享 IRQ 回调。控制和析构通过同一个寄存器所有权状态写 `INTCTL`。硬中断读取 `INTSTS` 汇总并用字节访问确认采样到的 `SDnSTS` 位，再向对应数据组发布进度线索。同步 codec 命令在端点拆分前完成，RIRB 响应状态保持生成，`INTCTL.CIE` 屏蔽投递。

配置后可预填播放缓冲，`start` 才开启 DMA。运行时需持续消费 `IrqAck.groups` 并服务对应数据组。每次 IRQ 可覆盖多个 period。采集在写入格式后读取 FIFO 深度，只公布链路位置扣除整个 FIFO 后的保守帧数。采集 DMA 初始为非零值，因此 QEMU `none` 后端的静音测试会检验硬件实际写入。

连续播放应先预填足以维持发布提前量的 PCM，用例会预填整圈。运行中的播放写入先进入 CPU 暂存区。数据组服务已确认的 IOC 时，只在上一圈已退出目标区域、下一次取样至少还留有一个 period 和 FIFO 余量时提交该区域。循环 BDL 能在任务被抢占时继续运行，因此这个实时播放路径要求按时服务 IRQ 和完成提交。复制后的位置读数只用于检测错过窗口。若硬件已经取样，`Xrun` 无法撤回已经读走的 PCM。整圈无法区分、流出错或窗口失效时，调用方可用 `Abort` 回收该代际。

播放 Drain 封住新写入，继续服务 IRQ，直到确认最后有效 PCM 及足量的后续静音已通过 DMA，从而覆盖控制器 FIFO 和 QEMU 编解码器的暂存队列。Drain 成功后保留最后一次 `progress()` 快照，直到该方向重新配置。Abort 可打断 Drain，采集使用 Abort。一侧停止只清除其 descriptor 的 RUN 和中断位，确认 RUN 回读后才能重配该侧。数据组析构只停止对应流，IRQ 端点析构屏蔽中断并停止各流。若启动等操作已取得寄存器所有权，由该所有者保留资源并完成停止，再移交所有权。正常关闭时先停止各流，再 `quiesce_irqs`，由平台禁用、同步和注销 IRQ，最后 `shutdown`。IRQ 端点先释放后仍可调用 `shutdown`。任何仍可能被设备访问的 DMA 和映射在停止无法确认时留在隔离域。

宿主 fake 提供合并 IOC、整圈歧义、旧代际隔离与停止回读失败的确定性验证。QEMU 用例覆盖 PCI INTx、DMA、WAV 波形和双工继续推进。实体控制器、物理音频输出、HDMI/DP 和用户态音频接口不在本驱动验收范围。
