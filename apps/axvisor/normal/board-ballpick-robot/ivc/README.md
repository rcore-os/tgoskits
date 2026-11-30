# 旧 IVC 传输基准

本目录只保留旧 `ivc-channel` 方案的传输基准。[benchmark](benchmark/README.md)
验证 StarryOS 与 Zephyr 四组各 100 次传输的两端结果、字节数和块数；其
prepared artifact、构建入口、板级命令和判定规则保持原样。

原生 ivshmem 功能检查位于
[`../ivshmem/functional`](../ivshmem/functional/README.md)。

## 自动执行

从 TGOSKits 仓库根目录运行旧 benchmark。配置默认使用 `BallPick-Robot`，因此
正常板卡命令只需提供服务地址和端口：

```bash
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/ivc/benchmark \
  --server <服务地址> --port <端口>
```

该入口必须完成两端客户机结果检查，且外层命令返回 0。只有当本地板卡 runner
实际注册了等价物理 UART6 profile 时，才需要显式追加
`--board-type OrangePi-5-Plus-Robot-UART6` 覆盖默认值。
