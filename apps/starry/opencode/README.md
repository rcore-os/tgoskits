# 在 StarryOS x86_64 运行 OpenCode CLI

本例先在 Alpine Linux 容器运行 OpenCode，再在 StarryOS x86_64 QEMU 中运行同一 ELF。固定 [v1.19.6](https://github.com/anomalyco/opencode/releases/tag/v1.19.6) 的 `opencode-linux-x64-baseline-musl.tar.gz`。musl 对应 Alpine 用户态，baseline 可用于没有 AVX2 的 x86_64 CPU。两个系统各自校验可执行文件 SHA-256。

## 1. Windows 复现

从本分支提交所在的工作树根目录运行以下 PowerShell 命令。Docker Desktop 需处于 Linux 容器模式。首次准备会下载发布包、Alpine 软件包、内核构建依赖与 rootfs，内核使用仓库锁定的 Rust 工具链编译。串口启动、文件摘要校验和 TUI 初始化在软件模拟下均需要时间。

### 1.1 完整验收与单项复跑

默认按 Alpine、StarryOS 顺序执行三项检查。每轮日志写入 `target/opencode/runs/<id>/`，终端会打印绝对路径。各项使用新建的 guest 临时工作目录。

Windows 入口先用 QEMU 创建一台暂停的虚拟机来探测 KVM。探测成功后，仅将 `/dev/kvm` 映射给运行 QEMU 的容器；其他环境使用软件模拟。每次 StarryOS 启动的日志都包含实际的 QEMU 参数。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\apps\starry\opencode\run.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\apps\starry\opencode\run.ps1 -Platform starry -Scenario tui
```

`-Platform` 可取 `all`、`alpine`、`starry`；`-Scenario` 可取 `all`、`offline`、`run`、`tui`。StarryOS 使用 `git archive HEAD` 的源码快照，以保留 Linux 符号链接。运行前请切到含本例的提交。定向 QEMU 入口为 `cargo xtask starry app qemu -t opencode --arch x86_64`，默认执行断网检查。在线运行由 Windows 入口准备本地模型端点。

### 1.2 本地凭据与模拟服务

程序优先从 Windows 会话读取 `DASHSCOPE_API_KEY`，其次读取 `%LOCALAPPDATA%\tgoskits\opencode\provider.env`。以下命令创建空模板并显示路径，已存在的文件会保留。可用文本编辑器在本机填入密钥。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\apps\starry\opencode\run.ps1 -InitCredentials
powershell -NoProfile -ExecutionPolicy Bypass -File .\apps\starry\opencode\run.ps1 -Mock
```

宿主侧转发进程通过标准输入和容器的内存文件系统接收密钥，仅读取一次，向百炼北京区域的 HTTPS 端点调用 `qwen-plus`。guest 取得本地端点和占位值。真实凭据探测失败或显式指定 `-Mock` 时，模拟服务发出读文件工具调用，并根据 guest 返回的工具结果构造回答。模型推理属于模拟范围，CLI、文件访问、TUI 和 shell 都由对应环境实际运行。

## 2. 判定与日志

`results.tsv` 记录源码提交、平台、场景、模型后端、状态、退出码及日志文件名。每个场景有独立的 `<平台>-<场景>.log`。模型探测和请求状态见 `provider.log`。

| 场景 | 通过依据 |
| --- | --- |
| 离线 | 断开外网，`--version` 精确输出 `1.19.6`，`--help` 包含 `opencode run`，两个退出码均为 0。 |
| 非交互 | 在 guest 里生成随机值并写入 `challenge.txt`。用户消息只有文件名。JSON 事件须包含成功的 `read`，最终助手消息里唯一的 32 位十六进制串须等于文件内容。 |
| 交互 | 在 guest 内的 tmux 伪终端从 shell 打开 `opencode`，输入任务，再追问上一条回答的末四位。终端捕获须出现两轮答案。输入 `/exit` 后由原 shell 计算并输出 `SHELL_RESULT=42`。 |

`OPENCODE_<场景>_PASS` 在所有断言满足后输出。某项失败时，先查看该项日志和 `provider.log`，再以相同平台和场景复跑。

2026-12-01 在 Windows Docker Desktop 上复跑了六项检查。Alpine Linux 和启用 KVM 的 StarryOS x86_64 QEMU 各通过三项，在线请求均由百炼 `qwen-plus` 回答。凭据来源、guest 文件读取过程、本轮实际回答和串口日志位置见[实验讲解与验收记录](../../../docs/docs/build/starry/opencode.md)。
