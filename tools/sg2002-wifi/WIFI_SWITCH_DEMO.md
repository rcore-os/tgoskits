# wifi_switch — runtime Wi-Fi AP↔STA switch demo

A tiny userspace tool that drives Starry's wireless-extensions `ioctl` path
to switch the `wlan0` interface (aic8800 on sg2002) between **SoftAP** and
**Station** at runtime, without a reboot.

It exercises the full control-plane chain added in `feat/wifi-mode-switch`:

```
wifi_switch (SIOCSIW* + COMMIT)
  -> Starry socket ioctl  (kernel/src/file/wext.rs)
  -> ax_net::reconfigure_wifi
       -> rd_net::WifiControlHandle -> aic8800 WifiControl  (VIF teardown + switch)
       -> Service::reconfigure_as_{ap,sta}                  (IP / DHCP role)
```

## Build (riscv64, static musl)

Use the same cross toolchain as the other sg2002 rootfs binaries. In the
build container (`tgoskits-sg2002`):

```sh
cd /workspace/tools/sg2002-wifi
/opt/riscv64-linux-musl-cross/bin/riscv64-linux-musl-gcc \
    -static -O2 -Wall -Wextra -o wifi_switch wifi_switch.c
```

Produces a static-PIE riscv64 ELF.

## Install onto the SD card

Drop it into the Starry p3 rootfs at `/usr/bin/`, next to `tennis`,
`test_motor`, etc. (see `docs/sd-card-build.md`):

```sh
sudo cp wifi_switch /tmp/sdpart/usr/bin/
sudo chmod +x /tmp/sdpart/usr/bin/wifi_switch
```

## Run on the board

在 SE3588 上执行 `wifi_switch mode` 或 `wifi_switch mode wlan0`，AX210 在关联前、连接中和断开后都应显示 `Managed`。已注册的监听接口执行 `wifi_switch mode mon0` 应显示 `Monitor`，即使接口尚未启用。模式只说明接口角色。用 `wifi_switch status` 判断是否关联，用 `ip link` 判断接口是否启用。旧内核和未提供相应查询的驱动可能返回错误。

`wifi_switch power` 通过 `SIOCGIWPOWER` 查询 AX210 站点的省电策略。指定 `ax210.power_save=dtim` 时返回 `on`，默认返回 `off`。该值在关联前后都可读取。是否已向固件成功提交省电配置还要核对内核的 `dtim_power_save` 日志，实际功耗需外部测量。

给 `station_stress.sh` 设置 `WIFI_EXPECT_POWER=on` 或 `WIFI_EXPECT_POWER=off` 可在首次连接前、取得地址后和每次断开后检查策略。查询失败或值不符会使测试失败。未设置时不发出该查询，其他无线驱动可沿用原流程。

用 `wifi_switch protocol` 查询默认接口 `wlan0`，用 `wifi_switch protocol mon0` 查询已注册的监听接口。两者在连接前、关联后和断开后都应输出 `IEEE 802.11`。启用 `WIFI_MONITOR_CHECK` 的压力测试会同时检查两个接口的角色和协议名。请配套更新内核和工具。该命令只读取协议名，不发起扫描，也不改变连接。实际关联状态请用 `wifi_switch status` 查询。旧版内核可能不认识协议名查询，原有 `status` 命令仍可独立使用。

```sh
# Become an open SoftAP (default channel 6). This is the boot default too,
# so use it to switch BACK to AP after testing STA.
wifi_switch ap PicoClaw-Car
wifi_switch ap PicoClaw-Car 11        # explicit channel

# Join an existing network in station mode.
wifi_switch sta MyHomeWifi --pmk-stdin < /secure/network.pmk
wifi_switch off
wifi_switch sta OpenCafeWifi          # open network
```

## How to tell it worked

The boot default is SoftAP `PicoClaw-Car` on `192.168.50.1/24` with a DHCP
server leasing `192.168.50.2`. A successful switch is observable as:

1. **Kernel log** — each commit logs `wlan0: wifi mode switch complete` from
   `ax_net::reconfigure_wifi`, preceded by the aic8800 link-layer lines
   (`MM_REMOVE_IF`, then either `connected to '<ssid>'` for STA or
   `AP started, APM_START_CFM=...` for AP), and the stack role line
   (`dev N: reconfigured as STA, DHCP client enabled` /
   `... reconfigured as AP 192.168.50.1/24, DHCP server lease 192.168.50.2`).

2. **STA mode** — after `wifi_switch sta <ssid> --pmk-stdin < /secure/network.pmk`, the interface drops
   its `192.168.50.1` SoftAP address and DHCP-discovers a new one from the
   joined AP. Watch the log for `DHCP acquired address <x>`; then a client on
   that LAN can be reached (e.g. `ping`/`wget` from the board).

3. **AP mode** — after `wifi_switch ap PicoClaw-Car`, an external phone/laptop
   sees the `PicoClaw-Car` SSID again and gets `192.168.50.2` by DHCP; it can
   ping `192.168.50.1`.

4. **Round trip** — `ap -> sta -> ap` should leave you back at a working SoftAP,
   confirming repeated VIF teardown/bring-up is clean (the original goal of the
   `MM_REMOVE_IF` teardown work).

> Note: a non-zero exit with `ioctl 0x8b00 failed` means COMMIT was rejected —
> check that all of mode/ssid (and channel for AP) were staged first, and read
> the kernel log for the `reconfigure_wifi` failure reason.

## SE3588 和 WPA2 密钥输入

SE3588 的 AX210 支持 WPA2 站点模式。可不带凭据启动，等待 wlan0 注册后再连接。启动参数需要省略 ax210.join、ax210.scan 和 ax210.monitor。设置和提交需要管理权限，且须使用同一个套接字。切换会终止当前站点，失败后可重新提交。成功表示握手完成，默认由 DHCP 另行获取地址。静态地址和禁用 DHCP 的设置在重连后保留。断开时保留 wlan0。

在主机上交叉编译并将工具放到板上。

```sh
aarch64-linux-gnu-gcc -static -O2 -Wall -Wextra -o wifi_switch wifi_switch.c
```

在板上的 StarryOS Shell 连接、查看地址和断开。

```sh
wifi_switch sta MyHomeWifi --pmk-stdin < /secure/network.pmk
ip -4 addr show dev wlan0
wifi_switch off
```

密钥文件必须为当前 SSID 对应的 32 字节二进制 PMK。旧示例把口令作为命令行参数交给内核，与当前的 iw_encode_ext 接口不匹配。可在可信主机上用以下方式从本人的热点口令生成文件。仅通过受保护的途径放到板上，按密码保管。不要写到共享 TFTP、命令参数或日志。

```sh
python3 - MyHomeWifi <<'PY'
import getpass, hashlib, os, sys
ssid = sys.argv[1].encode()
password = getpass.getpass("Wi-Fi passphrase: ").encode()
if not 1 <= len(ssid) <= 32 or not 8 <= len(password) <= 63:
    raise SystemExit("Invalid SSID or passphrase length")
with os.fdopen(os.open("network.pmk", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as f:
    f.write(hashlib.pbkdf2_hmac("sha1", password, ssid, 4096, 32))
PY
```

### SE3588 上查看 AX210 状态和复测手动重连

在 StarryOS 中执行 `wifi_switch status`。断开时显示 `wlan0 disconnected`，关联后显示 BSSID、当前数据发送档位（kbit/s）和最近有效接收数据帧的信号强度（dBm）。无有效样本时显示 `signal=unavailable`。支持频率查询的 AX210 还显示当前主信道，例如 `freq=2462 MHz channel=11`。查询不会切换信道。旧内核或驱动对某项测量返回 ENOTTY 或 EOPNOTSUPP 时，工具省略不支持的频率和信道，或显示 `tx=unavailable`、`signal=unavailable`。其他读取错误会让命令失败。

工具在读取速率和信号前后分别核对 BSSID 和信道。与 [Linux 的站点查询](https://github.com/torvalds/linux/blob/7fd2df204f342fc17d1a0bfcd474b24232fb0f32/net/wireless/wext-sme.c#L257-L278)一致，地址类型须为 `ARPHRD_ETHER`，首次读到全零地址表示未关联。工具按[单播地址规则](https://github.com/torvalds/linux/blob/v6.12/include/linux/etherdevice.h#L175-L191)拒绝组播和广播 BSSID。若查询中途断开或两次结果不同，命令返回失败且不输出拼接的状态行。同一频率采用不同指数表示时按换算后的 MHz 比较。两次读取之间切换后又返回原信道的情况仍可能无法检出。

频率按 Linux [iw_freq](https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/wireless.h#L695-L707) 的尾数和十进制指数换算。比如 `m=518000000, e=1` 和 `m=5180, e=6` 都显示 `freq=5180 MHz channel=36`。不能精确表示成整数 MHz 的值和溢出值不显示。只返回信道号时，工具只显示 `channel=`，不推断频段，也不能满足 `WIFI_EXPECT_MHZ` 的要求。空闲首包和双向测速在检查点比较可用的频率和信道号，发现信道变化时中止，避免混合不同信道的测量结果。

在仓库根目录执行下列命令可离线验证用户态 WEXT 查询。测试使用各目标的 Linux UAPI 头文件构造应答，替代套接字和 ioctl 调用，检查实际命令的输出。它不访问无线网络，也不验证内核调用链。

```sh
sh tools/sg2002-wifi/test_wifi_switch.sh
CC=aarch64-linux-gnu-gcc RUNNER=qemu-aarch64 sh tools/sg2002-wifi/test_wifi_switch.sh
CC=riscv64-linux-gnu-gcc RUNNER=qemu-riscv64 sh tools/sg2002-wifi/test_wifi_switch.sh
```

发送档位不能代表应用吞吐量。用 `ip -4 addr show dev wlan0` 和 `ip route show dev wlan0` 单独确认 DHCP 和路由。其他未实现站点查询的驱动可能返回不支持。

#### 复用启动时建立的连接

在独占板上验证[实验性 WPA3 常驻连接](../../docs/design/se3588-ax210.md#实验性-wpa3-常驻连接)时，先核对本次启动使用 `ax210.sae_station`，串口报告 `DMA active`、`sae_authenticated=true`、`sae_m3_verified=true`、`sae_keys_installed=true` 和 `handshake=true`。随后运行以下命令。脚本只能验证已有连接的收发，无法独立识别认证方式。

```sh
sh station_stress.sh --current 6 && echo SE_CURRENT_OK
```

`--current` 后只接五分钟负载组数，范围为 0 到 12。填 0 时仍检查网关应答。脚本要求 `wlan0` 已关联并报告 `Managed`，等待最多 25 次地址检查，核对同一 BSSID、信道和 IPv4 路径。可配合空闲首包及 TCP/UDP 测速选项。脚本不读取 PMK，不发起连接或断开，也不启用自动恢复测试或监听测试。成功、失败和中断时都保留原连接的控制权给调用方。末次采样标记为 `SAMPLE connected-end`，无需等待断开记录。

#### 由脚本建立和释放连接

将同目录的 `station_stress.sh` 带到独占测试板，确保 `wifi_switch` 在 PATH 中，wlan0 初始断开且没有 IPv4 地址、路由或其他网络管理程序。使用无线侧独有的网关，避免其他接口通向同一网段。保持热点开启。脚本需要支持 `wifi_switch status` 的驱动和工具。开始前如检测到已有连接、地址、路由或无法查询站点状态，脚本会直接退出，不执行 `wifi_switch off`。

```sh
sh station_stress.sh MyHomeWifi /secure/network.pmk 5 0
sh station_stress.sh MyHomeWifi /secure/network.pmk 100 6
```

仅在能够模拟本机掉线的独占诊断环境中，运行 `WIFI_WAIT_RECOVERY=1 sh station_stress.sh MyHomeWifi /secure/network.pmk 1 0`。看到 `WAITING_FOR_LINK_LOSS` 后，让诊断环境向本机报告一次掉线。脚本本身不会触发掉线，也不用关闭热点。脚本在 120 次轮询内检查站点断开、IPv4 和路由清空，然后每秒检查一次，最多检查 150 次，超时输出 `AUTO_RECOVERY_TIMEOUT`。该上限覆盖 AX210 六次退避共 63 秒、六次连接各 10 秒和 DHCP 的 25 秒。脚本不会代替驱动重新发起连接。首次连接和手动重连成功后仍最多检查 25 次地址配置。只有重新关联、取回地址和默认路由、网关应答 3/3 后才会输出 `AUTO_RECOVERY_OK`。未观测到完整离线状态时判失败，不能据此区分掉线未发生和恢复快于轮询。随后按参数验证断开和手动重连。

第三个参数是首次连接之后的重连次数，第四个参数是首次连接后持续收发的组数。每组以 0.2 秒间隔发送 1501 个 1400 字节负载的包，约五分钟。脚本按每组实际发送和接收数判定丢包。默认每组丢包率须低于 1%，其他组的成功应答不能抵消某一组的失败。

每次连接须由 `wifi_switch status` 确认已关联，并取得 IPv4 地址和无线默认路由。板端需要 `awk`。测试期间只允许 wlan0 持有一个非回环 IPv4 地址，主路由表中必须只有一条经 wlan0 的默认路由，其他非回环接口不得有竞争路由。[板端脚本](station_stress.sh) 和[重连日志检查](check_station_rejoins.py) 都要求网关与站点处于同一子网且地址不同。前缀长度小于 31 时，站点和网关都不得使用子网的网络地址或广播地址。脚本打印站点状态、`WLAN_ADDRESS` 和 `WLAN_GATEWAY`，网关短测要求 3/3 应答。每次断开后等待两秒，只有站点报告离线、IPv4 地址和路由都已清除，才输出 `DISCONNECT_VERIFIED`。

首次连接、手动重连和自动恢复取得地址后，分别记录 BSSID、地址、前缀长度及网关。重连时允许选中另一个接入点或取得不同的租约。地址或路由查询失败、路由不唯一时输出 `WLAN_PATH_INVALID`。

每次网关短测、每组长测、监测压力测试和测速脚本执行前后都要核对当前路径。地址、前缀或网关改变，或无法重新确认路径时，输出 `WLAN_PATH_CHANGED`。即使没有指定频率，也会查询站点状态。掉线或无法确认关联时输出 `WLAN_ASSOCIATION_UNCONFIRMED`，同一轮内切换接入点时输出 `WLAN_BSSID_CHANGED`，均判本轮失败。两次采样之间发生且已恢复的变化无法检出。地址不变也不能单独证明 DHCP 续租成功。

重连阶段的 `REJOIN_FAILED` 表示连接、状态或网络配置检查失败。若连接检查已经通过，但网关短测没有收到全部应答，脚本会打印 `GATEWAY_FAILED` 和轮次，重新查询站点状态并采样内存、接口以及可用的队列统计。首次连接记为第 0 轮。重连阶段出现这两类失败后，脚本仍会尝试断开并继续下一轮，最终返回非零状态。PMK 文件由调用者管理。

首次采样失败或尚未尝试连接时，脚本不会断开站点。发起连接后，即使连接命令失败或脚本收到 HUP、INT、TERM，也会尝试断开并核对离线状态。同一轮最多调用一次 `wifi_switch off`。清理成功仍保留原来的失败状态。断开失败、无法确认离线或退出时临时报告删除失败，会打印 `CLEANUP_FAILED` 或 `REPORT_CLEANUP_FAILED`，返回 125 并停止后续轮次。此时先检查站点、地址和路由，再安排下一次运行。强制终止进程或内核崩溃时，脚本无法执行退出清理。

在仓库根目录运行 `sh tools/sg2002-wifi/test_station_cleanup.sh` 可复测上述站点清理逻辑。该检查在独立 Shell 中模拟站点、路由和网关，不需要板卡或密钥。它验证连接和断开次数、清理结果及退出状态，覆盖自动恢复后网关改变、路由查询异常、应答统计不完整和长测时地址改变。驱动是否实际释放资源仍需在板上验证。

### 核对 AX210 手动重连日志

在独占板卡上保留内核的 `AX210 station counters` 日志。每次只记录一次手动重连测试，从 `SAMPLE initial` 开始，直到脚本成功退出后打印的结束标记。不要混入之前的超时注入或自动恢复阶段。以下命令在板端运行，脚本返回失败时不会输出成功标记。

```sh
sh station_stress.sh MyHomeWifi /secure/network.pmk 100 0 && echo SE_REJOIN_OK
```

保存串口输出后，在宿主仓库根目录运行 [check_station_rejoins.py](check_station_rejoins.py)。若板端第四个参数为 6，宿主也须追加 `--blocks 6`。此时每组须收到至少 1486 个应答，且累计值须匹配 `LOAD_SUMMARY`。

```sh
python3 tools/sg2002-wifi/check_station_rejoins.py 100 board.log
```

检查器按轮次核对网关和地址、3/3 应答、发送队列与聚合队列清空、断开确认和结束标记。兼容既有板测的 `SE_POWER_OK`、`SE_LONG_OK` 和 `SE_RECOVERY_OK`。成对发送的每轮交付率和 MCS 统计另用 `check_station_pairs.py` 检查。

#### 一次验证超时清理、聚合、大包和手动重连

在专用 WPA2 板上启用 HT20 和双帧聚合发送。将 [station_recovery.sh](station_recovery.sh) 与 `station_stress.sh` 放在同一目录，确保 `PATH` 中可用 `wifi_switch` 和真实的 `station_pairs`。需要 `env`、`mktemp`、`timeout`、可执行脚本的临时目录和 `/proc/uptime`。保持热点开启，预留 75 分钟。以下示例要求信道 11，其他频点按实际情况修改或省略 `WIFI_EXPECT_MHZ`。

```sh
WIFI_EXPECT_MHZ=2462 sh station_recovery.sh MyHomeWifi /secure/network.pmk
```

入口保留 `WIFI_EXPECT_MHZ` 和 `WIFI_EXPECT_POWER` 两项可选约束。它为两次运行分别设置环境，固定负载轮数和默认丢包门槛。临时替身只在第一次调用中可见，不覆盖已安装的工具。超时后还要确认进程已退出、站点已离线并清理临时目录，才会开始第二次连接。只有全部阶段返回成功才输出 `SE_RECOVERY_OK`。保留完整串口日志，在宿主机检查发送计数、队列快照与每轮应答。

```sh
python3 tools/sg2002-wifi/check_station_rejoins.py 100 board.log --recovery-pairs 5 --blocks 6
```

恢复后运行 5 轮聚合、6 组大包和 100 次手动重连。检查器核对首次断开时的发送计数，每个普通发送描述符最多承载一个请求，双帧聚合最多承载两个。容量至少要覆盖 2500 个成对请求、首次网关检查的 3 个应答和六组大包的实际应答数。超时阶段与后续重连各自使用独立计数。这个下限可排除计数不足的日志，无法单独证明每个请求都在 HT20 档位发送。复查未运行大包阶段的历史日志时省略 `--blocks 6`。

故障阶段先输出 `STALL_READY`，在独立连接中用临时替身输出 `STALL_ENTER` 并休眠 90 秒。检查器只接受首轮由 45 秒超时工具终止的记录，状态码须为 124 或 143。发送队列清空并断开后，板端须报告 `STALL_DURATION 秒数 EXIT 状态码`，状态码应与 `PAIR_ABORT` 一致，用时至少 44 秒且小于 90 秒。旧脚本把超时统一映射为 1，日志检查器仅在其他证据完整时兼容这种记录。移除替身并确认站点离线后输出 `STALL_CLEAN`。这个阶段独立计数，不计入恢复后的重连和内存样本。

恢复阶段用原工具运行 `WIFI_PAIR_ECHO=1 WIFI_PAIR_TRACE=wlan0 WIFI_PAIR_ROUNDS=5`，最后输出 `SE_RECOVERY_OK`。检查器复用[成对回显检查](check_station_pairs.py)，要求每轮 500 个请求至少收到 496 个不同应答，重复和无效应答均为零，每轮有完整队列快照，首次断开时有聚合发送成功记录和至少一次无重试的 MCS 7 成功记录。此模式只验证发送工具超时后的清理与重新连接，热点断线自动重连需另测。

板端在首次断开和每十次重连断开后记录 `MemFree`。读数缺失、重复或格式错误时输出 `MEMORY_SAMPLE_FAILED` 及采样位置。检查器按时间顺序输出 `idle_kib`，`delta_kib` 是最后一个十轮采样点相对首次断开的变化量。该值包含全系统内存波动，不能单独证明驱动泄漏。

### 长测后检查空闲唤醒

将 [station_idle.sh](station_idle.sh) 和 [station_stress.sh](station_stress.sh) 放在同一目录。下面的例子先完成一组五分钟负载，再在同一次关联中采集 20 次空闲后的首包延迟。采样通过后断开并执行两次手动重连。示例上限为 100 毫秒，可按实际目标调整。

```sh
WIFI_IDLE_ROUNDS=20 WIFI_IDLE_SECONDS=5 WIFI_IDLE_MAX_P95_MS=100 \
    sh station_stress.sh MyHomeWifi /secure/network.pmk 2 1
```

设置以上任一非空变量即可启用采样。默认采样 10 次，每次等待 5 秒，默认不限制 P95。只设置 `WIFI_EXPECT_MHZ` 不会启用采样。参数范围和时延统计见[空闲唤醒验证](../../docs/design/se3588-ax210.md#1011-保持关联时的实验性省电模式)。

可选的 `WIFI_IDLE_REQUIRE_QUIET=1` 单独设置也会启用采样，默认值为 0。它要求预热包让 wlan0 的接收和发送包数都增加，并要求每段等待期间两个计数保持不变。若有其他流量，脚本输出 `IDLE_TRAFFIC round=N` 后立即失败，不再发送该轮探测，也不输出时延分布。只有全部等待期均通过且收齐应答，才会输出 `IDLE_QUIET verified=N`。这一检查只覆盖接口可见的流量，无法确认射频是否休眠。

连接前会通过 `station_idle.sh --check` 核对参数和所需命令，失败时输出 `IDLE_CONFIG_INVALID`，返回 2。采样在可选的并发监测、双向测速和持续收发结束后运行。采样缺失、超过延迟上限或路径变化时，长测脚本停止后续重连并执行退出清理。采样本身不接收密钥文件路径，也不会主动断开连接。

### 核对同一次关联内的 DHCP 续租

在专用 WPA2 测试板上，从离线状态开始，打开 Info 级内核日志。将 [station_idle.sh](station_idle.sh) 与 [station_stress.sh](station_stress.sh) 放在同一目录。确认热点租期和首次续租时间 T1，选择足以覆盖一次 T1 和至少两个后续采样点的测试时长。下面按 7200 秒租期、默认 T1 为 3600 秒设置，板测超时可设为 4500 秒。保持热点开启，不切换站点，关闭其他主动流量测试。

```sh
WIFI_EXPECT_MHZ=2462 WIFI_IDLE_ROUNDS=65 WIFI_IDLE_SECONDS=60 \
    sh station_stress.sh MyHomeWifi /secure/network.pmk 0 0 && echo SE_RENEW_OK
```

将完整串口日志保存在宿主机。用[续租校验器](check_station_renewal.py)复核，前两个参数与板上采样次数、间隔秒数一致。日志应只包含一次测试，保留内核 DHCP、站点关联和发送队列统计。板测包装器可在脚本成功退出后输出 `SE_BOARD_OK` 代替 `SE_RENEW_OK`。

```sh
python3 -B tools/sg2002-wifi/check_station_renewal.py 65 60 board.log
```

校验器要求在采样期间看到一次 `wlan0: DHCP Renewing`，随后再次确认相同的地址、前缀和网关。续租确认后的首个应答可能属于之前发出的请求，因此至少还须完成一次网关探测。脚本退出前必须收齐样本、清空发送队列并确认断开。重新关联、广播重新绑定、地址变化或缺失结束标记均不能通过这一项检查。另用内核时间戳核对首次获址至续租的间隔。提前 T1 的诊断镜像只能验证请求和应答路径。

### 长测判定和 TCP/UDP 双向测速

在 SE3588 上验证双频同名热点时，可在内核启动参数的 `--` 前加入 `ax210.band=5` 或 `ax210.band=2.4`。它限定 AX210 站点关联频段，不指定某个信道。省略时自动选频。约束和回退步骤见[驱动设计第 9.2 节](../../docs/design/se3588-ax210.md)。

验证指定频率时，可设置 `WIFI_EXPECT_MHZ`。例如测试环境的目标热点运行在信道 36 时，运行以下命令检查首次连接和十次手动重连。

```sh
WIFI_EXPECT_MHZ=5180 sh station_stress.sh MyHomeWifi /secure/network.pmk 10 0
```

该参数接受四位十进制 MHz 数值，只检查实际结果，不会控制热点或强制网卡选频。脚本在首次连接、手动重连、可选的自动恢复取得地址后，以及网关短测和各负载阶段前后核对 `wifi_switch status`。频率缺失或不符时输出 `WLAN_FREQUENCY_MISMATCH` 并保留失败结果。采样之间短暂切换后恢复可能无法发现。省略参数时，每次取得地址后重新记录可用的频率和信道，允许重连时换频。同一次连接内，若检查点间频率或信道变化、出现或消失，脚本输出 `WLAN_CHANNEL_CHANGED` 并停止该段测量。若驱动始终不提供两项读数，仍可运行长测，但无法核实信道是否稳定。

[station_stress.sh](station_stress.sh) 的每组长测都要完成 1501 次发送。设置 `WIFI_MIN_REPLIES` 可指定每组最少应答数，范围为 1 到 1501，默认值为 1486。每组丢失 15 包时丢包率约为 0.999%，丢失 16 包时约为 1.066%。两者在 `ping` 中都可能显示为 1%，因此脚本使用应答数判定。以下命令运行六组，然后手动重连十次。单组低于门槛时记录 `LARGE_PING_FAILED`，后续组和重连仍会执行，最终返回非零。查看每组应答数、站点速率和信号，以及最后的 `LOAD_SUMMARY`。若 ping 提前结束，汇总保留实际发送数与非重复应答数，该组仍判失败。统计行必须完整到丢包百分比及 `packet loss` 字段，避免将尚未输出重复应答数的截断行判为成功。无法解析唯一有效的统计行时，汇总显示 `unknown`。

```sh
WIFI_MIN_REPLIES=1486 sh station_stress.sh MyHomeWifi /secure/network.pmk 10 6
```

设置 `WIFI_PARALLEL_PING=1` 可在大包长测前向同一网关并发发送两路 ICMP 请求。每路以 0.05 秒间隔发送 250 个 700 字节负载的请求。需要 `mktemp` 和支持该间隔的 `ping`。只在允许并发负载的测试网络运行。

```sh
WIFI_PARALLEL_PING=1 WIFI_MIN_REPLIES=1486 sh station_stress.sh MyHomeWifi /secure/network.pmk 1 1
```

检查两行 `PARALLEL_PING`。每路必须发满 250 个请求，按长测的最低应答比例向上取整，上例每路至少收到 248 个唯一应答。任一路出现重复应答、未达门槛、统计无效或命令失败，脚本记录 `PARALLEL_PING_FAILED`，继续长测和重连，最终返回非零。即使长测组数为零，显式开启的两路检查仍会运行。

#### 验证双帧发送

两个独立的 `ping` 进程可能在不同的发送批次运行。要让两帧更容易进入同一批次，可将 [station_pairs.c](station_pairs.c) 编译为 `station_pairs` 并放入板端 PATH。程序使用 ICMP 数据报套接字，需要相应权限。在允许负载测试的专用网络上，分别用 HT20 单帧配置和 `intel-ax210/amsdu-tx` 配置运行同一命令。

```sh
aarch64-linux-musl-gcc -O2 -static -Wall -Wextra -Werror station_pairs.c -o station_pairs
```

在板端运行以下命令，先用两路并发负载预热速率，再成对发送并重连一次。

```sh
WIFI_MIN_REPLIES=1486 WIFI_PARALLEL_PING=1 WIFI_PAIR_ECHO=1 \
    sh station_stress.sh MyHomeWifi /secure/network.pmk 1 0
```

程序向脚本核对过的网关连续发送两个 700 字节负载的请求，每对间隔约 50 毫秒，共 250 对。最后一对发送后继续接收约一秒。检查 `PAIR_ECHO` 的 500 个序号，核对应答来源、本轮标识和内容。每个序号只计一次。至少需要 496 个唯一应答且无重复和无效应答，门槛独立于 `WIFI_MIN_REPLIES`。失败时记录 `PAIR_ECHO_FAILED`，继续后续负载和重连并返回非零。

[成对回显程序](station_pairs.c) 在负载中保留本轮标识和完整序号。若本地收发或计时失败，程序输出 `PAIR_IO_ERROR` 并返回 2。`op` 和 `errno` 指明失败的操作和错误码，短发送按 `EIO` 处理。`sent` 只统计套接字完整接收的请求，`unique` 统计截至失败时收到的唯一有效应答。该轮中止，不生成 `PAIR_LOSS` 或 `PAIR_ECHO`，不能用两个计数的差值推算无线丢包率。

在首次断开时核对 `AX210 station counters`。单帧配置应有 `tx_amsdu=0`，聚合配置需观察到 `tx_amsdu_success` 大于零。两者都要检查 `tx_pending` 和 `tx_amsdu_pending` 为零。应用层收齐应答只能证明交付，无法确定固件合并了几帧。

排查轮内停顿时，在板端同时设置 `WIFI_PAIR_ECHO=1` 和 `WIFI_PAIR_TRACE=wlan0`。若只开启采样或指定其他接口，`station_stress.sh` 会在连接前输出 `PAIR_CONFIG_INVALID` 并返回 2。程序每发送 100 个请求打印一次 `PAIR_PROGRESS`，随后从 `/sys/kernel/debug/net_queue` 读取对应接口的队列行，标为 `PAIR_QUEUE`。字段顺序见[内核调试视图](../../kernels/starry/src/pseudofs/debug.rs)。读不到队列时打印 `unavailable`，仍继续回显。进度中的应答数包含截至采样时收到的唯一应答，最后一秒还可能收到迟到的应答，应以 `PAIR_ECHO` 为准。默认关闭采样，避免串口打印改变发送间隔。

接收结束后，`PAIR_LOSS` 中的 `both` 表示两个应答都缺失的请求对数，`one` 表示仅缺失一个的请求对数，缺失总数为 `2 × both + one`。请求对按应用发送顺序划分，不能据此判定固件是否合并了这两个请求。

启用采样后，[成对回显程序](station_pairs.c) 在同一行用 `missing` 记录最终缺失的序号。125 个十六进制字符从左到右、每个字符从高位到低位依次对应序号 0 至 499，位值 1 表示未收到有效应答。[日志检查器](check_station_pairs.py) 核对位图、缺失对数和各次采样的应答数。整场旧日志可以省略位图，只有部分轮次有位图时检查失败。

有位图时，`PAIR_BURSTS` 汇总连续缺失的区段数 `runs` 和最长区段的请求数 `longest`。有缺失时还列出首次出现最长区段的轮次 `round`（从 1 开始）和起始序号 `first_seq`（从 0 开始）。相邻轮次分开统计。连续缺失只能定位应用层应答缺口，无法区分请求和回包在哪一端丢失。

连续测量时，在上述板端命令中增加 `WIFI_PAIR_ROUNDS=120`。每轮重新调用 `station_pairs`，最多运行 120 轮，共 60000 个请求，约需 27 分钟，板测超时应预留启动和重连时间。默认运行一轮。板端需提供 `timeout`，每轮限时 45 秒。工具超时或报告运行错误时，脚本打印 `PAIR_ABORT` 和退出状态，立即停止负载并尝试断开。脚本保留 `timeout` 返回的 124 或 143，普通丢包超标返回 1，若断开或清理失败则优先返回 125。单靠 143 无法区分外部终止和超时，需要结合持续时间和故障注入记录判断。该保护依赖系统仍能调度进程和传递信号。每轮结束后核对无线接口地址、网关和 BSSID。链路变化立即停止，单轮丢包超限或出现重复应答会保留失败状态并继续后续轮次。检查 `PAIR_SUMMARY` 中的总轮数和失败轮数。

在宿主机上用 [check_station_pairs.py](check_station_pairs.py) 读取单次板测的串口日志。第一个参数按实际镜像选择 `single` 或 `aggregate`，第二个参数是预期轮数。以下命令检查开启发送聚合的长测。

```sh
python3 check_station_pairs.py aggregate 120 board.log --min-mcs7 1
```

板端设置了 `WIFI_PAIR_TRACE=wlan0` 时，宿主命令加上 `--require-trace`，要求每轮在发送 100、200、300、400 和 500 个请求后都读到对应的 `wlan0` 队列。检查器按设备发现序号和轮询组区分同一次采样中的多行记录。缺少采样、队列行重复、接口不符或队列不可读都会导致检查失败。

只要日志含有采样，检查器就逐轮核对应答数单调不减、未超过已发请求数，并验证 `2 × both + one` 等于最终缺失数。`PAIR_TRACE` 汇总所有轮次的缺失对数和单侧缺失对数。`late` 统计最后一次采样后补收的唯一应答，`unavailable` 统计队列不可读的采样次数。省略 `--require-trace` 时允许显式标为 `unavailable` 的记录和整场未启用采样的日志。出现 `PAIR_ABORT` 时整场检查失败。

检查器逐轮核对唯一应答、重复应答和无效应答，在首次断开时检查 WMM、独立队列、块确认窗口、HT20 协商和聚合完成计数。重连后的计数不能替代首次断开的计数。输出中的聚合统计覆盖首次连接期间的全部流量，含预热，无法证明每一对请求都合并发送。仍需单独核对板测退出状态、重连结果和其他负载。

多轮日志必须有 `tx_ht20_clean`，并至少有一次已协商的 HT20 档位成功且没有重试迹象。示例中 `--min-mcs7 1` 额外要求至少一次这样的 MCS 7 回报。可按测试目标提高次数，热点未协商 MCS 7 时应省略该选项。旧版单轮日志缺少分档数据时显示 `ht20_clean=unavailable`，无法通过正数的 MCS 7 门槛。

#### 双向测速

网关短测只能反映 ICMP 连通性。需要传输层数据时，在自己控制且无线侧可达的内网主机上启动限时 [iperf3](https://software.es.net/iperf/obtaining.html) 服务。示例地址应换成该主机的内网 IPv4。只在隔离测试环境运行，确保 TCP 和 UDP 都允许该板访问同一端口。测试结束后停止服务。

```sh
timeout 180 iperf3 -s -B 192.168.0.20 -p 45183 --server-max-duration 10 --server-bitrate-limit 12M
```

板端需要 `awk`、`timeout`、`ip`、`iperf3`、`cat`、可读的 `/proc/net/dev` 和两个同目录脚本。两端工具用 [ESnet 3.22.2 发布版](https://software.es.net/iperf/news.html) 验证。以下命令在首次网关检查后启动测速，再断开并手动重连一次。已自行完成关联时，也可单独执行 `sh station_perf.sh 192.168.0.20 45183`，它不会改变连接或删除文件。

```sh
WIFI_MAX_UDP_LOSS_PCT=1 WIFI_IPERF_SERVER=192.168.0.20 WIFI_IPERF_PORT=45183 \
  sh station_stress.sh MyHomeWifi /secure/network.pmk 1 0
```

[station_perf.sh](station_perf.sh) 要求板端只有 wlan0 配有非回环 IPv4 地址，主路由表只有一条经 wlan0 的默认路由，且没有指向其他非回环设备的路由。初始检查失败会输出 `PERF_ROUTE_AMBIGUOUS`。每项测速绑定 wlan0 源地址，开始和结束时核对地址、前缀长度及默认网关，发现变化即报 `PERF_PATH_CHANGED`。两次检查之间发生又恢复的变化可能无法发现。`measure` 按板端上传、下载顺序依次测 TCP 和 UDP。每项默认 8 秒，控制连接超时 3 秒，单项超时上限为测试时长加 12 秒。TCP 默认目标速率为 8 Mbit/s，UDP 默认为 1 Mbit/s，UDP 负载 1200 字节。此设置用于比较固定负载下的交付情况，不能据此推断峰值吞吐量。

长测可设置 `WIFI_PERF_SECONDS`，接受 8 到 900 的十进制整数，单位为秒，四项分别计时。服务端的 `--server-max-duration` 需要容纳单项时长，外层 `timeout` 还需覆盖四项总时长及连接、启动和清理时间。比如每项运行 300 秒时，先把上面服务端的两个时间参数分别调整为 310 和 1350，再在已连接的板上运行以下命令。

```sh
WIFI_PERF_SECONDS=300 WIFI_MIN_RATE_PCT=80 WIFI_MAX_UDP_LOSS_PCT=1 \
  sh station_perf.sh 192.168.0.20 45183
```

`PERF_TIMING` 记录单项时长和报告间隔。间隔按单项时长除以 30 后向上取整，避免长测时在板端内存里累积大量文本。上述例子每 10 秒输出一段统计，脚本在每项结束后打印报告。速率和丢包门槛按整项汇总判定，短时波动需查阅分段记录。

板端能找到 `wifi_switch` 时，脚本还会在每项前后执行 `wifi_switch status`，向标准错误输出 `PERF_STATION`。初始状态必须为已连接，随后 BSSID、可用的频率或信道号发生变化会中止测试。发送速率和信号允许波动。默认情况下，缺少此工具时只核对地址和路由。

与重连测试一样，可通过 `WIFI_EXPECT_MHZ=5180` 要求测速时使用指定频点。该值须为四位十进制 MHz 数值，格式错误会输出 `PERF_INVALID_FREQ`。脚本只检查当前连接，不切换信道。缺少 `wifi_switch`、初始快照没有唯一频率或频率不符时，脚本在启动 iperf3 前输出 `PERF_FREQ_UNCONFIRMED` 并退出。后续快照变化仍报 `PERF_PATH_CHANGED`。

`WIFI_TCP_KBIT` 和 `WIFI_UDP_KBIT` 分别设置双向发送目标，单位为 kbit/s，接受 100 到 65000 的十进制整数。请按已授权的测试带宽选择负载，给服务端限速留出余量。以下示例适用于上面的 12 Mbit/s 限速。记录每轮的 `PERF_LOAD` 和 `PERF_OK`，再对比相同负载下的不同镜像。

```sh
WIFI_TCP_KBIT=8000 WIFI_UDP_KBIT=2000 WIFI_MIN_RATE_PCT=80 WIFI_MAX_UDP_LOSS_PCT=1 \
  sh station_perf.sh 192.168.0.20 45183
```

`WIFI_MIN_RATE_PCT` 接受 0 到 100 的整数，默认 0，仅沿用原有的正速率要求。上例要求 TCP 两个方向的接收速率分别至少达到 6400 kbit/s，UDP 分别至少达到 1600 kbit/s。比较依据为 iperf3 接收端汇总显示的速率，恰好达到门槛也通过。低于门槛输出 `PERF_BELOW_TARGET` 并返回 1。负载或比例参数无效时在发流前输出 `PERF_INVALID_LOAD` 并返回 2。

每项传输前后，[测速脚本](station_perf.sh) 从 `/proc/net/dev` 读取 wlan0 的收发字节数。缺少完整的唯一记录会报 `PERF_COUNTERS_UNAVAILABLE`。通过速率与丢包门槛后，`PERF_BYTES` 显示收发增量。上传检查发送字节，下载检查接收字节。UDP 按实收数据报数乘以 1200 字节计算下限。TCP 按接收速率和时长推算交付字节，考虑显示值舍入，取推算值的 99% 作为下限。任一计数回退或对应方向增量不足会报 `PERF_BYTES_MISMATCH`。接口统计包含协议头和同期其他流量，只能用于排除流量不足的样本，不能单独证明每个包的路径。

每项连接记录中的本地地址、对端地址和对端端口必须与参数一致。下载报告必须包含指向该对端的 `Reverse mode` 标记，上传报告不得包含该标记。发送端和接收端各需一条与连接记录流编号相同的汇总，从零开始计时，时长至少达到设定值减去 0.5 秒，且速率大于零。UDP 还需提供抖动和丢包计数，并且至少收到一包。若接收端最大序号超过发送总数，或报告不完整、协议或方向不匹配，脚本输出 `PERF_INVALID`。

`WIFI_MAX_UDP_LOSS_PCT` 接受 0 到 100 的整数，默认值为 100。设为 0 时要求零丢包。正数表示严格门槛，上传和下载分别判定，达到或超过门槛即报 `PERF_BELOW_TARGET`。上例要求低于 1%，恰好丢失 10/1000 包也会失败。iperf3 3.22.2 的接收端只统计截至最大已收序号的缺口。脚本以发送总数为分母，把这些缺口和未收到的尾包相加。例如发送端报告 `0/834`，接收端报告 `3/829`，脚本输出 `loss=8/834`，通过 1% 门槛。若接收端报告 `0/825`，仍有 9 包未确认交付，判为失败。测试结束时仍在途的包也可能计入差额，不能据此定位无线链路丢包。

在仓库根目录执行 `sh tools/sg2002-wifi/test_station_perf.sh` 可离线复测报告判定。脚本使用模拟地址与汇总，不连接网络。真实测速仍需板端和授权服务器分别运行 iperf3。

四项均输出 `PERF_OK` 后才打印 `PERF_COMPLETE`。若连接失败、统计不完整或超时，单独测速立即退出。由长测脚本调用时保留失败状态并继续后续稳定性检查。服务端不可达时，不能把无线网关应答或本机回环结果当成无线吞吐量。

#### 在 AArch64 StarryOS 上预检传输层

没有可用的无线测速服务时，可用 [QEMU 传输检查](test_station_perf_qemu.sh) 先验证板端 iperf3 程序、StarryOS 套接字和四个方向的结果判定。脚本在临时副本中把 `station_perf.sh` 的接口名改为 `eth0`，通过 QEMU 用户网络访问宿主回环地址。该路径不经过 AX210，不能用于报告无线吞吐量。

在仓库根目录运行以下命令。三个参数依次是未修改的 AArch64 BusyBox ext4 镜像、静态链接的 AArch64 iperf3 客户端和宿主 iperf3 可执行文件。两端均用 3.22.2 验证。需要 `debugfs`、GNU `timeout`、AArch64 QEMU 和空闲的宿主回环端口 45183。仅使用可信的本地文件。

```sh
sh tools/sg2002-wifi/test_station_perf_qemu.sh \
    /path/to/rootfs-aarch64-busybox.img /path/to/aarch64/iperf3 /path/to/host/iperf3
```

脚本先构建内核，再复制磁盘并逐个回读注入的文件。服务端仅监听 `127.0.0.1`，最长运行 180 秒。每个方向运行 8 秒，TCP 和 UDP 分别以 8000、1000 kbit/s 为目标，接收端最低速率为目标值的 80%，UDP 丢包率须低于 1%。通过需要四项各有一个 `PERF_OK`、一个 `PERF_COMPLETE`、一个 `PERF_GUEST_EXIT=0` 且 QEMU 正常退出。客体同步文件系统后关机，宿主在脚本退出时停止服务并删除临时副本。

可将前文编译的 AArch64 `station_pairs` 路径作为第四个参数，在同一轮 QEMU 启动中追加超时清理、回显和空闲检查。

```sh
sh tools/sg2002-wifi/test_station_perf_qemu.sh \
    /path/to/rootfs-aarch64-busybox.img /path/to/aarch64/iperf3 \
    /path/to/host/iperf3 /path/to/aarch64/station_pairs
```

[清理用例](test_station_cleanup.sh)模拟无线接口、路由和初始网关应答，保留 StarryOS 的进程、信号和 BusyBox 定时行为。首轮程序执行 90 秒睡眠，脚本应在 45 秒限时后报告 `PAIR_ABORT`，执行断开并返回失败。检查器要求脚本退出状态与 `PAIR_ABORT` 中的 124 或 143 一致，核对用时并确认睡眠进程已消失。随后真实的 `station_pairs` 向 QEMU 虚拟网关发送 500 个请求，要求全部返回且无重复或内容错误，并用 `WIFI_PAIR_TRACE=eth0` 核对五次进度输出及虚拟网卡队列记录。最后在虚拟网卡上运行两次 1 秒空闲采样，要求 `IDLE_QUIET verified=2` 和 `IDLE_EXIT=0`。这项验证无法证明无线硬件停顿时内核仍能调度或 AX210 能重新关联。

### SE3588 的并行接收检查

仅在独占板测时使用。启动参数加入 `ax210.mon0=1`，将[检查程序](monitor_check.c)按[板测说明](../../docs/design/se3588-ax210.md)编译为 `monitor_check` 并放入 PATH。要求 wlan0 尚未连接，mon0 处于关闭状态。

双接口测试需要支持 `SIOCGIWMODE` 的内核和新版 `wifi_switch`。脚本在首次连接前、每次取得地址后、监听压力测试后和主动断开后核对 `wlan0=Managed`、`mon0=Monitor`。查询失败或角色不符会输出 `WLAN_MODE_MISMATCH`。首次检查失败时不会发起连接或断开。断开后检查失败会报告 `CLEANUP_FAILED` 并以 125 退出。默认关闭双接口测试时不要求模式查询。

```sh
WIFI_MIN_REPLIES=1486 WIFI_MONITOR_CHECK=stress \
  sh station_stress.sh MyHomeWifi /secure/network.pmk 1 0
```

脚本先检查空闲状态，连接后在后台向无线网关发送 125 个大包，同时检查快慢两个读者、队列溢出统计和重复启停。板端需要 `mktemp` 和可写的临时目录。脚本只在临时文件里保存 ping 汇总。监测程序失败时脚本停止后台 ping、删除临时文件并请求断开连接。默认值 `off` 不使用 mon0。

即使长测组数为零，并发阶段也按 `WIFI_MIN_REPLIES` 相同的应答比例向上取整。默认至少需要 124/125 个应答。检查 `MONITOR_PING` 的实际应答数和门槛。若 ping 返回失败、汇总缺失、存在多行汇总、发送数不符、应答数越界或报告重复应答，该组失败。即使发满 125 个请求，收到 124 个唯一应答和 1 个重复应答也会失败。比如收到重复应答后提前结束，实际发出 124 个请求并收到 124 个非重复应答，脚本报告 `received=124 sent=124`，仍未完成 125 次发送。失败时打印 `MONITOR_PING_FAILED`，继续后续负载和重连，最终返回非零。

需要同时验证 PCAP 清空时，启动参数另加 `ax210.pcap=radiotap`，确认可以丢弃本轮记录后改用 `WIFI_MONITOR_CHECK=reset-and-stress`。此选项会在压力检查前暂停、清空并恢复记录。要求输出 `PCAP_RESET_OK`、两次 `MON_CHECK_OK` 和最后的 `DISCONNECT_VERIFIED`，并检查脚本退出码为零。
