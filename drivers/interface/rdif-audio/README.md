# 通用 PCM 驱动接口

`rdif-audio` v0.2 是独立于操作系统的 `no_std` 音频接口，提供双向交错 PCM、独立流控制和硬中断端点。平台通过 `rdrive` 发现设备并一次性移交 `AudioDevice`。ArceOS 与 Starry 使用同一个 `ax_driver::audio::take_rdif_audio_devices()` 入口。

## 流与所有者

`AudioDevice::into_parts()` 移交三类端点。`Control` 管理配置、启停与关闭。每个 `DataGroup` 拥有一条物理数据队列，可以服务多条逻辑流。`HardIrq` 由不可重入的硬中断动作独占，只确认来源并发布队列或控制工作。运行时负责注册中断，根据中断发布安排任务执行。缺少普通完成中断的数据组可通过 `service_interval()` 声明定时服务间隔，仍可使用硬中断通知故障。

- `StreamInfo` 公布方向、组以及已验证的完整配置，避免由独立参数组合出硬件无法支持的格式。帧按声道交错，双声道顺序为 L、R。
- `configure` 进入 Prepared 并返回本次会话的 `Run`。每次操作核对会话和路由，停止前的请求及迟到完成无法推进新会话。驱动返回 `TimedOut` 时本次配置已结束且未保留会话。调用方在等待过程中自行超时，仍需防止未确认的配置占用流。
- `write` 和 `read` 复制完整帧，可能短传输，无容量时返回 `Again`。调用方可以在启动前预填播放，之后用 `start` 显式启动。`Progress::hw_frames` 只统计本会话已由硬件确认的有效帧。
- `finish(Drain)` 封住新写入，确认最后有效播放数据经过输出尾部后停止。`Abort` 可中断排空，也用于关闭采集。控制方法返回 `WaitIrq` 或 `RetryAfter` 时，运行时继续服务相关端点并重试该操作。
- 停止全部流后，通过 `quiesce_irqs` 屏蔽设备侧中断，平台禁用、同步并释放回调，再调用 `shutdown`。后端自行保证任意端点析构顺序下的资源生命周期。无法确认 DMA 已停止时返回 `ShutdownUnconfirmed` 并隔离硬件仍可能访问的内存。

## 驱动与回滚

Intel HDA 以播放和采集各自的流描述符实现数据组，VirtIO-Sound 按 TX/RX 物理队列拆分，SG2002 暴露单声道麦克风采集。ALSA 的用户态文件与状态由 Starry 适配层管理。DMA 映射、缓存同步、复制和错误隔离由各后端负责。

VirtIO-Sound 根据 PCM 描述公开设备实际支持的流，当前支持 48 kHz、S16_LE 双声道。共享队列按流、会话和提交槽确认完成。停止时先发送 `STOP` 和 `RELEASE`，再回收该流的未完成缓冲。同队列的其他流可以继续推进。x86_64 和 aarch64 均可运行四流验收。 [ArceOS 驱动集成测试](../../../tests/system/arceos/qemu/drivers/README.md)

v0.2 取代 v0.1 的 `Playback` 注册和轮询路径。外部依赖方需要把配置、启动和帧传输迁移到对应端点。各驱动仍由显式功能开关启用，回滚应一起恢复接口、后端、适配层与测试的匹配版本。
