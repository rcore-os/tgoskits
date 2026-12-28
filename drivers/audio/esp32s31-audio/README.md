# ESP32-S31 audio board primitives

这是阶段四板级音频集成的第一切片。软件包只负责可复用的硬件边界逻辑，包含 ES8311 所需的 I2C 位级事务抽象、固定 16 kHz 单声道 S16_LE 的 I2S 时钟约束，以及 AHB GDMA 环形描述符的所有权和地址规则。

软件包不直接映射 MMIO、不分配平台 DMA、不注册中断，也不创建私有设备节点。后续 ESP32-S31 平台适配层应使用这些边界构造 `rdif-audio::AudioDevice`，由现有 StarryOS `/dev/snd` 路径暴露 PCM 流。

当前验证是宿主确定性测试。真实 I2C 电气时序、I2S 引脚复用、GDMA 中断和板上录放音需要在平台资源绑定完成后单独验收。
