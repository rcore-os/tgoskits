# ESP32-S31 ES8311 核心

这个软件包是 Stage 4 音频方案中的板级无关部分。它通过 `RegisterBus`
注入寄存器总线，提供 ES8311 芯片 ID 探测、初始化写入、配置回读校验，以及
固定的 16 kHz、单声道 `S16_LE` PCM 几何。实现保持 `no_std`，现有宿主测试
不需要开发板。

本软件包只负责可复用的编解码器核心。ESP32-S31 的 I2C、I2S、GDMA 资源绑定、
`rdif-audio` 控制端点和 `/dev/snd` 适配留给后续平台 PR。这里不注册
`/dev/s31pcm`，不增加 procfs 诊断，不修改网络缓冲区，也不包含本机语音助手网关。

标准库测试应通过仓库任务入口执行：

```bash
cargo xtask test --since <base-ref>
```
