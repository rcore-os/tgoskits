# 验证客机接管本轮自编译的 x86_64 内核

这个自选测试检查一次 StarryOS → StarryOS 热切换。普通发布测试检查 ELF 的路径、内容和权限。这里额外检查编译进内核的编号、启动参数、初始内存盘和 PID 1 的结果来自同一次运行，并确认期间 QEMU 没有复位。

实验范围为单核 x86_64 Q35、EFI/ACPI 2、4 级页表和可停运的 NVMe。只在隔离的 QEMU 临时盘启用 `starry-kernel/x86-warm-boot`。普通构建不启用此功能。测试不自行解释 ELF 或实现设备停运，默认 CI 不运行此应用。

## 启动契约

1. 发送端在初始用户及 PID 命名空间中检查 CAP_SYS_BOOT，按文件偏移读取内核和内存盘。在旧镜像仍可用时，用 `probe_x86_acpi` 和 `Probe::prepare` 验证声明、装载跨度及重定位。只在全部准备成功后替换系统级候选槽，失败或卸载在锁外释放候选。
2. 调用者负责同步。进入不可逆阶段前要确认只剩初始任务、块设备可停运且目标有效。运行时复用终态停运顺序。停运后失败不能恢复原来的任务。禁止在宿主机上运行客机脚本。
3. 低 2 GiB 内的独占连续内存容纳过渡表、记录、栈及目标。早期分配只用这块区域内的空闲页。发送端把其余可交接的 RAM 和临时过渡区标记为待回收。接收端切换到自己的栈、页表、异常向量及 CPU 本地区域后，调用 `complete_boot_takeover()` 归还这些页。固件、MMIO、当前内核和仍在使用的内存盘继续保留。实验声明尚未分配正式 ABI 编号。
4. 当前只覆盖受信任的本地测试输入，不覆盖多核、通用 PCI 设备、崩溃转储、签名策略或生产 Linux 的完整系统调用语义。不同于 Linux，装载含有超出实验范围的标志可能返回 EOPNOTSUPP，传入的命令行限制为可打印 ASCII。生产启用前仍需审查内存所有权、用户任务准入和终态停运。

## 准备

在仓库根目录执行以下命令，使用新的运行目录。需要 x86_64-linux-musl-gcc、项目工具链和 Python 3。

```sh
case_dir=apps/starry/selfhost/selfhost-full-kernel/warmboot
run=$(mktemp -d)/run
python3 "$case_dir/run.py" prepare "$run"
```

宿主保留 `expected`。将 `assets/` 的内容传给独占临时客机的 `/opt/`，保留 `transfer` 可执行权限。在部署前验证发布脚本提供 `--publish-only`。准备步骤从 `apps/starry/nested-qemu/init.c` 构建原版静态 PID 1，再用 `cargo xtask image pack-initramfs` 将其与本轮编号一起打包。每次都要重新准备。不可复用别轮的可写盘、变量盘或日志。

## 客机接口

客机已有可写的一次性源码副本、工具链、sh、sed、grep、cmp、strings、objcopy、mktemp 和 sync。源码中不应存在顶层内核产物，允许带依赖缓存。客机 PID 1 完成准备后执行以下命令。路径均为客机内的绝对路径，禁止在宿主机执行。

```sh
exec /bin/sh /opt/guest.sh /tmp/src /opt/build /opt/transfer
```

- `build SOURCE_DIR` 在客机内编译已写入编号的源码，成功后保留 `target/x86_64-unknown-none/release/starryos`。正式全量环境应使用 selfhost 的目标配置。适配器应明确记录是否使用预编译依赖。
- `guest.sh` 调用已有的 `guest-selfbuild.sh --publish-only`，比较发布前后 ELF，并核对本轮编号。使用 `objcopy --strip-debug` 减少装载占用并保留入口声明和重定位符号。源码变更仅用于打印内核身份，不改变内核参数的语义。
- `transfer ELF INITRAMFS ID` 接替 PID 1，移交给指定内核，传递 `console=ttyS0 rdinit=/init -- ID`，其中 ID 替换为第三个参数。`prepare` 会把 `transfer.c` 编译为此程序。它验证无目标、未知标志、错误文件、卸载、替换失败保留原目标、保留文件偏移和存在其他任务时拒绝移交。最后关闭文件、同步并在同一客机请求切换。成功后不再返回。

## 内存交接的额外验证

单次启动成功不能证明内存已回收。连续交接时，在同一个 QEMU 进程内让 A 启动 B，再由 B 启动 C。各阶段的 PID 1 读取 `sysinfo`，记录 `totalram`、`freeram` 和 `mem_unit`。使用相同镜像与设备配置，比较 B、C 的总量。B 还持有下一份镜像和内存盘，因此空闲量可以不同。每一阶段还应实际分配、逐页写入和回读超过 256 MiB 的内存。

核对两次 `boot_memory_takeover` 的字节数和每段 `boot_memory_reclaimed`。回收范围须包含前一镜像和已退出的过渡页，不能与本轮 `boot_memory_retained` 重叠。固件表始终保持保留状态。该检查与下方单次自编译检查分开执行。

## 判定

启动器应从暂停状态开始采集完整 QMP 和串口，限定超时，等待同一 QEMU 进程结束后再调用以下命令。启动器负责回收自己的进程和临时盘，保留失败记录。

```sh
python3 "$case_dir/run.py" check "$run"
```

运行目录中要有 `serial.log`、逐行 JSON 格式的 `qmp.jsonl` 和 QEMU 进程退出码 `rc`。仅出现一次 RESUME、没有 RESET、由客机正常关机且 QEMU 正常退出，才继续核对串口。两次启动之间必须依次出现本轮编译、发布、移交标记。第二次启动必须由内核自身打印本轮编号，之后 PID 1 核对架构、启动参数和内存盘编号，检查子进程退出值 42 与文件读写和删除。只有检查器最终输出 `SELFHOST_WARM_PASS` 且退出 0 才算通过。

验证检查器时，可在独立运行中让适配器仅替换最后实际装载的 ELF，保留本轮命令行和内存盘。此时即使 PID 1 测试通过，旧内核打印的编号也必须导致检查失败。编号用于区分误用的旧产物，不提供签名或可信启动保证。
