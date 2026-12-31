# 2026-12-31 矩阵扩容与压力测试报告（Stage 3 §2/§3）

口径（12/30 裁定）：把 Claude/Codex/DSH 之外的 harness 直接加进矩阵测，过不了就照实记 FAIL——不修 harness，不建认证门禁。本报告所有数字均为实跑记录。

## 矩阵汇总（host 列）

| harness | D1 | D2 | D3 | D4 | D5 | D6 | 一行结论 |
|---|---|---|---|---|---|---|---|
| fake | PASS | PASS | PASS | PASS | PASS | PASS | 参照行 6/6 全绿 |
| claude-code | PASS | PASS | PASS | PASS | PASS | PASS | 6/6；D6 复验靠 body_shape 剥注入块（见下） |
| codex-cli | PASS | PASS | PASS | PASS | PASS | PASS | 6/6（12-29 绿基线；今日未重跑全量） |
| kimi-code | PASS | PASS | PASS | PASS | PASS | SKIP | **今日新入列**：5 过 1 显式 SKIP（D6 TUI 未接） |
| dsh | PASS | PASS | PASS | PASS | PASS | SKIP | 12-29 入列（`feat/harness-dsh-adapter` 分支） |
| gemini-cli | — | — | — | — | — | — | **未入矩阵**：wire 判定完成但引擎缺 gemini 协议插件（见协议判定） |

本分支四行（fake/claude/codex/kimi）共 **23 PASS / 1 SKIP / 0 FAIL**（24 格）。

## 协议判定（wire 抓包实证，判词已写进各自 adapter 注释）

- **Kimi Code CLI 2.9.1**（官方包 `@moonshot-ai/kimi-code`）：多供应商，默认（kimi/openai 类型）`POST {base}/chat/completions` + `Bearer`（openai SDK 6.34）；`type=anthropic` 供应商形态走标准 Anthropic Messages（`POST /v1/messages` + `x-api-key`，thinking 默认 disabled）。**接线取 anthropic 形态 = 零引擎改动**；工具面（Write/Read/Edit/Bash）与抽象键同构。Bash 回传带 `Wall time: X.XXX seconds` 壳（CLI 硬编码），由 adapter `tool_result.extract_after` 剥（与 codex 的 Command/Output 壳同款机制）。
- **Gemini CLI 0.74.1**：只说 Google generateContent（`POST /v1beta/models/{m}:generateContent` + 主轮 `streamGenerateContent`，`x-goog-api-key` 鉴权，另有 ModelRouter 分类器的额外 unary 调用）；无 OpenAI/Anthropic 兼容形态。**出行需新增 gemini 协议插件（引擎活）**——已装 CLI、判定完成，插件列入后续工作。

## 压力测试（三种压法，证据不进阻塞判定）

- **载荷压**（`HARNESS_STRESS_KIB` 旋钮放大 D1 文件载荷/D5 回环 body，断言不变）：D1（工具输入+回传双向）**1–2MB 绿**（fake，3s/2s），**4MB 起趴**——fake-agent 上报工具回传时连接被 reset（D1 轮请求携带历史工具输入，实际请求体翻倍）；D5 回环 **1/8MB 绿、32MB 趴**（同款 reset → 剧本 abort）。kimi/claude/codex 32MB 档同趴（同一上限先咬）。**结论行：套件 mock 传输层实际在 ~8MB 级总请求体处 RST（`MAX_BODY_BYTES` 声明 16MB 与实际不符，根因未查），先于任何 harness 弯点；要测百 MB 级须先修 mock 读层。**
- **并发压**（`tools/stress-parallel.sh`，N worker 并发跑全矩阵）：fake×4 **全绿**（每 worker 六维 <2s）；fake×2+claude×2 与 claude×2 纯并发下 **claude 的 D1–D5 稳定全绿（1.2–2s/维），D6 交互轮双双 120s 挂起**（spinner 空转、mock 收到 0 请求；串行同环境 31s 绿）。已排除代理（死代理串行仍绿）与体检查回归（已修，复跑仍挂）。**结论行：并发到 2 家真 TUI 时 D6 交互轮趴下（零请求挂起），根因未定。**
- **事件风暴**：未跑（时间）。落点已定位：terminal crate `KeyFilter`/`QueryResponder` 的输入洪水单测（顺带回归 12-30 输入污染修复）+ D6 PTY 驱动的 resize 风暴/Ctrl-C 连打段。列待办。

## 顺手修掉的阻塞（PR 级别）

`efd787df8`（12-30）把 D6 turn-body 检查收紧成全等后，claude-code 运行时注入的 `<system-reminder>`（署名策略，一直都在、contains 时代不可见）破了每个真 agent 的 D6 复跑。修法照 extract_after 样板走适配器层：manifest 新 `body_shape.strip_blocks` 声明注入块，runner 在 manifest 边界剥掉（断言保持全等）。串行 claude D6 复绿（两轮/resize/Ctrl-C//exit 全过）。

## 给 PPT 的三行（压力测试一页）

1. 载荷压：文件载荷 2MB 内全链路绿，4MB 起被套件 mock 传输层 RST（~8MB 级上限，先于 harness 弯点）。
2. 并发压：fake 4 路并发全绿；claude 2 路并发 D1–D5 无恙、D6 交互轮零请求挂起（串行绿）。
3. 事件风暴：未跑（待办）；回归底子在（12-30 输入污染修复有逐字节洪水用例）。

## 后续工作

1. gemini 协议插件（generateContent 解析 + streamGenerateContent 数组流编码 + ModelRouter 分类器应答）→ Gemini 行入列。
2. mock 传输层真实上限根因（声明 16MB vs 实测 ~8MB RST）→ 解锁百 MB 载荷压。
3. claude D6 并发挂起根因（TUI spinner 但 mock 零请求）。
4. 事件风暴全量（resize 风暴/Ctrl-C 连打/PTY 洪水）。
5. kimi/codex 的 D6 TUI 接线（kimi 需 tui.toml/exit 命令确认）。

## 证据

- `docs/evidence/2026-12-31-kimi-code/`（kimi 行 host JSON + 5 份 event.log）
- `docs/evidence/2026-12-31-stress/`（载荷梯子日志、并发压两轮 report.json、二分定位记录）
