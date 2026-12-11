# ArceOS 128 台客户机启动与删除

## 测试用途

- **批量启动**　启动 128 台 ArceOS，由同一个 Linux 观察端逐台 ping，确认 128 个地址全部可达。
- **批量删除**　在用例一的同一次板卡会话中删除全部 128 台 ArceOS，再由观察端检查原地址是否仍可达。

## 运行前确认

默认用例共运行 129 台客户机，资源和地址如下。

| 客户机             | 资源                        | 地址                 |
| ------------------ | --------------------------- | -------------------- |
| VM1～VM128，ArceOS  | 每台 1 vCPU、32 MiB，共 4 GiB | 10.0.2.15～10.0.2.142 |
| VM129，Linux 观察端 | 1 vCPU、1 GiB               | 10.0.2.2、10.0.2.143   |

ArceOS 轮流固定到 RK3588 的 8 个物理核，每核 16 台。Linux 固定到物理核 7 并共享调度。客户机合计 129 个 vCPU 和 5 GiB RAM。按 8 GB 内存档设计，剩余物理内存用于 AxVisor、页表和设备缓冲区。

128 台 ArceOS 共用一份镜像，由独立 MAC 确定身份：`52:54:00:20:01:N` 对应 VMN 和 `10.0.2.(14+N)`。每台有独立内存和虚拟网卡，不挂载磁盘。Linux 使用独立 MAC `52:54:00:20:02:01` 和独立客户机 ext4。

### 板端预置镜像

板卡 eMMC 的 `/guest` 目录应包含以下文件：

```text
/guest/
├── arceos/arceos-virtio-net-peer-mac.bin
├── linux/orangepi-5-plus
└── rootfs-aarch64-orangepi-jammy-0.img
```

128 台 ArceOS 共用 `arceos-virtio-net-peer-mac.bin`，各自根据虚拟网卡 MAC 确定身份。Linux 观察端的 ext4 根盘需预置 `ip`、`ping` 和基本 Shell 工具，运行时由本用例独占。

## 用例一：批量启动 128 台 ArceOS

**测试输入或条件**　BallPick-Robot 板卡已预置上述 ArceOS 镜像、Linux 内核和 Ubuntu 根盘。

### 测试步骤

以下命令以 `BallPick-Robot` 和板卡服务 `10.3.10.60:2999` 为例。每条 AxVisor 命令执行完并返回提示符后，再输入下一条命令。按 `Ctrl+X`、`h` 从客户机控制台返回 AxVisor。

**1. 在构建机的 TGOSKits 仓库根目录生成 128 台 ArceOS 的配置。**

```bash
bash apps/axvisor/normal/board-ballpick-robot/virtio-net-peer/vcpus/orangepi-arceos-virtio-net-test.sh gen
```

配置生成在 `target/axvisor-arceos-net-scale/`，文件名为 `vm1.toml` 至 `vm128.toml`。

**2. 编译并启动 AxVisor。**

```bash
export PATH=/opt/aarch64-linux-musl-cross/bin:$PATH
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/virtio-net-peer/vcpus/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/virtio-net-peer/configs/uboot-shell.toml \
  --board-type BallPick-Robot --server http://10.3.10.60 --port 2999
```

**3. 看到 `axvisor:/$` 后，确认 VM129 为 `running`，并进入 Linux 控制台。**

```text
vm list
vm console 129
```

VM1～VM128 由第 5 步的命令依次创建并启动。

**4. 看到 Linux 的 root 提示符后，配置观察端的两个测试地址。**

```bash
ip link set eth0 up
ip addr replace 10.0.2.2/24 dev eth0
ip addr replace 10.0.2.143/24 dev eth0
ip -br addr show dev eth0
cat /sys/class/net/eth0/carrier
```

确认 `eth0` 显示两个地址，链路状态为 `1`。`10.0.2.2` 用于 ping，`10.0.2.143` 用于应答 VM128 对其下一跳的 ARP 请求。

**5. 返回 AxVisor，按 VM128 到 VM1 的顺序启动 ArceOS。**

```text
vm start 128-1
vm list
```

列表中 VM1～VM129 均为 `running`。

**6. 进入最后启动的 VM1，看到 `VM1_VIRTIO_NET_READY` 后返回 AxVisor。**

```text
vm console 1
```

**7. 进入 VM129，确认观察端地址后逐台 ping 128 台 ArceOS。**

```text
vm console 129
```

```bash
ip addr replace 10.0.2.2/24 dev eth0
ip addr replace 10.0.2.143/24 dev eth0
passed=0
for n in $(seq 1 128); do
  addr=10.0.2.$((14 + n))
  result=1
  for attempt in $(seq 1 20); do
    ping -n -I 10.0.2.2 -c 1 -W 1 "$addr" >/dev/null
    result=$?
    [ "$result" -eq 1 ] || break
  done
  echo "VM$n $addr ping exit=$result"
  if [ "$result" -eq 0 ]; then
    passed=$((passed + 1))
  fi
done
echo "$passed/128 reachable"
```

每个地址最多探测 20 次，收到回复后立即检查下一台。

**预期结果**　VM1～VM128 均为 `running`，从 VM129 ping `10.0.2.15`～`10.0.2.142` 全部有回复，输出 `128/128 reachable`。

记录用例一的结果，保持板卡供电、AxVisor 会话及客户机运行状态，然后执行用例二。

## 用例二：批量删除 ArceOS 客户机

**测试输入或条件**　用例一已通过。板卡保持供电，继续使用同一次 AxVisor 会话。VM1～VM128 和 Linux 观察端 VM129 均在运行，VM129 已确认 128 个测试地址全部可达。

### 测试步骤

**1. 返回 AxVisor，停止 128 台 ArceOS，等提示符返回后删除这 128 台客户机。**

```text
vm stop 1-128
vm delete 1-128
vm list
```

确认列表中只剩正在运行的 Linux 观察端 VM129。

**2. 进入 VM129，逐台 ping 用例一的 128 个地址。**

```text
vm console 129
```

```bash
ip addr replace 10.0.2.2/24 dev eth0
unreachable=0
for n in $(seq 1 128); do
  addr=10.0.2.$((14 + n))
  ping -n -I 10.0.2.2 -c 1 -W 1 "$addr" >/dev/null
  result=$?
  echo "VM$n $addr ping exit=$result"
  if [ "$result" -eq 1 ]; then
    unreachable=$((unreachable + 1))
  fi
done
echo "$unreachable/128 without replies"
cat /sys/class/net/eth0/carrier
sync
```

**3. 返回 AxVisor，清理 Linux 观察端。**

```text
vm stop 129
vm delete 129
vm list
```

看到 `No virtual machines found.` 后，按 `Ctrl+A`、`x` 退出串口。

**预期结果**　删除后，128 个原地址的 ping 退出码均为 `1`，输出 `128/128 without replies`，观察端链路状态仍为 `1`。清理观察端后，列表为空。

## 自动执行与判定（可选）

正式入口通过 `vcpus/smoke/guest-builds.toml` 自动生成 VM 配置，再构建并启动 AxVisor。ArceOS 和 Linux 均使用预置的板端镜像。自动运行时请将串口操作交给运行器。

### 执行完整用例

在构建机仓库根目录执行。按实际板卡服务替换示例地址和端口。

```bash
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/virtio-net-peer/vcpus \
  --board-type BallPick-Robot --server http://10.3.10.60 --port 2999
```

运行器在同一次板卡会话中依次执行 `start-128` 和 `delete-128` 并记录以下结果。`delete-128` 依赖 `start-128`，因此选择删除时也会先完成其启动和连通性检查。

```text
SCALE_START_PASS reachable=128/128
SCALE_DELETE_PASS unreachable=128/128
No virtual machines found.
```

上述标记与外层 Cargo 返回 0 必须同时成立。自动用例完成 129 台的停止和删除后释放板卡。手工流程在用例二结束时清理并退出。

### 失败定位与记录

客户机启动失败时，先检查板端是否存在 `/guest/arceos/arceos-virtio-net-peer-mac.bin`。网络未就绪时，检查 Linux 观察端是否同时持有 `10.0.2.2/24` 和 `10.0.2.143/24`。ping 返回 1 表示无回复，返回 2 表示执行或网络错误。

启动、删除或连通性检查失败时，记录失败的 VM ID、地址和串口输出。使用上面的 Cargo 入口运行时，保存终端输出和退出码。

## 配置说明

自动测试入口位于本应用的 `vcpus/` 子目录，其余配置在应用目录：

| 文件                                                                                        | 作用                                                |
| ------------------------------------------------------------------------------------------- | --------------------------------------------------- |
| [orangepi-arceos-virtio-net-test.sh](vcpus/orangepi-arceos-virtio-net-test.sh)               | 使用 `gen` 生成 128 份客户机配置                      |
| [build-aarch64-unknown-none-softfloat.toml](vcpus/build-aarch64-unknown-none-softfloat.toml) | 默认 128 台 ArceOS 加 Linux 的正式宿主构建配置         |
| [configs/uboot-shell.toml](configs/uboot-shell.toml) | 交互启动 Linux 观察端，客户机检查由人工执行 |
| [configs/linux-observer.toml](configs/linux-observer.toml)                                                   | Linux 观察客户机、独立 ext4 和虚拟网卡              |
| [configs/arceos-guest-build.toml](configs/arceos-guest-build.toml)                                           | 预置 MAC 版镜像的构建配置                           |
| [board-ballpick-robot-arceos-net.toml](vcpus/smoke/board-ballpick-robot-arceos-net.toml)   | 默认 128 台 ArceOS 加 Linux 的板卡启动、通信和移除验证 |
| [start-128.toml](vcpus/smoke/checks/start-128.toml) | 启动全部 ArceOS 并逐台 ping |
| [delete-128.toml](vcpus/smoke/checks/delete-128.toml) | 移除全部 ArceOS 后复查相同地址 |
