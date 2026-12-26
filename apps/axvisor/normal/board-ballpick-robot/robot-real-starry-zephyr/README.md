# AxVisor Starry + Zephyr 双客户机捡球应用

Starry 使用 USB 摄像头和 NPU 识别网球，通过 IVSHMEM 向 Zephyr 发送感知结果及运行配置。Zephyr 经 UART6 控制车轮和机械臂，并将控制结果发回 Starry。有限测试要求摄像头实际识别到球，抓取和放球阶段使用预设输入验证执行器动作。

## 准备板端文件

开发阶段构建、部署下列文件。手动和自动入口都直接从板端加载这些产物。

| 板端路径 | 内容 |
| --- | --- |
| `/guest/robot-real-starry-zephyr/starryos.bin` | 带 IVSHMEM、UVC 和 NPU 支持的 Starry 内核 |
| `/guest/robot-real-starry-zephyr/zephyr` | 带 `aka run` 和 IVSHMEM 控制端的 Zephyr 二进制 |
| `/guest/robot-real-starry-zephyr/zephyr.dtb` | 同次构建生成的运行时设备树 |
| `/guest/rootfs-aarch64-orangepi-jammy-1.img` | 以 VirtIO 块设备提供给 Starry 的 ext4 根盘 |
| 根盘内 `/home/orangepi/robot/aka-rk3588-dual/` | 双客户机运行包，含 `bin/tennis-perception`、启动脚本、运行库、模型和本机标定 |

从 TGOSKits 仓库根目录构建 Starry。

```sh
cargo xtask starry build \
  --config apps/axvisor/normal/board-ballpick-robot/robot-real-starry-zephyr/configs/starry-guest-build.toml \
  --smp 1
```

将本地生成的 `target/aarch64-unknown-none-softfloat/release/starry.bin` 复制到上表的板端路径，目标文件名保留为 `starryos.bin`。使用配置好的 Zephyr SDK、Python 环境及同一版 AKA 源码构建控制固件。

```sh
apps/axvisor/normal/board-ballpick-robot/robot-real-starry-zephyr/build-zephyr.sh \
  "$AKA_SOURCE" "$ZEPHYR_BUILD"
```

将 `$ZEPHYR_BUILD/zephyr/zephyr.bin` 和 `$ZEPHYR_BUILD/zephyr/robot-control.dtb` 分别部署为上表的 `zephyr` 和 `zephyr.dtb`。构建使用 TGOSKits 的公共 IVSHMEM Zephyr 模块和 Orange Pi ECAM 配置，扩展 Zephyr 的中断表以容纳 IVSHMEM 的 MSI-X 中断。Starry 与 Zephyr 分别使用 group 9 的 peer 0 和 peer 1。

从已适配 IVSHMEM 的 AKA 源码生成 `tennis-perception` 和配套启动脚本。交叉编译时，`TGOSKITS_ROOT` 指向本仓库，`DUAL_RUNTIME_LIB_DIR` 指向配套 AArch64 运行库目录。使用与根盘兼容的工具链。将新程序、脚本、运行库和模型部署到上表的根盘内部目录，沿用这台机器的 `config/lekiwi_calibration.json` 和 `config/lekiwi_pick_config.txt`。演示入口 `run_dual_pick_demo_once.sh` 与 `run_dual_pick_ci_once.sh`、`run_dual_pick.sh` 及支持 `--robot-demo-once` 的程序须一起部署。

在板卡原生 Linux 中为部署临时挂载根盘镜像。确认镜像未被客户机使用后再挂载，部署完校验文件并卸载。将 Feetech 总线通过适配器接到板卡的 UART6_M1。40 针排针的物理 8 号是 TX，10 号是 RX，与适配器交叉连接并共地。USB 摄像头接板卡。测试前架空车轮、留出机械臂活动空间，并将网球放在摄像头视野内。

## 手动测试

进入 TGOSKits 根目录并启动 AxVisor。

```sh
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/robot-real-starry-zephyr/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/robot-real-starry-zephyr/configs/uboot-shell.toml \
  --board-type BallPick-Robot-Real --server <服务地址> --port <端口>
```

看到 `axvisor:/$` 后，确认 Starry 和 Zephyr 均为 `running`，进入 Zephyr。

```text
vm list
vm console 2
```

在 Zephyr Shell 启动控制线程，查看 `aka_run=0` 和 `aka_state=running result=0`。

```text
aka run
aka status
```

等待 Zephyr 完成控制器初始化，看到 `ZEPHYR_IVSHMEM_READY peer=0` 后，按 `Ctrl+X`，松开后按 `h` 回到 AxVisor，再进入 Starry。

```text
vm console 1
```

进入运行包目录，执行一次联调演示。

```sh
cd /home/orangepi/robot/aka-rk3588-dual
./run_dual_pick_demo_once.sh
echo $?
```

核对识球标记 `STARRY_ROBOT_BALL_SEEN ball_seen=1`、Zephyr 控制回执 `ROBOT_CONTROL_DONE ... checks=31` 和最终结果 `DUAL_PICK_DEMO_PASS ball_seen=1`。脚本退出码应为 0。控制回执覆盖动作流程、机械臂端点、三个车轮的双向反馈和最终零速。两段推理帧率仅供观察。

按 `Ctrl+X`，松开后按 `h` 返回 AxVisor。再按 `Ctrl+A`，松开后按 `x`，退出串口会话并释放板卡。

## 自动板测

```sh
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/robot-real-starry-zephyr \
  --board ballpick-robot-real-starry-zephyr \
  --board-type BallPick-Robot-Real --server <服务地址> --port <端口>
```

运行器使用同一批预置文件，依次启动 Zephyr 控制端和 Starry 测试脚本，检查实际识球、脚本通过和 `AKA_DUAL_EXIT=0`。
