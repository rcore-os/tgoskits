# 五 vCPU VirtIO-net 快速检查

```bash
cargo xtask axvisor test qemu --arch aarch64 -c qemu/aarch64/virtio-net-peer-vcpus
```

本场景在同一次 QEMU 启动中运行四台客户机，五个 vCPU 共用两个 pCPU；
VM1 保留两个 vCPU，且检查 `READY` 中的 `cpus=2`。
不增加测试、CI job 或启动批次。QEMU 及全部客户机由该场景独占，
成功、失败或超时后随 runner 销毁，内部步骤是一个有意排序的场景。

## 就绪与有限轮次

- `axvisor.vm_prepare=1,2,3,4` 仅准备客户机，再由 shell 依次启动
  VM4→VM3→VM2→VM1。观察后继的真实 `LISTEN` 后才启动前驱。
- VM4 显式使用 `AXVIRTIO_SERVER_ONLY=1`，不尝试连接不存在的 VM5。
- 本测试通过 `AXVIRTIO_CHECK_ROUNDS` 选择有限模式：VM1 发 3 轮，
  VM2/VM3 各发 10 轮。连接失败、错误 ACK、非法入站心跳或非完整行立即失败，
  不通过重连掩盖；每轮只有收到来自预期对端、序号完全匹配的 ACK 才推进。
  服务端核对 TCP 来源地址、HB 类型、VM 身份、双方地址、连续序号和 uptime 格式。
- VM2/VM3 完成第 3 轮后阻塞在串口输入。测试先离开 VM2、检查 VM1，
  再重新接管 VM2，输入 `continue` 才放行第 4..10 轮；
  之后同样放行 VM3。第二次检查要求原有第 10 轮 PASS 和 STATUS，
  不接受串口缓冲回放的第 3 轮 PASS。
- VM2 必须观察到 VM1 的第 3 条入站心跳，VM3 必须观察到 VM2 的第 10 条，
  VM4 仍保留原来的 `count>=5` 门槛，且要求第 10 轮服务端 PASS 和 STATUS。
  所有 VM 的首次 PASS 阈值保持 3；VM4 第 3 轮 PASS 不满足末轮判定，
  必须继续到原有 `STATUS_EVERY_HEARTBEATS=10` 的重复 PASS。
  PASS/STATUS 正则及 DONE 前缀均保留数值后边界，不将 1 误匹配成 10。
- 有限客户端完成后保留 TCP 会话并等待服务端线程，避免退出客户机或在
  成功阶段主动拆除连接。没有无限心跳或忙等刷屏；
  所有推进来自 LISTEN、匹配 ACK 和显式串口命令，不使用 sleep 同步。

默认不设置这些测试变量时，应用仍保持启动宽限、4 秒心跳和持续重连的
正常演示方式。板卡、mesh 等其他消费者不切换到此有限模式。
`AXVIRTIO_CONNECT_START_DELAY_MS`、`AXVIRTIO_HEARTBEAT_PERIOD_MS` 的原有
默认值和语义不变；有限模式不使用它们模拟同步。

四台 VM 的构建环境来自各自 `[[arceos_builds]]` 的显式 `env`，
分别指定身份、轮数、`SERVER_ONLY` 和 PASS 阈值。构建器逐条重新加载 Cargo
配置，显式环境覆盖继承值，每次构建完成立即复制到独立的 `vm1..vm4.bin`，
不依赖修改进程全局环境，也不会把最后一个构建产物当作所有 VM 的镜像。
静态依据为 `scripts/axbuild/src/axvisor/guest_build.rs` 的逐条构建循环与
`apply_build_env`；镜像中的实际行为仍须由 QEMU 验收。

## 验收信号

除原有 `fail_regex`（四台 VM 的 FAIL、初始化错误、panic）外，应核对：

1. LISTEN 后才发出前驱 `vm start`；VM4 没有任何客户端连接尝试。
2. VM1 的 `cpus=2`；三段 TCP 会话均有多个正确匹配的 ACK。
3. VM2 首次 `heartbeats=3`，切换控制台并输入 `continue` 后同一会话
   出现第 4..10 轮、第 10 轮 PASS/STATUS 和 `DONE role=client heartbeats=10`，
   VM1 则为 `DONE role=client heartbeats=3`，期间不重连。
4. VM3 第 10 轮和 VM4 的 `HB_RX count=10 seq=10`、服务端第 10 轮 PASS/STATUS；
   最终各客户端日志总数有界，停止输入不会继续发送。
5. 重复整个场景，排除串口回放或上次运行状态依赖。独立验收可临时恢复旧
   guest 行为证明新步骤不会把重复 PASS 当成完成；故意损坏 ACK 对端、
   序号或 HB 身份/序号时必须触发 FAIL，不能产生对应成功标记。

整合后由唯一检查人运行 `cargo fmt`、
`cargo xtask clippy --package arceos-virtio-net-peer` 及上述 QEMU 命令。
本目录实现阶段不运行构建、格式化或测试，运行结果以集中验收记录为准。
