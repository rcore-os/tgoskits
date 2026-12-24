# ESP32-S31 阶段四实验设计

面向 Function-CoreBoard-1 和 tgoskits 的 128 实板检查点。目标是在保留双核、千兆网口、HTTP、SSH 的条件下，用板载 ES8311 录音、回放和发起中文问答。工作范围是板级原型。合入前还需单独评审总线资源、设备权限和通用音频接口。

## 硬件与所有权

- 采用 I²C 开漏 GPIO 时序，50 为 SCL，51 为 SDA，每字节检查 ACK。地址 0x18，核对寄存器 FD、FE 和配置回读。固定短控制事务不依赖其他总线客户端。将来若接入第二个客户端，应统一交给硬件 I²C 控制器管理。
- 52 MCLK，53 BCLK，54 ADC 数据输入，55 WS，56 DAC 数据输出，57 功放高有效。40 MHz 晶振分频为 4.096 MHz，BCLK 512 kHz，Philips I²S 双 16 位时隙。用户态只收发 S16_LE 单声道，16 kHz。
- 使用已有板级 SRAM 池。GMAC 占 37632 字节，音频申请 16384 字节，余 3328 字节。每方向 5 个 25 ms 周期，分配 16000 字节样本、256 字节描述符区，保留对齐余量。SRAM 映射常驻，设备无权接触用户指针。PSRAM 直接 DMA 需要额外处理缓存所有权，暂不采用。
- 只有一个请求可持有音频设备。驱动在可睡眠上下文检查 GDMA 所有权位，用屏障隔离 CPU 填充、DMA 访问和 CPU 回收。任务等待期间可调度。末块之后先停通道，复位再重用。错误和超时执行同样的收尾并关闭功放。单次 1 至 400 个周期。连续播放、全双工 AEC 和通用 ALSA 接入属于后续工作。
- 只在板级 RV32 构建启用。平台登记 MMIO，ax-driver 负责板级寄存器和 GDMA。StarryOS 的 /dev/s31pcm 负责校验请求及用户内存复制。已有音频设备支持其他控制器，直接复用不能配置 S31。当前先以专用设备验证数据通路，避免冒充 ALSA 设备。
- Linux 7.3.7 采用独立构建目录及内存根盘。Linux 侧通过 miscdevice、dma_alloc_from_global_coherent、readl/writel 和 copy_to/from_user 实现。与 StarryOS 共用 Rust 寄存器逻辑及同一个 RV32 用户程序。用于同板环境和时序对比，不能独立排除共同的寄存器配置错误，也不代表其他 Linux 发行版的 ALSA 性能。

## 判据

1. 双服务联合测试与 30 轮 smp_stress 并发。检查 SSH 完整输出、HTTP、返回码、SMP 校验和、内核异常。128 在新建进程时分配 5136 字节的 FutexDomain 失败。RV32 将散列表从 64 桶改为 8 桶，保留完整键比较和锁顺序。碰撞概率上升，需关注争用。
2. 验证芯片 ID，麦克风产生 32000 个有变化、不过度削波的样本，重复采集摘要不能相同。录音丢弃 200 ms 启动段。回放同一缓冲区，检查 80 个发送完成和 FIFO 空闲。
3. 数字回环由 GPIO 矩阵从 56 脚取回 TX，功放关闭。第一和最后各 25 ms 留作同步边界，固定对齐后逐一核对中间 15200 个样本。额外 25 ms TX 尾块保证从机接收结束。任何超时、DMA 错误、时长或样本错误都判失败。该测试不经过扬声器和空气。
4. 直连 PC 离线识别语音，由本地模型生成短答案并合成 PCM，板端排空 TX 后返回 DONE。合成问题和现场问话分开记。服务只绑定直连地址并校验对端地址，协议没有认证和加密，仅用于隔离直连。默认关闭真实录音模式。没有自动录音或云端上传。
5. 切换系统先用本机统一管理器验证并加密保存整片，确认原板、引导链和前镜像一致，回读整片校验后启动。回滚按记录的 ID 恢复完整快照，不能跨布局单刷内核。

## 低内存并发

131 在单独录放音、联网问答和双核联合复测中正常。但录放音与 HTTP、SSH 同时运行时，第二轮新连接在 `net/ax-net/src/listen_table.rs` 申请 32768 字节的 RX 缓冲区失败。当时仍有 44 个空闲页。空闲总数无法保证连续分配成功。

132 在 RV32 上将 TCP 每个方向的默认缓冲区调整为 8192 字节，保留其他架构的原容量。被动建连先尝试分配两个缓冲区，任一失败即释放已经取得的资源，不把半成品登记到 socket set 中。窗口减小可能影响吞吐。此改动不保证所有内核分配在耗尽时都能恢复。

## 核对来源

- [乐鑫 Function-CoreBoard-1 指南](https://docs.espressif.com/projects/esp-dev-kits/zh_CN/latest/esp32s31/esp32-s31-function-coreboard-1/user_guide.html)和[电路图](https://dl.espressif.com/schematics/esp32-s31-function-coreboard-1-schematics.pdf)用于核对插座、功放和编解码器。
- 寄存器和时钟计算核对了本机 ESP-IDF v6.1.1 中的 esp_hal_i2s、esp_hal_dma 和 soc/esp32s31，以及[乐鑫 ES8311 驱动](https://github.com/espressif/esp-adf/blob/master/components/esp_codec_dev/device/es8311/es8311.c)。
- 对照 [CoreBoard 设备树](https://github.com/GrieferPig/linux-esp32-s31/blob/8b172cef95d42f954ff96d1ad4db2aeb6420fad8/arch/riscv/boot/dts/espressif/esp32s31-coreboard.dts)、[I²S](https://github.com/GrieferPig/linux-esp32-s31/blob/8b172cef95d42f954ff96d1ad4db2aeb6420fad8/sound/soc/espressif/esp32s31-i2s.c)和 [AHB GDMA](https://github.com/GrieferPig/linux-esp32-s31/blob/8b172cef95d42f954ff96d1ad4db2aeb6420fad8/drivers/dma/espressif-gdma-ahb.c)检查引脚与硬件协议。实测 Linux 使用本机原有的 7.3.7 BSP 加比较适配层。

## 实板验证摘要

- Board: ESP32-S31-Function-CoreBoard-1, ES8311 ID 0x8311, 16 kHz mono S16_LE.
- StarryOS 132 and same-board Linux 7.3.7 each passed five capture/playback/loopback rounds.
- Each environment compared 76,000 loopback samples with zero mismatches.
- StarryOS 132 also passed five rounds while HTTP and SSH services were active.
- The local PC-only voice demo completed two TCP requests, local ASR, local Qwen response and board TX drain acknowledgements.
- The speaker connector was not populated during this validation. Acoustic loudness and human speech recognition remain hardware follow-up checks.

The complete board logs and test scripts remain in the handoff workspace. This document records the driver ownership and failure model needed for review without embedding credentials or raw board logs.
