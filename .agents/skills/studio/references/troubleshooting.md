# 诊断与恢复

先查已安装管理程序的 `studio status --json`、`studio doctor --json`、工作区的 `.tgos/studio/studio.log` 和对应运行的 run.json、output.log。核对工作区、启动时间、服务能力、端口和 SSH 目标。配对失效时重用原连接命令，避免把凭据粘到聊天中。

工作区 Cargo 损坏时继续通过已安装程序查看进度和历史。显式升级在源码工作区执行 `cargo xtask studio upgrade`，回退使用已安装程序的 `studio rollback`。切换运行包不替换存活实例。重启前检查运行和用户操作，避免中断未授权的作业。

设备服务不可用时区分普通 QEMU、图形和真板所需依赖。结果不明先查运行与设备两侧的终态，禁止自动重放。未取得真实输出时明确未验证。
