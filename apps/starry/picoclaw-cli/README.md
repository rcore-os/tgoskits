# StarryOS PicoClaw CLI example

这个目录提供一个 opt-in 的 PicoClaw 验证样例，用来确认 StarryOS x86_64 QEMU 对 PicoClaw 的支持情况。它不会进入默认 CI，也不会提交 PicoClaw 二进制、rootfs 镜像、在线配置或任何密钥。

## 目标层级

1. 离线 Smoke：验证静态 Linux x86_64 PicoClaw 二进制能启动、写入配置并执行本地 CLI。
2. 在线 Agent：注入 API key、代理和 CA 后，验证 `picoclaw agent -m ...` 能完成一次模型请求。
3. Gateway 服务：验证 `picoclaw gateway` 能在 StarryOS guest 中启动并响应本地 HTTP 健康检查。
4. 非交互 Agent（mock API）：由宿主机上的 OpenAI-compatible mock API 驱动一次 `picoclaw agent -m`，
   验证请求鉴权、请求内容和最终回复，不依赖真实模型服务或 API key。

## 非交互 Agent（模拟大模型 API）

`tests/run.py` 在宿主机启动一个最小的 OpenAI-compatible mock API
（`/v1/chat/completions`）。它检查 `Authorization: Bearer starry-mock-key`、模型名和带随机
token 的用户 prompt，然后把同一个 token 作为助手回复返回。Linux 直接运行预先准备好的
PicoClaw 二进制；StarryOS 则通过 `cargo xtask starry app qemu` 在 QEMU 内执行同一套
`picoclaw agent -m` 非交互入口。mock 服务、请求记录和断言均由同一个 Python 进程管理，
测试结束会自动关闭，不需要真实 API key 或外网模型服务。

宿主机直接运行 StarryOS 路径需要 Docker 和已经拉取的 CI 镜像；Linux 基线只需要 Python 3 和
资产。先准备资产（如果 `target/picoclaw/assets/picoclaw` 已存在会直接复用）：

```bash
apps/starry/picoclaw-cli/prepare_picoclaw_assets.sh
```

Linux 基线：

```bash
python3 apps/starry/picoclaw-cli/tests/run.py \
  --platform linux \
  --output-dir target/picoclaw/test-results/linux
```

再跑 StarryOS（普通宿主机上会自动通过 Docker 进入 CI 容器；如已在 CI 容器内则直接执行）：

```bash
python3 apps/starry/picoclaw-cli/tests/run.py \
  --platform starry \
  --output-dir target/picoclaw/test-results/starry
```

mock API 监听 `127.0.0.1`，guest 通过 QEMU user-mode 网络的 `10.0.2.2` 访问它。普通宿主机上
`run.py` 会自动用 Docker 启动 CI 镜像（默认
`ghcr.io/rcore-os/tgoskits-container:starry-x86_64-dev`），让 mock server 和 QEMU 处于同一个
网络命名空间；如果已经在 CI 容器内则直接执行，不会嵌套。镜像缺失时脚本会给出 `docker pull`
和 `docker tag` 提示，也可以用 `--container-image` 指定镜像。两者共用同一个 mock API 和
同一套判定逻辑，只是 `--platform` 不同。成功时会打印：

```text
PICOCLAW_MOCK_AGENT_PASSED platform=linux
PICOCLAW_MOCK_AGENT_PASSED platform=starry
```

每次运行会在 `--output-dir` 下创建唯一目录：`requests.jsonl` 保存 mock API 收到的请求，
`run.log` 保存 Linux 或 QEMU 的完整输出，`result.json` 记录退出码、请求数和断言结果。
StarryOS 测试使用的 `qemu-x86_64-picoclaw-mock-agent.toml` 会把 `prebuild.sh` 注入的
`/etc/picoclaw-test-env` 与测试脚本挂到串口检查上；没有真实密钥、代理或在线配置参与。

## 准备离线 rootfs

如果只是跑离线冒烟，不需要先准备 rootfs；`cargo xtask starry app qemu` 会用 PicoClaw
的 `prebuild.sh` 为本次运行复制默认 rootfs，并注入 `target/picoclaw/assets` 里的二进制。
没有配置仓库的 Cargo/QEMU 环境时，在 CI 镜像里执行：

```bash
docker run --rm \
  -v "$PWD:/workspace" -w /workspace \
  -e GIT_CONFIG_COUNT=1 \
  -e GIT_CONFIG_KEY_0=safe.directory \
  -e GIT_CONFIG_VALUE_0=/workspace \
  ghcr.io/rcore-os/tgoskits-container:starry-x86_64-dev \
  bash -lc 'cargo xtask starry app qemu -t picoclaw-cli --arch x86_64 \
    --qemu-config qemu-x86_64-picoclaw-interactive.toml'
```

成功标记：`STARRY_PICOCLAW_OFFLINE_PASSED`。

如果要把 PicoClaw 打进一个独立、可复用的 rootfs，再通过 `starry qemu --rootfs` 启动，
用脚本生成。**不要直接把结果写进 `target/axbuild/rootfs/rootfs-x86_64-alpine.img`**：
CI 镜像设置了 `TGOS_PREBUILT_ASSETS_DIR=/opt/starry`，下一次 `cargo xtask starry app`
或 `qemu` 会把该受管理的默认镜像从预置资产覆盖，手工注入的 PicoClaw 会被清掉，
QEMU 里的冒烟脚本会在 `picoclaw --help` 处中止。脚本现在的默认输出是独立的
`target/picoclaw/rootfs/rootfs-x86_64-picoclaw.img`：

```bash
docker run --rm \
  -v "$PWD:/workspace" -w /workspace \
  -e GIT_CONFIG_COUNT=1 \
  -e GIT_CONFIG_KEY_0=safe.directory \
  -e GIT_CONFIG_VALUE_0=/workspace \
  ghcr.io/rcore-os/tgoskits-container:starry-x86_64-dev \
  bash -lc '
    apps/starry/picoclaw-cli/prepare_picoclaw_rootfs.sh &&
    cargo xtask starry qemu --arch x86_64 \
      --qemu-config apps/starry/picoclaw-cli/qemu-x86_64.toml \
      --rootfs target/picoclaw/rootfs/rootfs-x86_64-picoclaw.img \
      --rootfs-write-policy discard
  '
```

脚本会复用或下载 `sipeed/picoclaw` 的 `v0.2.8` Linux x86_64 release tarball，校验
SHA-256，从默认 Alpine rootfs 复制出独立镜像，并把 `picoclaw` 与 `picoclaw-launcher`
注入到 `/usr/local/bin/`。成功后同样会看到 `STARRY_PICOCLAW_OFFLINE_PASSED`。

## 准备在线 rootfs

可以让脚本生成最小在线配置和 `.security.yml`：

```bash
PICOCLAW_API_KEY=sk-... \
apps/starry/picoclaw-cli/prepare_picoclaw_rootfs.sh \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-picoclaw-online.img \
  --proxy http://10.0.2.2:7890
```

如果没有设置 `PICOCLAW_API_KEY`，脚本会回退读取 `OPENAI_API_KEY`，再回退读取
`ANTHROPIC_AUTH_TOKEN`。当使用 `ANTHROPIC_AUTH_TOKEN` 时，脚本默认生成
Anthropic Messages 配置，并读取 `ANTHROPIC_BASE_URL` 作为 `api_base`。也可以用
`--api-key`、`--provider`、`--model` 和 `--api-base` 显式传入。

默认在线配置使用已验证的 Mimo OpenAI-compatible 端点：

```text
model_name = mimo-v25
provider = openai
model = mimo-v2.5
api_base = https://token-plan-cn.xiaomimimo.com/v1
enable_thinking = false
```

`mimo-v2.5` 默认可能进入 thinking/reasoning 模式，而 PicoClaw 当前
OpenAI-compatible 调用链没有回传 `reasoning_content`，所以脚本会为 Mimo
配置生成：

```json
"extra_body": {
  "chat_template_kwargs": {
    "enable_thinking": false
  }
}
```

也可以显式指定 provider、model 和 api_base：

```bash
apps/starry/picoclaw-cli/prepare_picoclaw_rootfs.sh \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-picoclaw-online.img \
  --api-key "$PICOCLAW_API_KEY" \
  --provider openai \
  --model-name mimo-v25 \
  --model mimo-v2.5 \
  --api-base https://token-plan-cn.xiaomimimo.com/v1
```

也可以手动提供配置文件：

```bash
apps/starry/picoclaw-cli/prepare_picoclaw_rootfs.sh \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-picoclaw-online.img \
  --config-json /path/to/config.json \
  --security-yml /path/to/.security.yml \
  --env-file /path/to/online-env
```

`online-env` 是普通 shell 文件，可包含 `http_proxy`、`https_proxy`、`all_proxy` 等导出语句。默认会注入 host 上的 `SSL_CERT_FILE`，如果该环境变量不存在，则尝试使用 `/etc/ssl/certs/ca-certificates.crt`。

运行在线 Agent smoke：

```bash
cargo xtask starry qemu \
  --arch x86_64 \
  --qemu-config apps/starry/picoclaw-cli/qemu-x86_64-picoclaw-agent.toml \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-picoclaw-online.img
```

成功标记：

```text
STARRY_PICOCLAW_AGENT_PASSED
```

## 运行 Gateway smoke

Gateway smoke 复用在线 rootfs，不会发起模型请求；它在 guest 内启动
`picoclaw gateway --allow-empty --host 127.0.0.1`，再用 `curl` 或 busybox
`wget` 请求 `/health`。

```bash
cargo xtask starry qemu \
  --arch x86_64 \
  --qemu-config apps/starry/picoclaw-cli/qemu-x86_64-picoclaw-gateway.toml \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-picoclaw-online.img
```

成功标记：

```text
STARRY_PICOCLAW_GATEWAY_PASSED
```

## 当面演示脚本

如果要从 Docker 环境开始，一步一步演示 StarryOS 中的 PicoClaw 在线对话，可以运行：

```bash
PICOCLAW_API_KEY=... apps/starry/picoclaw-cli/demo_picoclaw_agent.sh
```

脚本会逐步暂停，依次展示 Docker 检查、rootfs 准备、StarryOS QEMU 启动，以及一次
可验收请求加多次 `picoclaw agent` 闲聊。没有提前设置 `PICOCLAW_API_KEY` 时，脚本会在本地隐藏输入。

默认演示配置为：

```text
provider = openai
model_name = mimo-v25
model = mimo-v2.5
api_base = https://token-plan-cn.xiaomimimo.com/v1
enable_thinking = false
```

成功时会看到：

```text
STARRY_PICOCLAW_AGENT_OK
STARRY_PICOCLAW_AGENT_PASSED
```

中间还会看到多段 `PicoClaw chat`，用于现场展示 StarryOS guest 内连续模型对话。

## 离线测试配置

`qemu-x86_64-picoclaw-interactive.toml` 保留原文件名，现在执行版本、帮助、初始化配置和状态检查，匹配 `STARRY_PICOCLAW_OFFLINE_PASSED` 后退出，不再作为长期交互入口。

```bash
cargo xtask starry app qemu -t picoclaw-cli --arch x86_64 \
  --qemu-config qemu-x86_64-picoclaw-interactive.toml
```

离线检查使用客户机 `/tmp/picoclaw-smoke-home` 保存测试配置，不改动 `/root/.picoclaw`。`run_picoclaw_interactive.sh` 的默认配置也会执行该离线检查后退出；脚本名保留，不再表示持续交互。

## 边界

- 第一目标只覆盖 StarryOS x86_64 QEMU。
- 资产放在 `target/picoclaw/assets/`，rootfs 放在 `target/axbuild/rootfs/`。
- 如果 smoke 暴露 syscall 或 ABI 缺口，再按最小复现补 StarryOS 内核和对应回归测试。
