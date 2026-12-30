# Harness Suite

面向真实 coding harness 的功能测试套件：引擎、维度与断言在 `runner/`，每个
harness 的启动方式、工具名和参数映射在各 `adapters/` 清单中。测试使用进程内
loopback mock 模型，不需要真实模型账号。

## 运行

```sh
# 在宿主 Linux 上运行一个或多个已注册 adapter
bash tools/run-all.sh fake dsh
```

真实 adapter 需要通过 `HARNESS_CLI_DIR` 指向 CLI 所在目录：

```sh
HARNESS_CLI_DIR=/path/to/cli/bin \
  bash tools/run-all.sh fake dsh
```

`fake` adapter 是引擎自测。`run-all.sh` 会为每个维度创建隔离的工作目录和
HOME，结束后清理 harness 进程组。

## DSH adapter

`adapters/dsh/adapter.json` 使用 DeepSeek Harness `0.3.0-rc.4` 的官方
`headless` profile，模型请求只发往 `{mock_url}` 的本地 mock 服务。adapter：

- 用 `--patch` 关闭 DSH 的会话标题模型请求，避免维度脚本看到额外请求；
- 将套件的抽象工具映射到 DSH 的 `write`、`read`、`edit`、`bash`，并按 DSH
  的参数要求补齐 `file_path`、`description` 等字段；
- 设置 `DSH_PERMISSION_MODE=danger-full-access`，因为 StarryOS 不支持 DSH
  的沙箱，而测试运行在隔离工作目录和 loopback mock 中。

DSH `0.3.0-rc.4` 要求 Node.js 24.22.3 或更新版本；`deepseek-harness` 的 guest
运行时按 Node.js 24 准备依赖。

## StarryOS guest 前置条件

`deepseek-harness` app 的最小 guest rootfs 只带 Node、Bash 和 DSH。完整运行
D1–D5 还需要 guest 提供 `gcc`、`git`、`curl`、`grep`；其中 D2_SHELL 使用
`gcc`，D4_GIT 使用 `git`，D5_NET 使用 `curl`，D3_SEARCH 使用 `grep`。
