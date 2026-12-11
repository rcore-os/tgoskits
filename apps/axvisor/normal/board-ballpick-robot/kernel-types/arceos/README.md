# AxVisor ArceOS 客户机功能检查

## 测试用途

在板卡上通过 AxVisor 启动单个 ArceOS 客户机，由测试者手工输入命令，
检查客户机能否启动、Shell 能否列出命令、查询版本并正常退出。

AxVisor 从板卡 eMMC 读取预置的 Shell 镜像并启动 VM1。测试者进入客户机串口执行检查并记录结果。

## 边界

- 使用 `cargo xtask axvisor board` 启动手工会话，不使用 `cargo xtask axvisor test` 执行本页检查。
- 客户机为 `guest_type = "virtualized"`，只提供 `help`、`uname`、`exit` 三条 Shell 命令。
- 本用例不进行 NPU、网络、文件读写或磁盘测试，不需要客户机根文件系统镜像。

## 运行前确认

先按仓库开发环境说明准备 Rust；PATH 中需要能找到
`aarch64-linux-musl-cc` 和 `aarch64-linux-musl-ar`。
本页工作站命令均从 TGOSKits 仓库根目录执行；所有板卡连接使用同一组板卡类型、服务地址和端口。

本用例使用板卡预置的 ArceOS Shell 镜像 `/guest/arceos/arceos-vm-shell.bin`。

### 配置说明

- `configs/arceos.toml`：VM1，1 个 vCPU、128 MiB 内存，`kernel_path` 指向板端 Shell BIN。
- `configs/build.toml`：构建 AxVisor 并打包 VM1 的配置。
- `configs/uboot-shell.toml`：由 AxVisor 挂载板卡 eMMC 的 `/dev/mmcblk0p2`，通过 `axvisor.vm_start=1` 启动 VM1，测试命令由测试者输入。

## 启动

在工作站交互终端、仓库根目录执行：

```bash
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/arceos/configs/build.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/arceos/configs/uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>
```

看到 `axvisor:/$` 后，确认 VM1（`arceos-vm-test`）处于 `running`，再接入客户机串口。

```text
vm list
vm console 1
```

看到 ArceOS 启动日志及 `arceos:/$` 提示符后，执行下面的检查。
如果 VM1 未启动，先查看 AxVisor 的启动日志，并核对板端镜像路径。

按键约定：**Ctrl+X** 后按 **h** 返回 AxVisor 控制台；**Ctrl+A** 后按 **x** 结束 ostool
串口会话。返回 AxVisor 控制台后若需重新进入本客户机，执行 `vm console 1`。

## 场景 1：Shell 功能检查

在客户机的 `arceos:/$` 提示符后逐条执行。每项按实际输出独立记录结果。

### 功能项 1：列出支持的命令

输入：

```text
help
```

预期输出：

```text
Available commands:
  help
  uname
  exit
arceos:/$
```

通过条件：列出 `help`、`uname`、`exit`，并再次出现 `arceos:/$` 提示符。

### 功能项 2：查询版本

输入：

```text
uname
```

预期输出示例：

```text
ArceOS 0.1.0 aarch64
arceos:/$
```

通过条件：输出包含 `ArceOS`、本次客户机应用的版本号及 `aarch64`，并再次出现 Shell 提示符。
版本号以 `guest/Cargo.toml` 为准；架构后可能附带平台名称。

### 判定

命令列表和版本查询均满足各自的通过条件后，继续检查退出行为。命令无输出、返回未知命令或 Shell 无法继续响应时，
记录对应项失败及实际输出。

## 结束

在客户机中输入：

```text
exit
```

预期输出 `Bye~`，随后自动返回 AxVisor。看到 `axvisor:/$` 后，查看客户机是否已停止。若仍在客户机串口，按 Ctrl+X、h 返回。

```text
vm list
```

若客户机仍在运行，记录退出检查未通过，再执行以下命令清理客户机：

```text
vm stop 1
vm list
```

确认本次客户机的状态为 `stopped` 后，可删除它：

```text
vm delete 1
```

最后按 **Ctrl+A**，再按 **x** 退出串口，等待工作站命令结束并释放板卡。
记录退出检查的结果：是否看到 `Bye~`，以及不执行 `vm stop` 时客户机是否自行停止。

## 判定边界

分别记录客户机启动、`help`、`uname` 和 `exit` 的结果。本页通过表明这个精简 ArceOS
客户机能够启动并完成上述交互，不涵盖其他 ArceOS 应用、网络、存储或性能验收。

工作站命令正常退出只表示会话结束，不能代替这些手工检查结果。
