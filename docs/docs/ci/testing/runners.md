---
sidebar_position: 4
sidebar_label: "执行环境"
---

# 执行环境


## 1. 调度与隔离

Jenkins Agent 在宿主机执行检查，GitHub App 通过 Checks API 展示结果。

### 1.1 Jenkins 节点

`scripts/jenkins/planning/layout.py` 列出两台宿主机上的八个 Agent。Executor 分配独立工作区。测试按需启动容器，结束后回收，宿主机缓存由 Maintenance 维护。

### 1.2 GitHub Runner

日常 Webhook 派发无须 GitHub Runner。`jenkins-ci.yml` 和 `jenkins-external-pr.yml` 使用 GitHub 托管环境处理手动请求、镜像验证及外部 PR。

## 2. 运行环境

检查的容器镜像和硬件能力决定可执行范围。部署前核对维护任务生成的节点报告。

### 2.1 镜像与虚拟化

普通检查使用标准镜像，需要 LVZ 的任务显式选择专用镜像。NixOS 检查使用 Nix 镜像。Intel VMX 需要容器可读写 `/dev/kvm` 并支持嵌套虚拟化。当前 Jenkins 未启用 AMD SVM。

### 2.2 板卡任务

板测运行在 Jenkins 节点上，通过 OSTool Server 申请目标板。当前日常板测包括 VisionFive2、SG2002、BananaPi K3、ASUS NUC15CRH 和天虹 MiniPC D3。其他板测模板保持注释，下列 OrangePi 资源说明供接入前核对。

三条 virtual 检查使用普通 `OrangePi-5-Plus` 板卡类型，无需 `--board-type` 覆盖，固定
目录 `/home/orangepi/robot-ci/aka-rk3588-virtual`，入口
`./run_vision_usb_ci_once.sh 28.0`。部署前需确认候选板带 UVC 摄像头和 `0403:6001` FT232 回环
接线；这些检查只驱动 UVC、RKNN 推理和 FT232 收发，不驱动车轮或机械臂。AxVisor + Linux
的 guest VM 使用 AxVisor 宿主上的 `/guest/linux/orangepi-5-plus-6.1.99` 和共享 eMMC
根 `/dev/mmcblk0p2`。

FT232 传输通道由 board TOML 固定：原生 Starry 与 AxVisor + Starry 显式设置
`FTDI_TRANSPORT=usb`，AxVisor + Linux guest 显式设置 `FTDI_TRANSPORT=tty`。三条检查
都只消费人工同版部署到固定目录的包，CI 不自动打包或部署。

五个真机用例使用已注册的 `OrangePi-5-Plus-Robot-UART6` 板型，普通 CI 和 nightly 共用
`orangepi-5-plus-robot-uart6` 资源组。matrix job 的 GitHub concurrency group 按
`run_id + matrix.id` 隔离，各 job 可以并行编译准备；单块 UART6 物理夹具的独占由
板卡服务的 lease 保证。axbuild 构造板卡运行请求时，默认由板卡服务等待资源 30 分钟，
超过等待时间返回 `wait_timeout`；交互式板卡连接仍使用 ostool 原有等待行为。
等待时间计入 job timeout，等待中的 job 仍占用 runner。
普通 CI 单独调度 AxVisor + Starry 单客户机，两个双客户机用例按同一入口依次运行，
分别申请板卡会话。DualGuest job 的总超时为 90 分钟，为两次独立的资源等待、编译准备及板测
保留时间。AxVisor + Linux 单客户机和原生 Starry 由 AxVisor Nightly 调度。

单客户机在 `/home/orangepi/robot-ci/0.3.0/single` 执行
`./run_single_pick_ci.sh --pick-park 28.0`，由当前系统直接访问 UART6（`/dev/ttyS6`）。
AxVisor 启动的 Linux 和 Starry 单客户机分别使用
`/guest/rootfs-aarch64-orangepi-jammy-0.img` 和 `/guest/rootfs-aarch64-orangepi-jammy-1.img`，
两份现有镜像中都要在上述版本目录安装单客户机包与启动器。Linux 内核使用板端
`/guest/linux/orangepi-5-plus-6.1.99-robot-virtio`，Starry 客户机内核由当前代码构建。

双客户机分别在 `/home/orangepi/robot-ci/0.2.0/dual/linux` 和
`/home/orangepi/robot-ci/0.2.0/dual/starry` 执行
`./run_dual_pick_ci_once.sh --pick-park --min-fps 28`，由 Zephyr 独占 UART6，
通过 IVSHMEM 接收感知数据和配置。Linux 客户机使用 `sudo -n` 直接运行感知脚本，
免密授权只匹配上述脚本和参数。配套的 Zephyr 程序和设备树放在
`/guest/robot-ci/0.2.0/zephyr`。部署清单和验收条件见源码目录
`tests/system/axvisor/board/orangepi-5-plus/robot/README.md`。

## 3. 宿主要求与容量

部署前运行 `tgoskits-maintenance`，同时查看两台宿主机的资源情况。

### 3.1 预检范围

检查节点在线状态、镜像版本、磁盘余量、Docker 权限和板卡服务。仅有 `linux` 标签不能证明 KVM 能在容器中启动。

### 3.2 调度上限

八个 Agent 各配置四个 Executor 时最多有 32 个执行槽。实际并发还取决于主机内存、CPU、构建资源限制与板卡租约。
