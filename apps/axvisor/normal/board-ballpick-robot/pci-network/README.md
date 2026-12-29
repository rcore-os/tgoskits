# Linux 客户机 PCIe 网卡通信

## 测试用途

启动 Ubuntu 客户机后，确认客户机识别出 BallPick-Robot 直通的 RTL8125 PCIe 网卡，并能从该物理网口 ping 通 `www.baidu.com`。

直通后 PCIe 控制器和网卡归客户机所有，宿主不再使用；受宿主中断后端限制，本例走 PCI INTx 中断而不是 MSI。客户机根文件系统使用独立 VirtIO 块设备，物理 eMMC/SD 仍由 AxVisor 使用。

## 边界

交互配置不自动注入命令或判定结果。必须检查客户机中的物理 RTL8125 设备、所选网口及该网口发出的 ping；宿主或其他接口连通不能替代客户机物理网卡验收。

## 运行前确认

在 tgosimages 仓库执行：

```bash
./build.sh platform orangepi-5-plus all
```

板卡原生 Linux 中应部署：

```text
/guest/
├── linux/orangepi-5-plus
└── rootfs-aarch64-orangepi-jammy-0.img
```

这里的无版本号文件名不代表任意内核均可使用。本例要求 Rockchip BSP 内核 `6.1.99-rockchip-rk3588`，并配套同一内核的 RTL8125 模块。自动用例会先打印 uname -a 和实际 release；版本不符即输出失败标记，不继续执行网卡检查。版本正确后仍需通过 PCI 设备识别、链路、DHCP 和 ping，版本号本身不替代通信验收。

正式构建入口为 tgosimages 的上述 all 命令，内核产物为 IMAGES/orangepi/linux/orangepi-5-plus，部署到板卡原生 Linux 的 /guest/linux/orangepi-5-plus。部署时记录 tgosimages 提交、构建日志和该产物 SHA256，并对比板端文件：

```bash
# 构建机：构建完成后记录来源与产物摘要
git -C "$HOME/tgosimages" rev-parse HEAD
sha256sum "$HOME/tgosimages/IMAGES/orangepi/linux/orangepi-5-plus"
# 板卡原生 Linux：在启动 AxVisor 前核对已部署文件
sha256sum /guest/linux/orangepi-5-plus
```

两边 SHA256 应相同；不能用文件名相同代替部署核对。板端文件来源不明时，应重新部署可追溯的配套产物并核对摘要。

Linux 内核和客户机 ext4 应来自同一轮构建。客户机文件系统内需要：

- `ip`、`ping`、`dhclient`、`timeout` 和 `udevadm`。
- 与客户机 `uname -r` 一致的模块目录和模块索引。RTL8125 驱动已内置时，无需加载模块。

tgosimages 将对应内核的模块树安装到客户机 `/usr/lib/modules/`，Jammy 的 `/lib` 别名访问同一目录。

将板卡接入提供 DHCP、DNS 和公网访问的网络，确保至少一个 RTL8125 网口已接线，且网络允许向 `www.baidu.com` 发送 ICMP Echo 请求。

本例客户机使用2 GiB内存、一个 Cortex-A76 vCPU（MPIDR `0x400`）。PCIe 控制器及其依赖设备由 [configs/linux.toml](configs/linux.toml) 分配，宿主构建配置不接管这些网卡。

## 启动

将命令中的 `<板卡类型>`、`<服务地址>`、`<端口>` 替换为实际值。

以下命令从 TGOSKits 仓库根目录执行，配置文件直接使用仓库内路径。

```bash
export PATH=/opt/aarch64-linux-musl-cross/bin:$PATH
cargo xtask board ls --server <服务地址> --port <端口>

cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/pci-network/ping/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/pci-network/configs/uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>
```

交互配置保留 `axvisor.vm_start=1`，不自动输入客户机命令。看到 `axvisor:/$` 后执行：

```text
vm list
vm console 1
```

进入 VM1 `linux-pci-network` 后，等待 Ubuntu 通过 `/sbin/init` 完成启动并在 `ttyS0` 自动登录 root。看到 `root@<主机名>:~#` 后，在该串口 Shell 中执行下面两步。

交互配置不设置终端总超时，空的 `shell_check_steps` 和 `fail_regex` 将输入与结果判定交给测试者。`Ctrl+X` 后按 `h` 返回 AxVisor；`Ctrl+A` 后按 `x` 释放板卡。外层命令返回 0 仅表示会话正常结束，不替代后续功能判定。

## 测试步骤

先找到客户机为 RTL8125 注册的接口，再使用该接口访问公网域名。

### 1. 确认网卡和驱动

查看系统启动后注册的网络接口。只有接口对应的 PCI 设备为 `10ec:8125` 且已绑定驱动，才会打印该接口的名称、PCI 地址和驱动。

```sh
for p in /sys/class/net/*; do
    d=$p/device
    if [ "$(cat "$d/vendor" 2>/dev/null)" = 0x10ec ] &&
       [ "$(cat "$d/device" 2>/dev/null)" = 0x8125 ] && [ -L "$d/driver" ]; then
        driver=$(readlink "$d/driver")
        pci=$(readlink -f "$d")
        printf 'RTL8125 [10ec:8125] pci=%s driver=%s interface=%s\n' "${pci##*/}" "${driver##*/}" "${p##*/}"
    fi
done
```

看到 `RTL8125 [10ec:8125]` 以及对应的驱动和接口名，即确认客户机已识别网卡并注册网络接口。

### 2. 从该物理网口 ping 百度

将 `<接口名>` 换成上一步查到的已接线接口。启用后等待链路协商，确认载波为 `1`。

```sh
n='<接口名>'
ip link set "$n" up
cat "/sys/class/net/$n/carrier"
```

如果 `ip -4 addr show dev "$n"` 没有显示 IPv4 地址，执行 `timeout 45 dhclient -1 "$n"` 获取地址。随后使用 `-I` 指定该网口 ping 百度。

```sh
ip -4 addr show dev "$n"
timeout 20 ping -4 -n -I "$n" -c 5 -W 2 www.baidu.com
```

预期输出显示百度域名解析出的 IP 地址，至少收到一个 ICMP Echo Reply，且命令返回 0。

## 判定

以下条件全部满足才通过：

1. 客户机识别到 RTL8125，且驱动正确绑定。
2. 接线接口 carrier=1，并取得 IPv4 地址。
3. 经该物理网口向 `www.baidu.com` 发送 ping 并收到回复。

仅列出 PCI 设备、驱动加载成功或有 IP 地址，都不足以证明通信通过。本配置的通过结果只覆盖 INTx 路径。

## 结束

在客户机执行 `poweroff`。关机后返回 AxVisor，仍在客户机控制台时按 Ctrl+X、h 返回。再按 Ctrl+A、x 退出板卡会话。在构建机执行 `cargo xtask board ls --server <服务地址> --port <端口>`，确认板卡重新可用。

## 自动执行（可选）

在构建机仓库根目录执行：

```bash
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/pci-network/ping \
  --board-type <板卡类型> --server <服务地址> --port <端口>
```

自动用例等待 systemd 启动后的 root Shell，核对 PCI ID、已绑定驱动的接口和载波，必要时通过 DHCP 获取地址，再从该接口 ping 百度。要求打印 `AXVISOR_PCI_NET_PING_PASSED`，客户机正常关机，且 Cargo 返回 0。

## 配置说明

本目录分为客户机定义和 ping 子测例两层，交互配置与 ping 子测例共用相同启动参数：

| 文件 | 作用 |
| --- | --- |
| [configs/uboot-shell.toml](configs/uboot-shell.toml) | 交互启动，不注入命令或自动判定 |
| [configs/linux.toml](configs/linux.toml) | 客户机内核、独立磁盘、内存及 PCIe 设备分配 |
| [ping/build-aarch64-unknown-none-softfloat.toml](ping/build-aarch64-unknown-none-softfloat.toml) | 以 `Error` 日志级别构建 AxVisor 并注册 Linux 客户机 |
| [ping/board-ballpick-robot-linux.toml](ping/board-ballpick-robot-linux.toml) | 启动参数、客户机检查和通过条件 |
