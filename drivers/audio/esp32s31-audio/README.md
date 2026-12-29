# ESP32-S31 audio board primitives

这是阶段四板级音频集成的第一切片。软件包只负责可复用的硬件边界逻辑，包含 ES8311 所需的 I2C 位级事务抽象、固定 16 kHz 单声道 S16_LE 的 I2S 时钟约束，以及 AHB GDMA 环形描述符的所有权和地址规则。

软件包不直接映射 MMIO、不分配平台 DMA、不注册中断，也不创建私有设备节点。`Esp32s31AudioResources` 描述由 CoreBoard 资源拥有者选定的六个寄存器窗口、GPIO/pin-matrix 引脚、RX/TX GDMA 通道寄存器、共享 GDMA 配置，以及独立的 CPU/DMA 地址对和严格 16 KiB DMA 窗口。CoreBoard 先把它包装成不可复制的一次性 lease，再连同 IRQ binding 交给 `ax_driver::audio::register_esp32s31_audio`。DMA 停止无法确认时 lease 会进入 quarantine，现有 StarryOS `/dev/snd` 路径不会重新使用该资源。

当前验证是宿主确定性测试。真实 I2C 电气时序、I2S 引脚复用、GDMA 中断和板上录放音需要在平台资源绑定完成后单独验收。

## 当前平台边界

`EngineHardware` 复用 S31 I2S/GDMA 寄存器引擎，以同步有限事务验证寄存器配置、codec 探测、DMA 描述符和数据拷贝。`ax-driver::audio::esp32s31` 只消费 CoreBoard 显式传入的资源，不再注册静态 probe，也不再假设 `0x2f04_0000` 或其他固定板级地址。

当前还没有发布 GDMA/I2S 的 `HardIrq` endpoint。数据路径暂时通过同步事务完成，IRQ 源路由需要与 somehal 的 CLIC 矩阵入口一起提交。同步事务结束、`finish`、IRQ quiesce 和 shutdown 都会停止 GDMA、执行内存栅栏并等待描述符归还 CPU，超时会保留设备占用状态。ESP-IDF 的 S31 资料已核对 I2S0 source 6、AHB GDMA IN CH0 source 36、OUT CH0 source 41，代码不会在未接入 CLIC 路由前伪造中断绑定。
