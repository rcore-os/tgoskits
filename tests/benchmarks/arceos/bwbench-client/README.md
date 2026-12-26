# 以太网吞吐量测试客户端

此工具在 Linux 主机上收发原始以太网帧，用于测量指定接口的吞吐量。从 TGOSKits 根目录构建并指定工作模式和接口：

```bash
cargo build -p bwbench-client --release
sudo ./target/release/bwbench-client send eth0
sudo ./target/release/bwbench-client receive eth0
```

使用 QEMU TAP 后端时，将 `eth0` 替换为已连接到客户机的 TAP 接口。宿主网桥和 TAP 辅助脚本位于 [`tools/network`](../../../../tools/network)。客户机需运行与主机收发方向对应的原始帧应用。

`src/main.rs` 中的 `MAX_BYTES` 决定测试收发总量。
