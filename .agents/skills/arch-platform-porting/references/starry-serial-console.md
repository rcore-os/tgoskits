# Starry 发行版的串口与图形会话

在 Starry 上调试 Ubuntu 等 systemd 发行版时，分别确认内核控制台、串口登录服务、图形会话和应用入口。通过串口查询系统状态与执行控制命令，通过图形窗口取得真实窗口、目标网页和播放证据。

Ubuntu 26.04.1 Desktop 的光盘验证使用 8 GiB 内存、4 个虚拟 CPU、独立可写的 UEFI 变量副本和 virtio-scsi 光驱。AArch64 使用 AAVMF 和 `-machine virt,acpi=off,gic-version=3 -cpu cortex-a72`。RISC-V 使用 EDK2 和 `-machine virt,acpi=off -cpu rva23s64`，确认 axloader 已交接 kernel.elf。若 init 在 `vsetivli` 处触发非法指令，检查[光盘配置](../../../../scripts/images/kernels/riscv64.toml)是否启用标准 V 用户上下文、当前 hart 的 vlenb 是否为 16，以及陷阱返回前的 sstatus.VS。具体边界见[向量上下文设计](../../../../docs/design/starry-riscv-user-vector.md)。

若 GNOME Shell 以 `status=4/ILL` 退出，先解码串口记录的故障指令。对 `cbo.zero`，检查 `riscv-zicboz`、每个 hart 的 senvcfg.CBZE 及固件权限。向量指令测试无法覆盖该路径。

## 1. 串口入口

内核能输出日志、宿主能传入键盘和客户机存在登录服务是三个独立条件。先判断缺少哪一层，避免把宿主输入问题当作客户机串口故障。

### 1.1 控制台与登录服务

以 [SerialRegistry::discover](../../../../os/StarryOS/kernel/src/pseudofs/dev/tty/serial.rs) 的绑定记录确认 `/dev/console` 对应的真实 `ttyS<N>`；x86 Ubuntu 场景已验证绑定到 `ttyS0`，其他平台仍按实际选择。内核控制台输出不代表 getty 已启动。

从 [StarryOS Live 构建配置](../../../../scripts/images/recipes.toml) 确认启动方式。用 `cargo xtask images starry build --arch <架构> --rootfs busybox` 验证 UEFI 光盘。x86_64、aarch64、loongarch64 使用直接 EFI 入口。riscv64 需要 axloader 和同目录保留 `efi_pe_entry` 的 `kernel.elf`，不能直接把 RISC-V Image 当作 EFI 应用。使用对应架构的固件和独立变量盘，RISC-V virt 设置 `acpi=off`。先确认固件从光驱加载，RISC-V 还要检查 `elf_loaded`，再确认内存根加载、串口输入和命令结果。

AArch64 QEMU virt 的 PL011 在 StarryOS 中注册为 `ttyS0`。[Live 光盘](../../../../os/StarryOS/scripts/live_iso.py)使用 `console=ttyS0`。把 Linux 常见的 `ttyAMA0` 传给此组合时，UEFI 仍能输出，但 StarryOS 会报告 `/dev/console has no serial TTY binding`。用 BusyBox 光盘确认串口 Shell 可以读取输入并返回结果，再分别验证桌面登录服务和图形界面。

systemd v255 的 [getty-generator](https://github.com/systemd/systemd/blob/v255/src/getty-generator/getty-generator.c#L248) 从 `/sys/class/tty/console/active` 枚举活动串口。该文件缺失时，这条分支不能发现 `ttyS0`；其他配置仍可能提供 getty，应先查实际单元状态。节点是否存在，同时核对客户机与 Starry 的 [ClassDir](../../../../os/StarryOS/kernel/src/pseudofs/sysfs.rs)。

已有串口登录服务时沿用它。只有确认缺少登录入口、`/dev/console` 已绑定目标串口且镜像含原有 `console-getty.service` 时，才可在本次启动参数中追加 `systemd.wants=console-getty.service`。v255 的 [debug-generator](https://github.com/systemd/systemd/blob/v255/src/debug-generator/debug-generator.c#L49) 处理该参数，原 [console-getty.service](https://github.com/systemd/systemd/blob/v255/units/console-getty.service.in) 使用 `/dev/console`。随后从单元状态、日志和登录提示确认结果；这个方案不表示 `/sys/class/tty/console/active` 的缺口已经修复。

### 1.2 交互与日志

Cargo.lock 中的 Ostool 0.32.0 在 [AsyncTerminal::run_with_output_sender](https://github.com/drivercraft/ostool/blob/75c03a61066812391e42afc6f834e4034a9e029f/ostool/src/sterm/mod.rs#L232) 同时检查宿主 stdin、stdout 是否为 TTY。任一端不是 TTY 就不创建键盘输入源。因此外接 `tee` 或重定向 stdout 可以继续看到日志，却会使这个交互入口不读键盘。

需要同时交互和留存输出时，可用 util-linux [script](https://github.com/util-linux/util-linux/blob/v2.37.2/term-utils/script.c) 为已有启动命令分配伪终端。以下路径由调用方提供；完整保留原启动命令的设备和根盘策略。

```bash
script --quiet --flush --return \
  --command 'cargo xtask starry qemu --arch x86_64 --config "/path/to/build.toml" --qemu-config "/path/to/qemu.toml" --rootfs "/path/to/rootfs.img" --rootfs-write-policy discard' \
  "/path/to/serial-output.log"
```

`--return` 传递子命令退出状态，`--flush` 及时写出日志。示例使用默认输出日志，不启用 `--log-in` 或 `--log-io`；终端产生的正常回显仍属于输出。若无法提供终端，使用已有非交互检查入口，不把没有键盘响应解释为内核挂起。

## 2. 图形会话

串口登录与桌面属于不同会话。启动图形应用前，应从实际图形会话取得身份和环境，而不是把串口 shell 的环境改几个变量后视为已进入桌面。

### 2.1 会话身份与环境

串口的 `XDG_SESSION_TYPE=tty` 只描述该串口登录，不能推导桌面是否为 Wayland。先查询本次客户机的实际会话，选择目标用户仍存活的图形会话，再核实它的属性；`gui_session` 取查询所得标识。

```bash
loginctl list-sessions
loginctl show-session "$gui_session" \
  -p Name -p User -p Type -p Class -p State -p Seat -p Active -p Leader
```

确认 `Type=wayland` 后，从选定图形会话的进程环境取得实际 `XDG_RUNTIME_DIR`、`WAYLAND_DISPLAY`、`DBUS_SESSION_BUS_ADDRESS`，并核对对应目录、实际 Wayland socket 与用户 D-Bus 端点及其所属用户。从用户服务取得的环境也要与目标会话交叉核对。

不要假定会话 Leader 就是 compositor，也不要挑第一个 `wayland-*` socket；应用应以目标用户及该会话环境启动。

### 2.2 前台与状态查询

从官方 Ubuntu 原盘生成的 AArch64 和 RISC-V 64 Live 镜像通过 [live_configs](../../../../scripts/images/ubuntu/export_live.py) 设置 `console-getty.service` 的 `TTYPath=/dev/ttyS0`，让串口登录与图形前台分离。先核对实际串口名称和设备节点。按[串口登录验证](../../../../docs/docs/build/image.md#37-验证串口登录和-bash-初始化)检查两个会话，保持串口登录并操作图形窗口。手动激活后才恢复画面时，记录初始前台被抢占，不能据此判定自动保持前台通过。

增加 console-getty 后，串口登录可能取得 `seat0` 前台。图形会话仍存活但不再活动时，先查该 seat 和会话的实际 `Active` 状态；只对本次目标用户拥有的图形会话使用正常的 `loginctl activate "$gui_session"`，然后重新确认状态与窗口。不要固定会话标识，也不要用退出 getty、终止其他会话来替代正常激活。

服务状态、进程、日志、挂载和会话环境从串口检查；图形窗口用于确认实际应用画面。仅看到 compositor、存在 socket 或 `loginctl activate` 成功，都不能代替目标窗口已正常显示的证据。

## 3. 应用入口与验收

发行版启动器、实际程序和窗口内容分别提供不同证据。先确认执行了哪个程序，再判断应用行为。

### 3.1 浏览器入口

Ubuntu 的 `/usr/bin/firefox` 可能是 Snap 启动包装；若它依赖的 `/snap/bin/firefox` 不存在，应记录为当前镜像的入口或安装缺口。发行版入口与未修改的 portable Firefox 二进制是不同验证对象，应记录真实可执行文件路径、版本与来源。

入口缺失时先区分安装问题与已选程序的运行问题；补装发行版程序后单独记录入口和运行验证。验证程序兼容性时保持所选官方程序的原有运行设置，并记录实际启动方式和图形会话环境。

### 3.2 目标结果

浏览器欢迎页只证明窗口出现。验证指定网页时应确认目标地址与实际页面内容；验证视频时还需观察播放画面随进度推进及用户要求的其他结果。进程存活、网络查询成功或欢迎页截图，都不能写成目标网页访问或视频播放成功。
