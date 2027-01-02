# 2026-12-31 矩阵与压力测试报告（Stage 3 §2/§3）

口径：矩阵只含 `apps/starry/README.md` 维护范围内的 harness 行（DSH、Claude Code、Codex CLI）与套件参照行 fake；FAIL 照实记，不修 harness，不建认证门禁。本报告所有数字均为实跑记录。

## 矩阵汇总（host 列）

| harness | D1 | D2 | D3 | D4 | D5 | D6 | 一行结论 |
|---|---|---|---|---|---|---|---|
| fake | PASS | PASS | PASS | PASS | PASS | PASS | 参照行 6/6 全绿 |
| claude-code | PASS | PASS | PASS | PASS | PASS | PASS | 6/6；D6 复验靠 body_shape 剥注入块（见下） |
| codex-cli | PASS | PASS | PASS | PASS | PASS | PASS | 6/6（12-29 绿基线；今日未重跑全量） |
| dsh | PASS | PASS | PASS | PASS | PASS | SKIP | 12-29 入列（`feat/harness-dsh-adapter` 分支） |

本分支三行（fake/claude/codex）共 **18 PASS / 0 SKIP / 0 FAIL**（18 格）。

## 压力测试（三种压法，证据不进阻塞判定）

- **载荷压**（`HARNESS_STRESS_KIB` 旋钮放大 D1 文件载荷/D5 回环 body，断言不变）：D1（工具输入+回传双向）**1–2MB 绿**（fake，3s/2s），**4MB 起趴**——fake-agent 上报工具回传时连接被 reset（D1 轮请求携带历史工具输入，实际请求体翻倍）；D5 回环 **1/8MB 绿、32MB 趴**（同款 reset → 剧本 abort）。claude/codex 32MB 档同趴（同一上限先咬）。**结论行：套件 mock 传输层实际在 ~8MB 级总请求体处 RST（`MAX_BODY_BYTES` 声明 16MB 与实际不符，根因未查），先于任何 harness 弯点；要测百 MB 级须先修 mock 读层。**
- **并发压**（`tools/stress-parallel.sh`，N worker 并发跑全矩阵）：fake×4 **全绿**（每 worker 六维 <2s）；fake×2+claude×2 与 claude×2 纯并发下 **claude 的 D1–D5 稳定全绿（1.2–2s/维），D6 交互轮双双 120s 挂起**（spinner 空转、mock 收到 0 请求；串行同环境 31s 绿）。已排除代理（死代理串行仍绿）与体检查回归（已修，复跑仍挂）。**结论行：并发到 2 家真 TUI 时 D6 交互轮趴下（零请求挂起），根因未定。**
- **事件风暴**：未跑（时间）。落点已定位：terminal crate `KeyFilter`/`QueryResponder` 的输入洪水单测（顺带回归 12-30 输入污染修复）+ D6 PTY 驱动的 resize 风暴/Ctrl-C 连打段。列待办。

## 顺手修掉的阻塞（PR 级别）

`efd787df8`（12-30）把 D6 turn-body 检查收紧成全等后，claude-code 运行时注入的 `<system-reminder>`（署名策略，一直都在、contains 时代不可见）破了每个真 agent 的 D6 复跑。修法照 extract_after 样板走适配器层：manifest 新 `body_shape.strip_blocks` 声明注入块，runner 在 manifest 边界剥掉（断言保持全等）。串行 claude D6 复绿（两轮/resize/Ctrl-C//exit 全过）。

## 后续工作

1. mock 传输层真实上限根因（声明 16MB vs 实测 ~8MB RST）→ 解锁百 MB 载荷压。
2. claude D6 并发挂起根因（TUI spinner 但 mock 零请求）。
3. 事件风暴全量（resize 风暴/Ctrl-C 连打/PTY 洪水）。

## 证据

原始运行日志为测试数据，不随仓库提交（且原始日志含本机路径）；本报告只保留可复现行摘要。复现入口：`tools/run-all.sh fake claude-code codex-cli`、`tools/stress-parallel.sh` 与 `HARNESS_STRESS_KIB` 载荷梯度。
