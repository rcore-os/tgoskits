# 在 StarryOS 上运行 DeepSeek Harness

此应用在 x86_64 QEMU 中运行 [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness)（DSH）`0.3.0-rc.4`。宿主机准备 Alpine 运行时与 DSH，客户机不需要执行 `apk add` 或 `npm install`。

## 1. 启动应用

[内核配置](./build-x86_64-unknown-none.toml)启用 NVMe 磁盘和 VirtIO 网络。两种运行方式都优先使用 KVM；没有可用的 `/dev/kvm` 时，QEMU 回退到 TCG，启动会更慢。

### 1.1 无密钥检查

[默认 QEMU 配置](./qemu-x86_64.toml)在客户机里执行 [Web 冒烟检查](./web-smoke.mjs)。检查确认 DSH CLI 的版本、通过 `node-pty` 启动 Bash 后标准输入和输出是否连接到终端、工作目录是否正确，以及 Web 服务能否用一次性令牌换取会话 Cookie，并返回已登录首页和 JavaScript 资源。全部通过后输出 `DSH_WEB_PASSED`。检查使用临时目录和客户机回环端口，不需要 API Key，不会发送模型请求。

```bash
cargo xtask starry app qemu -t deepseek-harness --arch x86_64
```

### 1.2 浏览器访问

[交互式 QEMU 配置](./qemu-x86_64-web.toml)把宿主机回环地址 `127.0.0.1:3080` 转发到客户机 `10.0.2.15:3080`。从有交互式终端的 Linux 宿主机启动：

```bash
cargo xtask starry app qemu -t deepseek-harness --arch x86_64 \
  --qemu-config qemu-x86_64-web.toml
```

在 StarryOS 串口提示符下运行 [`dsh-web`](./dsh-web.sh)。它以 `10.0.2.15` 为监听地址，并用 `--public-url` 让 DSH 打印宿主机浏览器能访问的地址。

```sh
dsh-web
```

在宿主机浏览器打开 DSH 输出的完整登录 URL（含一次性令牌），然后在 Web 界面配置模型凭据。若启动命令运行在远端宿主机，先用 SSH 将浏览器所在机器的回环端口转发到该宿主机的 `127.0.0.1:3080`。按 `Ctrl+C` 停止 DSH，按 `Ctrl+A`、`X` 退出 QEMU。

由于暂未支持 DSH 的沙箱后端，`dsh-web` 默认设置 `DSH_PERMISSION_MODE=danger-full-access`，并用 [Web 配置补丁](./web-permissions.patch.yml) 隐藏 `ui-permission` 控件。使用此预设的新会话以 DSH 进程在客户机内的权限运行工具，不受 DSH 文件沙箱限制，也不要求权限升级审批。显式设置的 `DSH_PERMISSION_MODE` 优先于此默认值；已有会话和直接运行的 `dsh` 不受此启动配置影响。

## 2. 依赖与数据

应用复用 StarryOS 的根文件系统叠加层，不修改基础 Alpine 镜像。客户机的会话和凭据不会在退出后保留。

### 2.1 运行时准备

[预构建脚本](./prebuild.sh)调用 [`node-lang` 的预构建脚本](../node-lang/prebuild.sh)，将 Alpine v3.23 的 Node.js 24、ICU 数据、Bash 及共享库装入本次运行的镜像。宿主机需要 QEMU（系统模拟器和 x86_64 用户态模拟器）、`debugfs`、`readelf`、`x86_64-linux-musl-g++` 和支持目标平台选择的 npm（建议 npm 11）。准备镜像时需要能访问镜像仓库、Alpine 软件源和 npm registry。

预构建脚本执行 `npm ci --ignore-scripts`，按[锁文件](./package-lock.json)将 Linux x64 musl 依赖安装到 `/opt/deepseek-harness`。

`node-pty` 1.2.0-beta.15 只提供基于 glibc 的 Linux x64 预编译模块，musl 支持见 [microsoft/node-pty#852](https://github.com/microsoft/node-pty/issues/852)。在 Alpine 上，即使模块加载成功，调用 `spawn()` 创建终端时也可能因无法解析 glibc 的 `fcntl64` 符号而崩溃。因此，脚本使用锁定的 Node-API 头文件和 `node-pty` 源码，针对 musl 交叉编译并替换 `prebuilds/linux-x64/pty.node`。

DSH 在客户机的 Node.js 中执行；宿主 Node.js 低于 DSH 要求的 `24.22.3` 时，npm 可能报告引擎版本警告。[`dsh`](./dsh.sh) 向上游 CLI 透传参数，例如 `dsh --version`。

### 2.2 会话与磁盘

`dsh-web` 默认将状态写入客户机的 `$HOME/.dsh`，也接受客户机里已有的 `DSH_HOME`。应用运行器为每次启动准备独立镜像，QEMU 退出后，本次会话和凭据不会保留。如果需要跨启动保留数据，参见[此教程](https://github.com/Joint-Discovery-Zone/tgoskits/wiki/)。
