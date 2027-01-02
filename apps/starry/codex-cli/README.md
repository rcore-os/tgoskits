# Starry Codex CLI Example

这个目录提供 Starry x86_64 QEMU 中运行 Codex CLI 的 app。默认配置执行离线 smoke，供 nightly 使用；在线模型请求和模拟 API 功能回归使用各自的显式入口，真实 API 请求不放入 nightly。

## 准备 Codex Rootfs

先在 host 侧准备本地 rootfs。脚本会按固定版本下载 `@openai/codex@0.115.0-linux-x64`，提取 `codex` 和 `rg` 到 `target/codex/assets/`，然后把它们注入到本地 rootfs 镜像中。`cargo xtask starry app qemu` 的 `prebuild.sh` 会复用通过哈希校验的资产。缓存校验失败时，它会重新下载固定版本，并在替换缓存前检查两个解包产物的哈希。

离线 help 示例不需要认证：

```bash
apps/starry/codex-cli/prepare_codex_rootfs.sh
```

文末的在线仓库 Demo 需要把 host 侧的 Codex 登录文件注入 guest。MiMo 入口不需要这一步。常见准备方式如下，代理地址请替换成当前 host 可被 QEMU guest 访问的地址；QEMU user network 下通常可以用 `10.0.2.2` 指向 host。

```bash
apps/starry/codex-cli/prepare_codex_rootfs.sh \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-alpine.img \
  --auth-json target/auth.json \
  --proxy http://10.0.2.2:7890
```

`target/auth.json`、`target/codex/assets/`、`target/axbuild/rootfs/rootfs-x86_64-codex*.img` 都是本地资产，不提交到仓库。

## 在 Starry 里使用 MiMo

以下命令都从仓库根目录运行。检查转发和终端逻辑时可以先跑离线回归。`exec`、`chat` 和真实模型对照测试需要手动启动，宿主需能访问小米 MiMo 服务，按提示输入 Token Plan 密钥后会消耗额度。

### MiMo 离线回归

在 Linux 宿主上使用 Python 3.11 或更高版本，允许进程监听本地回环地址。测试只用 Python 标准库，无需密钥、Codex 二进制文件或 QEMU。

```bash
python3 apps/starry/codex-cli/tests/test_mimo.py -v
```

通过时命令返回 0，末尾显示 `Ran 7 tests` 和 `OK`。其中 5 项用模拟响应检查转发、用量统计、断流、上游报错和限流后的恢复，另外 2 项检查终端正文与完成通知的到达顺序，以及 `qemu-x86_64-mimo.toml` 能否从串口样本中识别内核 panic 等早期故障并避免误判正常对话。

### 单次任务

在 x86_64 Linux 开发容器中运行。`mimo.py` 通过 `cargo xtask starry app qemu` 准备 Codex 和临时客机。请使用干净的 Alpine 镜像，不要复用注入过登录文件或个人数据的镜像。

```bash
python3 apps/starry/codex-cli/mimo.py exec '写一个 C 程序，用循环计算 1 到 12 的和。用 gcc 编译运行，把结果保存到 sum.txt，再读出文件，只回复结果。'
```

将引号内的内容换成自己的任务即可。任务以文件传入客机，Codex 从标准输入读取提示。宿主标准输出只打印最后的回答，启动信息和工具调用次数写到标准错误。上面的示例应返回 `78`。仅凭回答无法确认程序是否正确，下面的真实模型回归还会独立编译并检查生成的源码。

### 手动对话

使用和单次任务相同的环境，启动容器时保留交互终端（Docker 加 `-it`）。

```bash
python3 apps/starry/codex-cli/mimo.py chat
```

进入 Codex 界面后，先让它记住 `Birch`，再让它把上轮的词和 `721` 拼起来，预期回答为 `Birch721`。根据界面提示确认工具操作，输入 `/exit` 回车退出。终端尺寸取启动时的行列数。手动会话使用专用的 QEMU 配置，由临时镜像的登录脚本启动一次 Codex。这样串口可以接收键盘输入，自动回归仍保留自己的成功标记。

在输入框中按 `Ctrl+A` 可回到行首。例如，先输入 `86_64`，按 `Ctrl+A` 后输入 `x`，草稿应变成 `x86_64`。此配置将 QEMU 快捷键前缀改为 `Ctrl+]`。按下并松开后再按 `h` 查看帮助，按 `x` 会强制退出虚拟机，未保存的会话内容会丢失。正常结束对话请用 `/exit`。

两个入口默认用 `mimo-v2.6-pro`。在 `exec` 或 `chat` 前可加 `--model mimo-v2.6-flash` 或 `--model mimo-v2.6-pro-ultraspeed`，具体可用模型取决于套餐。Codex 0.115.0 通过本地模型目录选择函数形式的补丁工具。宿主只向固定的 MiMo HTTPS Responses 接口发送认证信息，客机访问本轮临时的回环转发服务。模型服务会收到提示、上下文和工具输出。

**使用范围** 这两个入口都会消耗额度。每次启动创建空的临时 Git 仓库，退出后关机，文件和会话不保留。客机内未启用 Codex 文件系统沙箱，单次任务自动执行命令，手动对话对不受信任的命令请求确认。仅在隔离环境中输入可信任务。单次任务最多运行 300 秒，手动会话的 QEMU 时限为一小时。本次只在 x86_64 上验证了默认的 `mimo-v2.6-pro`，终端动态缩放尚未验证。

认证失败可检查套餐密钥。上游限流时，转发服务向 Codex 返回 HTTP 429。手动对话中可先检查额度，稍后在同一会话里重新提问。新请求的响应完整结束后，之前的限流不会再导致退出失败。连接超时或响应不完整时请检查宿主网络，这些错误仍会导致本次运行失败。自动回归仍要求所有模型请求成功。

### 真实模型对照测试

手动运行 `tests/live.py`，它会在所选平台上调用同一个 `tests/live.sh`。每个平台最多发出 24 次模型请求。两个场景按顺序执行，前一个失败就停止。

- 让 Codex 读取随机参数、写出 `hello.c`，用 GCC 编译运行并保存输出。脚本检查结果文件，换一个参数再运行，最后从源码独立编译并核对输出。
- 第一轮请模型记住随机值，第二轮只要求它把上轮的值写进 `answer.txt`。宿主用伪终端发送按键，分别检查每轮的屏幕回复和完整的 OSC 9 完成通知。退出后脚本按字节比较文件。Starry 还要经过与手动对话相同的 QEMU 串口输入路径。

宿主需要 Python 3.11 或更高版本和 util-linux 的 `setsid`。执行任务的环境需要 Git、GCC 和 C 标准库头文件。两个场景均允许模型自动执行命令。

验证 Linux 基线时，先用 `apps/starry/codex-cli/prepare_codex_assets.sh` 准备并校验固定版本的 Codex 和 `rg`。在一次性、无特权的隔离容器中，将应用目录和 `target/codex/assets` 按仓库相对路径只读挂载，提供可写的 `/work/live`。不要挂载个人目录、凭据或 Docker 套接字。

```bash
python3 apps/starry/codex-cli/tests/live.py --platform linux --output-dir /work/live
```

验证 Starry 时，使用和单次任务相同的开发容器及干净的 Alpine 镜像。两个场景共用一次 QEMU 启动。

```bash
python3 apps/starry/codex-cli/tests/live.py --platform starry --output-dir target/codex/live
```

每次运行都打印 `OUTPUT_DIR`。通过时命令返回 0，该目录下的 `result.json` 中 `passed` 为 `true`，`completed` 等于 `requests`，`tool_calls` 中的 `task` 和 `chat` 均大于 0。两端的请求次数可以不同。失败时查看 `error` 字段和同目录的 `run.log`，日志保留了终端控制字符。

## 离线启动检查

离线配置只验证 Codex CLI、`rg`、`git` 和本地 workspace 命令能在 Starry guest 中运行，不会请求模型。

```bash
cargo xtask starry qemu \
  --arch x86_64 \
  --qemu-config apps/starry/codex-cli/qemu-x86_64.toml \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-alpine.img
```

期望输出包含：

```text
STARRY_CODEX_STAGE_G_CODEX_HELP_PASSED
```

## 功能回归

`tests/run.py` 启动一个本地模拟 Responses API，使用真实的 Codex 0.115.0 默认按顺序运行两个场景。每个场景独立创建 `HOME`、`CODEX_HOME`、临时 Git 仓库和空 hooks 目录。构建仍使用宿主工具链环境。应用从空环境启动，只传入本次测试所需的变量，不继承模型认证、在线配置、代理或 Git 配置注入。Git 忽略系统配置，使用临时全局配置文件，关闭提交签名。

- 非交互场景执行读取、搜索、`apply_patch`、脚本、Git 提交和本地 HTTP 请求。脚本先以无效参数运行，模拟服务核对 Codex 回传的标准错误和退出码 27，再提供正确参数继续执行。模拟服务核对六次工具结果，共收到七次模型请求，并验证 HTTP 资源确实被取回。脚本再检查文件内容、执行结果和 Git 历史。
- TUI 场景通过 `tests/tui.c` 在伪终端里检查两轮对话、上下文保留、Shell 写文件和 `/exit` 之后的终端属性。每轮都要收到普通 PTY 输出中的回复和匹配的完整 OSC 9 轮次完成通知，两者共用 45 秒，不重用前一轮的数据。通知可以跨多次读取，以 BEL 或 ST 结束。这里验证的是 PTY 输出及轮次完成通知，不覆盖完整的终端渲染。模拟服务收到三次模型请求，核对工具退出码和输出，测试脚本再读回文件。

第二轮在 120×40 的伪终端中粘贴一条 74 字符的草稿，暂不按回车。等最后一个长单词显示后，驱动用 `TIOCSWINSZ` 将终端缩到 72×24，并在伪终端的从端核对尺寸。驱动只看缩放后的新输出，确认长单词从 `turn` 的下一行第 3 列开始，才按回车。模拟服务再逐字核对提交的消息，防止画面已换行但提交时丢字。这些步骤与等待回复共用第二轮的 45 秒。

### Linux 基线

先使用前面的资产准备脚本取得固定版本的 `codex` 和同目录的 `rg`。Linux 和 Starry 共用预构建脚本的 SHA-256 校验值。运行时检查实际使用的 Codex 0.115.0 和 ripgrep 15.1.0，缺失或版本不符会报错。
宿主机用 Python 3 运行模拟服务和监督器，Linux 监督器需要 procfs 的 `/proc/thread-self/children`。两端都需要 `git`、`rg`、`timeout` 和 `curl` 或 `wget`。
Linux 使用系统 C 编译器，Starry 使用开发容器中的 `x86_64-linux-musl-gcc` 构建同一个终端驱动。

```bash
python3 apps/starry/codex-cli/tests/run.py \
  --platform linux \
  --codex target/codex/assets/codex \
  --output-dir target/codex/test-results/linux
```

单独验证模拟服务、终端驱动和 Linux 监督器时可运行以下命令，无需下载 Codex 或启动 QEMU。

```bash
python3 apps/starry/codex-cli/tests/test_driver.py -v
```

模拟服务自测检查能否拒绝混入其他会话标记的历史，以及退出码为 17 却在标准输出中打印成功字样的工具结果。

终端驱动自测中的受控程序使用真实伪终端，分别发送完整回复、只有通知、只有文本和未结束的通知。它用光标查询应答控制分段读取，检查不同起始行的换行、跨缩放的光标查询和分段通知。如果长单词留在原行或覆盖原行开头，驱动必须拒绝提交。还会模拟异常退出、未恢复终端、驱动收到 TERM 和驱动被强制结束，检查不会误发下一条消息、遗留子进程或中断无关进程。

### Starry 对比

`prebuild.sh` 把测试脚本注入客机，并为使用 TUI 的场景编译终端驱动。`tests/run.py` 通过 `cargo xtask starry app qemu` 选择 `qemu-x86_64-regression.toml`。
默认回归包含两个场景，合成一批，只启动一次 QEMU。客机通过 `10.0.2.2` 访问宿主模拟服务，测试驱动和 QEMU 应在同一宿主环境中运行。

```bash
python3 apps/starry/codex-cli/tests/run.py \
  --platform starry \
  --output-dir target/codex/test-results/starry
```

两个场景都通过时，驱动输出 `CODEX_REGRESSION_SUITE_PASSED platform=...`。
任一场景失败会结束整批并返回非零。排查单个场景时，可以给上述命令加 `--noninteractive` 或 `--tui`。

每次运行在输出目录下创建独立子目录。默认回归的 `noninteractive/` 和 `tui/` 分别保留模型往返记录。
单项模式把往返记录直接放在本次运行的目录下。

- `requests.jsonl` 保存模型请求，包含 Codex 已回传的工具结果。
- `responses.jsonl` 按响应和工具调用 ID 记录模拟服务的写入起止、请求校验错误和 I/O 错误。`send_finished` 表示宿主写入 socket 完成，客机是否处理了响应要看 Codex 事件。
- `run.log` 保存各场景的开始和通过标记，以及 `CODEX_SCENARIO_FAILED` 里的场景名和退出状态。非交互场景实时输出 Codex JSON，可以用 `item.started`、`item.completed` 和 `exit_code` 查看命令执行情况。
- `result.json` 汇总整批退出状态和各场景的请求数、结果及错误。

### 中断与同会话恢复

给上述 Linux 或 Starry 命令加 `--interrupt`，可单独运行以下三组对照。每组在一个新的 Codex 会话里先记住临时仓库的初始提交 ID，再通过 `exec_command` 启动后台脚本写入 `1`。模拟服务确认工具返回了运行中的会话 ID，才发出 `WriterReady`。

| 分组 | 终端操作 | 恢复前的检查 |
| --- | --- | --- |
| `control` | 等待本轮完成，放行脚本 | 原脚本写完 `2`、`3` 并退出 |
| `interrupt` | 回复流尚未结束时按 Ctrl+C，收到中断提示后放行 | 原脚本仍能写完 `2`、`3` 并退出 |
| `stop` | 同样中断，原脚本写完 `2` 后保持等待，再发送 `/stop` | 发送前脚本存在，发送后 PID 消失，且没有自然完成标记 |

中断组暂停发送 SSE 的 `response.completed`，避免在空闲提示符上按 Ctrl+C。各组都在 `/exit` 和驱动清理之前检查写入进程。下一轮请求必须保留首轮用户消息，两个中断组还须包含 `<turn_aborted>`。模拟服务从请求历史取回提交 ID，安排工具写入 `answer`，仅在 `stop` 组追加 `3`。脚本逐字节核对答案以及 `numbers` 恰有三行 `1`、`2`、`3`。

通过时输出 `CODEX_INTERRUPT_SUITE_PASSED platform=...`。每组应有 5 次模拟模型请求，分别记录在 `control/`、`interrupt/` 和 `stop/`。该实验覆盖固定版本的终端中断和同会话工具恢复，未覆盖重启客户端后的历史加载或真实模型的决策。

### 退出后按 ID 恢复指定会话

在 Linux 或 Starry 的回归命令中添加 `--resume`，单独验证 `codex exec resume`。每批运行依次启动三个独立的 CLI 进程，共用本批私有的 `CODEX_HOME` 和临时仓库。每个进程都要正常结束后才继续。

1. 先后创建会话 A 和 B，分别发送带不同随机标记的消息。模拟服务只回复确认。记录各自的 `thread.started`，要求两个 ID 不同。
2. 在 B 成为最近会话后，第三个进程显式指定 A 的 ID，提示只有 `Continue the session.`。检查恢复的 ID 等于 A，并核对恢复请求的用户历史。A 的记忆消息必须恰好出现一次，历史中不能含有 B 的标记。
3. 模拟服务从恢复的历史中取出标记，通过 `exec_command` 写入 `resume-marker.txt`。只读取工具结果中 `Output:` 之前的退出状态，要求唯一的退出码为 0。脚本再逐字节核对新文件与 A 的原始标记。

`run.log` 中的 `CODEX_RESUME_IDS` 可用于比对三个 ID，`result.json` 中的 `scenarios.resume.history_check` 记录历史检查结果。成功时共收到 4 次模拟模型请求，运行器输出 `CODEX_RESUME_SUITE_PASSED platform=...`。此场景只验证正常退出后恢复已保存的对话并执行新命令，未覆盖异常退出、旧后台进程恢复或跨系统重启。

### 命令执行中强制退出后恢复

给 Linux 或 StarryOS x86_64 回归命令加 `--crash`。两组各用一个临时仓库和会话，文件 `numbers` 初始只有一行 `1`。写入脚本先等本轮会话日志中出现这次工具调用，再在追加 `2` 之前（`before`）或之后（`after`）创建检查点并等待。驱动看到检查点后向自己启动的 CLI 发送 SIGKILL，确认退出信号并回收子进程。恢复前先核对文件内容和未完成的轮次。

两组都按原 ID 启动新 CLI，发送相同的 `Continue.`。模拟服务要求历史中保留了原始请求、写入命令及工具结果 `aborted`。随后让 CLI 读取文件，根据读回内容决定是否补写。两组最终都必须逐字节得到 `1\n2\n`。

| 组别 | 恢复后首次读到的行 | 后续操作 | 模型请求总数 |
| --- | --- | --- | --- |
| `before` | 1 | 补写 2 并读回 | 4 |
| `after` | 1、2 | 直接结束 | 3 |

启动和等待检查点共用非交互命令的 120 秒时限。`CODEX_CRASH_WAITED_FOR_HISTORY` 表示第一次检查时还读不到调用记录。成功标记为 `CODEX_CRASH_SUITE_PASSED platform=...`。`result.json` 的 `observed_before_recovery` 记录了每组补写前的读取结果。恢复策略由本地模拟服务指定，仅覆盖工具调用已记录、尚未返回时的 CLI 强制退出，不保证在调用记录可读前崩溃也能恢复该记录。未验证真实模型的决策、系统断电或并发写入。

### 超时和退出

终端驱动在启动 Codex 前设置子进程托管和 TERM、INT 处理。正常 `/exit` 要在 30 秒内退出，驱动检查退出码和终端属性。中断或超时时，先通知所属进程组和子进程退出，等 1 秒后强制结束，最多再用 2 秒回收。此时即使清理成功，原来的错误仍会向外传递。

Linux 运行器只启动本批任务，作为子进程托管者接收异常退出后留下的后代。超时或中断时先给进程组 5 秒清理，再给强制结束留 2 秒。即使外层 shell 已退出，也会检查托管的后代，单独限时回收，直到没有子进程。发现仍在运行的后代或清理失败均会报错。若宿主监督器本身被 SIGKILL，进程内无法继续清理，需要依靠外层容器回收。Starry 客机仍受原 QEMU 超时限制。

模拟 SSE 流空闲 30 秒时由 Codex 报错，每个非交互式 CLI 进程另有 120 秒时限。
如果客机没有发出成功或失败信号，QEMU 仍以 420 秒为上限。发生超时时，
可对照最后一条模型请求、响应写入记录和最后一个 Codex 事件，判断停在哪一步。

测试通过本地模拟 API 运行，沿用现有在线示例的 `--dangerously-bypass-approvals-and-sandbox`。
请在隔离的测试环境运行。这里的缩放仅覆盖伪终端中的未提交草稿，默认沙箱仍待单独验证。

## 在线仓库 Demo

在线配置会在 Starry guest 中直接 clone TGOSKits 仓库，然后让 Codex CLI 在真实仓库里寻找一个小的 syscall/内核语义差异，并尽量给出最小修复或验证计划。这个流程会访问 GitHub 和 OpenAI 服务，耗时和结果都依赖本地网络、认证、代理和模型状态。

```bash
cargo xtask starry qemu \
  --arch x86_64 \
  --qemu-config apps/starry/codex-cli/qemu-x86_64-codex-syscall-hunt.toml \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-alpine.img
```

QEMU 内部会执行的核心动作包括：

```sh
git clone --depth 1 --branch dev https://github.com/rcore-os/tgoskits.git repo
cd repo
codex exec \
  --dangerously-bypass-approvals-and-sandbox \
  --color never \
  -C /tmp/tgoskits-syscall-hunt/repo \
  --output-last-message /tmp/codex-tgoskits-syscall-hunt.txt \
  "$(cat /tmp/tgoskits-syscall-hunt-prompt.txt)"
```

期望输出包含：

```text
STARRY_TGOSKITS_SYSCALL_HUNT_DONE
STARRY_TGOSKITS_SYSCALL_HUNT_PASSED
```

## 手动交互

如果希望自己逐步输入命令，可以只用准备好的 online rootfs 启动 QEMU：

```bash
cargo xtask starry qemu \
  --arch x86_64 \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-alpine.img
```

进入 `root@starry` 后：

```sh
export HOME=/root
export USER=root
export SHELL=/bin/sh
export TERM=xterm-256color
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin
export CODEX_HOME=/root/.codex
export SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
[ -f "$CODEX_HOME/starry-online-env" ] && . "$CODEX_HOME/starry-online-env"

mkdir -p /tmp/tgoskits-demo
cd /tmp/tgoskits-demo
git clone --depth 1 --branch dev https://github.com/rcore-os/tgoskits.git repo
cd repo
codex exec \
  -m gpt-5.4 \
  --dangerously-bypass-approvals-and-sandbox \
  -C /tmp/tgoskits-demo/repo \
  'Please read this repository and briefly describe its Starry syscall test structure. Answer in Simplified Chinese.'
```

## 边界

当前在 x86_64 上验证了 QEMU 离线启动、模拟 API 的非交互和 TUI 回归，以及 MiMo 的单次任务和多轮对话。真实模型测试需要手动启动。默认 Linux 沙箱和其他架构上的 Codex CLI 尚未验证。

初次验证时有一次运行触发了 420 秒 QEMU 超时。第三次模型请求带回了成功的
`apply_patch` 结果，随后没有收到执行 `sh hello.sh` 和 `git diff` 的工具结果。
当时的日志没有记录第三次响应的写入状态，Codex JSON 也只留在了临时客机镜像里。
现有记录还不足以判断当时卡在响应传输、命令执行还是结果回传。
