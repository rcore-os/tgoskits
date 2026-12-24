# 打开完整工作台

在 Linux 工作区根目录检查已安装的管理程序。首次使用运行 `cargo xtask studio prepare`。使用图形作业或设备 CLI 时增加 `--with-ostool`。构建器隔离宿主工具与 Web 资源，返回安装路径。已安装时可直接执行以下命令，无需工作区可编译。

```sh
studio="${XDG_DATA_HOME:-$HOME/.local/share}/tgos-studio/current/tg-studio"
"$studio" studio status --json
"$studio" studio start --json >/dev/null
"$studio" studio connect --shell bash
```

已安装时通过 `"$studio" experiment templates --os starry` 核对交互预设支持。旧版没有 `recommended` 字段，需要新建交互实验时按[升级与恢复](troubleshooting.md)升级并核对运行实例，保留现有活跃作业。

按浏览器主机选择 bash（Linux）、zsh（macOS）或 powershell（Windows）。远端追加 `--ssh` 和用户提供的 SSH 目标。不要根据远端系统推断本地平台。已知信息直接复用。连接依赖可用的 OpenSSH 配置和主机信任，不能绕过主机验证。

检查工作区身份和实例，向用户原样给出 connect 输出的一行命令。不要给出占位符、一次性配对码、仓库脚本路径或要求另执行转发命令。连接窗口保留到用户结束访问。打开命令只连接工作台，目标系统是否需要启动由 Agent 根据请求另行处理。
