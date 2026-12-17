# AxVisor + StarryOS 单客户机 UART6 捡球 CI

该用例在 `OrangePi-5-Plus-Robot-UART6` 上运行。StarryOS 客户机同时负责 USB 摄像头采集、
NPU 推理和执行器控制，车轮和机械臂接到客户机的 `/dev/ttyS6`。

## 资产

[客户机配置](guest.toml) 将 `/guest/rootfs-aarch64-orangepi-jammy-1.img` 作为 VirtIO 根盘。
镜像内 `/home/orangepi/robot-ci/0.3.0/single` 放置 0.3.0 运行包、板卡标定、
`config/lekiwi_pick_park_config.txt` 和 CI 专用脚本 `run_single_pick_ci.sh`。
根盘需提供 `/usr/bin/setsid`；USB 摄像头 `0ac8:0346`、NPU 和 UART6 由宿主设备树分配给客户机。
资产部署见 [真机机器人测试](../robot/README.md)。

自动用例先通过 [host_prepare](smoke/guest-builds.toml) 构建当前源码的单 CPU StarryOS。
手动启动 AxVisor 前，从仓库根目录先构建同一客户机。

```sh
cargo xtask starry build \
  --config test-suit/axvisor/board/orangepi-5-plus/robot-real-starry/configs/starry-guest-build.toml \
  --smp 1
```

## 自动测试

按测试要求架空车轮并留出机械臂活动空间。从工作站的 TGOSKits 仓库根目录执行：

```sh
cargo xtask axvisor test board --board orangepi-5-plus-robot-real-starry
```

AxVisor 普通 CI通过 [板卡用例](smoke/board-orangepi-5-plus-robot-real-starry.toml) 执行。两个
10 秒性能窗口均须达到 28 FPS，三轮双向反馈须成功。模拟到球后执行一次抓取，
随后在 2.5 秒内收臂并连续三次确认关节反馈落在容差内。完成最终停车后，
脚本输出 `[ROBOT_CI] RESULT=PASS attempts=1`，板卡用例在同步完成后检查
`ROBOT_CHECK_EXIT=0`。

## 交互复查

在开发机执行。板卡类型及 UART6 的本次启动设置由 [交互配置](configs/uboot-shell.toml) 指定。

```sh
cargo xtask axvisor board \
  --config test-suit/axvisor/board/orangepi-5-plus/robot-real-starry/build-aarch64-unknown-none-softfloat.toml \
  --board-config test-suit/axvisor/board/orangepi-5-plus/robot-real-starry/configs/uboot-shell.toml
```

在 AxVisor Shell 执行 `vm list`，确认 VM1 为 `running`，再执行 `vm console 1`。
在客户机 Shell 运行：

```sh
cd /home/orangepi/robot-ci/0.3.0/single
./run_single_pick_ci.sh --pick-park 28.0
echo $?
```

确认车轮停止，按 Ctrl+X 后按 h 返回 AxVisor，再按 Ctrl+A 后按 x 结束会话。
重新测试时由板卡运行器复位。
