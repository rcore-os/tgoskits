---
sidebar_position: 10
sidebar_label: "OpenCode CLI 实验"
---

# OpenCode CLI 在 StarryOS 中如何读文件并回答问题

这次实验没有在聊天中传递 API key。启动验收脚本的 Windows PowerShell 进程已经能读取 `DASHSCOPE_API_KEY`，脚本按约定使用了它。OpenCode 在 StarryOS 里运行，百炼的 `qwen-plus` 在云端回答，两者通过 Docker 容器里的转发服务通信。2026-12-01 的正式验收先跑 Alpine Linux，再跑 StarryOS x86_64 QEMU/KVM，两个系统各通过三项。

## 1. 密钥从哪里来

`apps/starry/opencode/run.ps1` 决定凭据来源，`provider.py` 决定本轮使用真实模型还是模拟服务。理解这两个步骤，就能分清“本机配过密钥”和“本轮确实请求了云端”各自需要什么证据。

### 1.1 查看 Windows 进程能读到什么

脚本在运行在线场景时，先读当前进程的 `$env:DASHSCOPE_API_KEY`。值为空时，才查找 `%LOCALAPPDATA%\tgoskits\opencode\provider.env` 中的 `DASHSCOPE_API_KEY=` 配置。本次实验走了环境变量这一路，另行创建的文件是空模板。历史日志只记录模型端的探测结果，无法据此判断是谁、何时或通过哪个程序设置了变量。

可以在自己的 PowerShell 窗口运行这段命令。输出只含作用域和布尔值。`Process` 回答“当前窗口能否读到”，`User` 和 `Machine` 分别检查当前用户和整台机器的持久环境变量。它们反映检查当下的状态。

```powershell
foreach ($scope in 'Process', 'User', 'Machine') {
    $present = -not [string]::IsNullOrWhiteSpace(
        [Environment]::GetEnvironmentVariable('DASHSCOPE_API_KEY', $scope))
    [pscustomobject]@{ Scope = $scope; Present = $present }
}
```

如果希望自行注入密钥，在本分支根目录执行以下命令，在记事本中填写等号右侧并保存。模板位于仓库之外。若要使用模板里的值，请在 `Process` 显示 `False` 的窗口运行验收，避免已有环境变量优先被选中。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\apps\starry\opencode\run.ps1 -InitCredentials
notepad (Join-Path $env:LOCALAPPDATA 'tgoskits\opencode\provider.env')
```

### 1.2 密钥如何用于真实请求

PowerShell 通过 `docker exec -i` 的标准输入把密钥交给工具链容器，在 `umask 077` 下暂存到内存文件 `/dev/shm/opencode-key`。`provider.py` 启动时读取并删除该文件。此后只有转发进程需要持有密钥。guest 的 OpenCode 配置使用占位值 `local-placeholder`，转发服务向百炼发起 HTTPS 请求时自行构造 `Authorization: Bearer …` 请求头。

服务启动时先让 `qwen-plus` 回答一次 `Reply OK`。收到 HTTP 200 后，它将模式设为 `dashscope`。本轮 `provider.log` 中有一条 `credential probe HTTP 200`、一条 `backend=dashscope`，随后还有 14 条 `provider http 200`。前者证明启动探测成功，后者记录四个在线场景运行期间的上游请求。一次任务可能因工具调用等原因发出多次请求。

缺少可用密钥、启动探测失败或显式传入 `-Mock` 时，日志会写 `backend=mock`。模拟服务会请求 OpenCode 调用 `read`，从返回的工具结果提取随机串，再生成答复。此时 CLI、guest 文件系统和终端都实际运行，模型推理由本地规则代替。正式验收的四个在线场景均记录为 `dashscope`。另一次 Alpine 交互复跑验证了 `mock` 路径。

## 2. 只有文件名，模型如何得到文件内容

实验先把同一份 OpenCode 程序放进两个环境，再让 guest 自己出题。Windows 和转发程序都不需要预先知道答案。

### 2.1 给两个系统安装同一份程序

`prebuild.sh` 下载固定版本 v1.19.6 的 `opencode-linux-x64-baseline-musl.tar.gz`，校验发布包 SHA-256，再提取可执行文件。选择 musl 版是为了匹配 Alpine 用户态，baseline 版也能用于缺少 AVX2 的 x86_64 CPU。Alpine 容器将该程序挂载到 `/usr/local/bin/opencode`。StarryOS 的应用构建步骤从同一发布包将程序装入 guest 的相同路径。

`starry.sh` 通过 `cargo xtask starry app qemu -t opencode --arch x86_64` 启动 guest。每个场景开始时，`guest.sh` 都在当前系统里校验实际执行的文件。两侧六份日志均记录了同一 ELF 摘要 `062ec6f3c045d34cb906e114d431b068042702609078ce3de10fc2cb4dfcb12c`。离线指应用验收阶段，首次准备发布包、系统镜像和工具仍需要联网。

### 2.2 跟踪一次非交互读文件

在 StarryOS 中，`guest.sh` 从 `/dev/urandom` 读取 16 字节，转成 32 个十六进制字符，写入新临时目录的 `challenge.txt`。该目录的 `AGENTS.md` 只说明“收到文件名就调用 read 并回复内容”。实际命令是 `opencode run --format json challenge.txt`，所以本轮用户消息只有文件名。下面是在线请求中数据经过的位置。

```mermaid
sequenceDiagram
    participant G as StarryOS 内的 OpenCode
    participant F as guest 文件系统
    participant R as Docker 容器内的转发服务
    participant M as 百炼 qwen-plus
    G->>R: 用户消息 challenge.txt 和工具定义
    R->>M: 通过 HTTPS 发送请求并附带密钥
    M-->>R: 请求调用 read
    R-->>G: 返回工具调用
    G->>F: 读取 challenge.txt
    F-->>G: 本轮生成的随机串
    G->>R: 提交工具执行结果
    R->>M: 转发包含文件内容的消息
    M-->>R: 返回最终回答
    R-->>G: 在 guest 显示答案
```

转发服务监听容器内的 `127.0.0.1:18096`。在线的 Alpine 容器共享它的网络命名空间，直接访问回环地址。StarryOS 通过 QEMU 用户模式网络的宿主别名 `10.0.2.2:18096` 访问同一服务。真实模式下，转发目标是 `dashscope.aliyuncs.com/compatible-mode/v1/chat/completions`。因此，真实密钥始终由容器侧添加，而读出的测试文件内容确实会随工具结果发送给百炼。

## 3. 如何复核三项验收

正式运行对应实现提交 `1e2610c63`，本机日志目录为 `target/opencode/runs/bbb9a3298b/`。外层脚本同时检查进程退出码和 guest 输出的场景通过标记，再把结论写入 `results.tsv`。

### 3.1 对照 StarryOS 串口记录

每个场景有独立的串口日志。离线看两个命令能否退出，非交互看工具调用及答案，交互还要证明退出后原 shell 能继续执行命令。

| 场景与日志 | 实际操作 | 本轮结果 |
| --- | --- | --- |
| 离线 · `starry-offline.log` | QEMU 使用 `restrict=on` 限制外网。依次执行 `opencode --version` 和 `opencode --help`。Alpine 对照组使用 `--network none`。 | 输出 `1.19.6`，帮助含 `opencode run`，日志记录 `offline version_rc=0 help_rc=0`。 |
| 非交互 · `starry-run.log` | 用 `jq` 检查 JSON 事件中 `read` 已完成、工具输出含随机串、最终答复中唯一的 32 位十六进制串与文件相同，且没有错误事件。 | `prompt=challenge.txt`，读回 `93730f57ff2bedd944d0e4427acbc5b9`，`run_rc=0`。 |
| 交互 · `starry-tui.log` | 在 guest 的 tmux 终端从 `/bin/sh -i` 启动 `opencode`。脚本输入读文件任务，收到回答后追问连字符后的四位，再输入 `/exit`。 | 第一轮读回 `2d80dca399167c29a805a02f29c0-f1e3`，第二轮单独回答 `f1e3`。退出记录为 `TUI_EXIT=0`，原 shell 计算 `6*7` 并输出 `SHELL_RESULT=42`。 |

交互输入由 `tmux send-keys` 自动完成。脚本等待文字显示在界面后才发送回车，再捕获终端画面核对答案。换一轮实验，随机串会变化，判据仍然是本轮文件、回答和退出状态三者对应。

### 3.2 在 Windows 复跑或只核对历史日志

在本分支工作树根目录、Docker Desktop 的 Linux 容器模式下，执行第一条命令会重新运行六项验收。若只想练习 StarryOS 读文件且不调用云端，单独执行第二条。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\apps\starry\opencode\run.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\apps\starry\opencode\run.ps1 -Platform starry -Scenario run -Mock
```

只复盘原实验时，在保有日志的工作树运行下面的只读命令即可。第一行指定本轮目录，新一轮请改成脚本打印的路径。`results.tsv` 给出六项状态，`provider.log` 给出后端，串口日志给出 guest 的实际输出。

```powershell
$run = '.\target\opencode\runs\bbb9a3298b'
Get-Content "$run\results.tsv"
Get-Content "$run\provider.log" | Group-Object | Select-Object Count, Name
Select-String -Path "$run\starry-*.log" -Pattern '^offline version_rc=', '^prompt=', '^read tool completed', '^\s*f1e3\s*$', '^TUI_EXIT=', '^SHELL_RESULT=', '^OPENCODE_\w+_PASS'
```

历史目录里的 `credential-scan.txt` 还记录了当时对已准备好的 StarryOS 镜像和运行日志检查密钥的结果。常规复跑的输出为场景日志、模型服务日志（在线场景）和 `results.tsv`。
