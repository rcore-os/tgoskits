# OrangePi捡球机器人场景

标准板卡测试保留在上一级；此目录只组织基于OrangePi的机器人场景。

| 场景 | 客户机 | 检查 |
| --- | --- | --- |
| `robot-virtual-linux` | Linux | 视觉/RKNN与FT232回环，28 FPS门槛，不驱动车轮或机械臂 |
| `robot-virtual-starry` | Starry | 同类视觉/RKNN与USB FTDI回环，28 FPS门槛 |
| `dual-linux-zephyr` | Linux＋Zephyr | 感知、ivshmem 通信、Zephyr 机器人控制流程 |
| `dual-starry-zephyr` | Starry＋Zephyr | Starry感知与Zephyr机器人控制流程 |

每个场景仍有自己的构建和板端配置、客户机配置及`tests/`检查。一次启动中的成员由`checks`按序引用；板端配置统一使用 `board-orangepi-5-plus.toml`，场景路径增加`robot/`，例如`board/orangepi-5-plus/robot/robot-virtual-linux`。使用 `--board orangepi-5-plus --test-case robot-virtual-linux` 选择该场景。

`common/guests/zephyr-dual/guest.toml`只由两个双客户机场景共享，不与标准板卡测试混放。目录移动不改变客户机镜像、CPU分配、设备所有权、业务门槛或CI登记。

## 真机 CI 资产

所有真机用例使用 `OrangePi-5-Plus-Robot-UART6`，在原生 Linux 下部署。各感知系统的运行包
放在其根文件系统的 `/home/orangepi/robot-ci` 下，按版本和场景分别存放。

两个 AxVisor 单客户机场景和原生 Starry 使用同一份 AKA 0.3.0 单客户机程序、板卡标定和
板端 CI 启动器 `run_single_pick_ci.sh`。将启动器和运行包部署到物理根盘与两个现有 VirtIO 根盘的
`/home/orangepi/robot-ci/0.3.0/single`。
Linux 使用 `/guest/rootfs-aarch64-orangepi-jammy-0.img`，Starry 使用
`/guest/rootfs-aarch64-orangepi-jammy-1.img`。部署时在原生 Linux 的板卡租约内挂载对应根盘，
写入版本目录后卸载，再启动客户机。

单客户机和原生 Starry 的板级设备树基于 `platforms/axplat-dyn/boards/orangepi-5-plus/hardware/orangepi-5-plus-robot-uart6.dtb`。
它以 `platforms/axplat-dyn/boards/orangepi-5-plus/hardware/orangepi-5-plus.dtb` 为基线，将 UART6 标为启用。
AxVisor 的 Linux 和 Starry 单客户机在根级直通基线上显式选择 UART6，
并用各自的排除项保留宿主设备。

```sh
dtb=platforms/axplat-dyn/boards/orangepi-5-plus/hardware/orangepi-5-plus-robot-uart6.dtb
cp platforms/axplat-dyn/boards/orangepi-5-plus/hardware/orangepi-5-plus.dtb "$dtb"
fdtput -t s "$dtb" /serial@feb90000 status okay
```

两个 AxVisor 单客户机场景和原生 Starry 的板卡入口都加载这份设备树。

双客户机感知程序分别放入 `/home/orangepi/robot-ci/0.2.0/dual/linux` 和
`/home/orangepi/robot-ci/0.2.0/dual/starry`，
控制固件 `orangepi-robot-control-sdk.bin` 和对应设备树 `orangepi-robot-control-sdk.dtb`
放在 AxVisor 宿主文件系统的 `/guest/robot-ci/0.2.0/zephyr`。Starry 感知端取自 AKA 0.2.0
双客户机发布包。
Linux 感知端使用 Linux 后端构建的 `tennis-perception`，按同版短流程协议配套部署。
Linux 感知程序需要读取 IVSHMEM 的 PCI capability。按 [Linux 启动与授权说明](dual-linux-zephyr/README.md)
配置固定脚本和参数的免密授权。CI 通过 `sudo -n` 在部署目录直接运行感知程序。

两个双客户机配置使用 `ivshmem-pci`，感知端为 peer 0，Zephyr 为 peer 1。
`max_peers = 3` 是 message lanes 的最小槽位数，第三个槽位空置。Zephyr 独占 UART6。

各程序目录保留对应板卡的标定，短流程从各自的 `config/lekiwi_pick_park_config.txt`
加载抓取姿态、轮速与收臂目标。单客户机执行 `./run_single_pick_ci.sh --pick-park 28.0`，
双客户机执行 `./run_dual_pick_ci_once.sh --pick-park --min-fps 28`。
检查两个 10 秒窗口均达到 28 FPS、三轮双向反馈成功、完成模拟抓取后 2.5 秒内收臂并
连续三次通过关节容差检查，以及最终停车和正常退出。双客户机还要求控制回执和
IVSHMEM 清理成功。

普通 CI 运行 [Starry 真机单客户机](../robot-real-starry/README.md) 和两个双客户机。
[Linux 真机单客户机](../robot-real-linux/README.md) 与原生 Starry 由 nightly 调度。
同一块物理板由共享资源组串行使用。

两个双客户机流程涉及真实底盘和机械臂，执行前确认现场安全与板型/接线匹配；流程通过不等于实际夹球成功。构建、启动、资产和判定细节见各场景README及运行配置。

目录名中的`virtual`表示使用FT232回环模拟执行器，摄像头、NPU和客户机仍真实运行；不表示使用QEMU。双客户机真实执行器场景保持原名，独立的真实单客户机应用目录也保持原名。在 `--board orangepi-5-plus` 下用 `--test-case robot-virtual-linux,robot-virtual-starry` 选择两个虚拟执行器场景。
