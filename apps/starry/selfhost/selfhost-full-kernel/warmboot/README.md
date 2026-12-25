# 验证客机接管本轮自编译的 x86_64 内核

这个自选测试检查一次 StarryOS → StarryOS 热切换。普通发布测试检查 ELF 的路径、内容和权限。这里额外检查编译进内核的编号、启动参数、初始内存盘和 PID 1 的结果来自同一次运行，并确认期间 QEMU 没有复位。

需要已具备热启动能力的单核测试环境。当前 dev 不提供完整的 x86_64 发送端。用例只规定编译和移交两个适配器的接口，不自行解释 ELF、不选择入口协议、不实现设备停运。没有适配器时只能准备输入和复核既有记录。不要把它注册到默认 CI。

## 准备

在仓库根目录执行以下命令，使用新的运行目录。需要 x86_64-linux-musl-gcc、项目工具链和 Python 3。

```sh
case_dir=apps/starry/selfhost/selfhost-full-kernel/warmboot
run=$(mktemp -d)/run
python3 "$case_dir/run.py" prepare "$run"
```

宿主保留 `expected`。只把 `assets/` 的内容传给独占的临时客机。准备步骤从 `apps/starry/nested-qemu/init.c` 构建原版静态 PID 1，再用 `cargo xtask image pack-initramfs` 将其与本轮编号一起打包。每次都要重新准备。不可复用别轮的可写盘、变量盘或日志。

## 客机接口

客机已有可写的一次性源码副本、工具链、sh、sed、grep、cmp、strings、mktemp 和 sync。源码中不应存在顶层内核产物，允许带依赖缓存。客机 PID 1 完成准备后执行以下命令。路径均为客机内的绝对路径，禁止在宿主机执行。

```sh
exec /bin/sh /opt/guest.sh /tmp/src /opt/build /opt/transfer
```

- `build SOURCE_DIR` 在客机内编译已写入编号的源码，成功后保留 `target/x86_64-unknown-none/release/starryos`。正式全量环境应使用 selfhost 的目标配置。适配器应明确记录是否使用预编译依赖。
- `guest.sh` 调用已有的 `guest-selfbuild.sh --publish-only`，比较发布前后 ELF，并核对本轮编号。源码变更仅用于打印内核身份，不改变内核参数的语义。
- `transfer ELF INITRAMFS ID` 接替 PID 1，移交给指定内核，传递 `console=ttyS0 rdinit=/init -- ID`，其中 ID 替换为第三个参数。只允许在隔离的测试虚拟机中执行。移交成功后不再返回。

## 判定

启动器应从暂停状态开始采集完整 QMP 和串口，限定超时，等待同一 QEMU 进程结束后再调用以下命令。启动器负责回收自己的进程和临时盘，保留失败记录。

```sh
python3 "$case_dir/run.py" check "$run"
```

运行目录中要有 `serial.log`、逐行 JSON 格式的 `qmp.jsonl` 和 QEMU 进程退出码 `rc`。仅出现一次 RESUME、没有 RESET、由客机正常关机且 QEMU 正常退出，才继续核对串口。两次启动之间必须依次出现本轮编译、发布、移交标记。第二次启动必须由内核自身打印本轮编号，之后 PID 1 核对架构、启动参数和内存盘编号，检查子进程退出值 42 与文件读写和删除。只有检查器最终输出 `SELFHOST_WARM_PASS` 且退出 0 才算通过。

验证检查器时，可在独立运行中让适配器仅替换最后实际装载的 ELF，保留本轮命令行和内存盘。此时即使 PID 1 测试通过，旧内核打印的编号也必须导致检查失败。编号用于区分误用的旧产物，不提供签名或可信启动保证。
