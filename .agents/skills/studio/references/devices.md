## 按单次运行选择实体板 server

板卡登记和运行选择分开处理。先查询实际 server 的板型。需要代为运行时再把同一个 server 传给本次运行：

```sh
cargo xtask experiment boards --server local
cargo xtask experiment boards --server SERVER
cargo xtask experiment run NAME --server SERVER --board-type BOARD_TYPE
```

`SERVER` 使用当前 CLI 接受的本机或远程端点格式。省略 server 时才沿用项目已有配置。不要为了单次运行修改全局配置，不要在命令行放置凭据。远程 server 只执行用户已授权的查询和测试。交互板测必须复用同一受管作业，不能另开串口或用新的连接冒充原作业。

普通 QEMU 流程由 xtask 按运行需要管理隔离的服务目录。只有设备管理、板卡登记和交互作业需要可用的 ostool CLI 或设备服务，实际要求以 `cargo xtask hardware doctor --json` 和当前命令错误为准。

## 控制台能力

图形会话使用同一个控制台中的显示器和 Shell。标准串口会话默认铺满 Shell。只有设备提供双向能力才能写入，普通板测输出和自动检查保持只读。显示器可见不代表设备支持键鼠注入。

现有受管图形示例由 `"$studio" hardware run --plan "$file" --profile qt-calc-interactive --detach` 启动。按回执的 run_id 关联节点，用 `hardware report RUN_ID` 核对客体实际状态。构建命令退出只代表提交结束。

真板已经分配且明确对应的采集源可用时，在工作区宿主侧运行 `"$studio" hardware video --run "$id" --source "$device"`，数据源为对应的 V4L2 采集设备或以 `-` 传入 MJPEG 管道，需安装 ffmpeg。不得猜测视频设备或尝试其他摄像头。持有同一板卡租约的适配器若提供独占双向 Unix 串口桥，可用 `"$studio" hardware uart --run "$id" --socket "$socket"` 接入。不得打开第二条板卡连接，也不得在自动测试仍持有输入时附接。没有适配器时保留日志观测，说明能力限制。
