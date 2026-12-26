# ros2-yolo-notes

`apps/starry/{ros2-minimal,ros2-crossproc,yolo-detect,yolo-ros2}` 的适配记录副本，
放到仓库内以便 README / 脚本 / 源码注释里的引用可直接查阅（评审意见）。

- `compat-issues.md` —— 兼容问题清单（39 条；文中 `清单 N` 即本文件第 N 条）
- `tensor-contract.md` —— YOLO11n 张量契约（letterbox / 归一化 / 输出轴序 / NMS / 跨引擎容差）

这是 2026-12-25 的仓库内快照：含 PR #3485 评审修复的第 39 条（P6 PPM 头解析）。
原始交付文档仓另有项目总结、端到端演示与实验日志，链接见 PR 说明与进度 Issue。
