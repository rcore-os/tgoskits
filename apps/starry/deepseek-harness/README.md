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

在串口提示符直接运行 [`dsh-web`](./dsh-web.sh) 即可启动。启动器会提示 StarryOS 暂不支持 DSH 沙箱。未设置 `DSH_PERMISSION_MODE` 时，新会话默认采用 `danger-full-access`，以客户机内 DSH 进程的权限运行工具，不受 DSH 文件沙箱或权限审批限制。

```sh
dsh-web
```

该命令以 `10.0.2.15` 为监听地址，并用 `--public-url` 让 DSH 打印宿主机浏览器能访问的地址。启动器不隐藏 Web 权限控件，不改变已有会话或直接运行的 `dsh`。

在宿主机浏览器打开 DSH 输出的完整登录 URL（含一次性令牌），然后在 Web 界面配置模型凭据。若启动命令运行在远端宿主机，先用 SSH 将浏览器所在机器的回环端口转发到该宿主机的 `127.0.0.1:3080`。按 `Ctrl+C` 停止 DSH，按 `Ctrl+A`、`X` 退出 QEMU。

## 2. 会话与磁盘

[`dsh-web`](./dsh-web.sh) 默认将会话和凭据写入客户机的 `$HOME/.dsh`，也接受客户机里已有的 `DSH_HOME`。第 1 节的 app 入口使用临时镜像，退出后不保留这些数据。需要跨启动保留数据时，单独准备一份可写的 Alpine 镜像，再用普通 StarryOS QEMU 入口启动它。重编内核不会重新创建这块磁盘。

**首次准备（宿主机）。** 在仓库根目录执行。除第 3.1 节的构建依赖外，宿主 Linux 环境还需支持 loop 挂载，且当前用户有挂载权限。下列命令创建 8 GiB 镜像，并用本应用的 [预构建脚本](./prebuild.sh) 安装 DSH 和 musl PTY 模块。已有镜像不会被覆盖。

```bash
export DSH_VM="$HOME/.local/share/starry-dsh"
(
  set -eu
  app="$PWD/apps/starry/deepseek-harness"
  install -d -m 700 "$DSH_VM"
  if [ -e "$DSH_VM/rootfs.img" ]; then
    echo "已存在持久化镜像，不覆盖；如需更新请按下文更新。"
    exit 0
  fi

  setup="$(mktemp -d "$DSH_VM/setup.XXXXXX")"
  TGOS_IMAGE_EXTRACT_DIR="$setup/base" cargo xtask starry rootfs --arch x86_64
  cargo xtask image resize "$setup/base/rootfs-x86_64-alpine.img" \
    --size-mib 8192 --output "$setup/rootfs.img"
  STARRY_ARCH=x86_64 STARRY_ROOTFS="$setup/rootfs.img" \
    STARRY_STAGING_ROOT="$setup/staging" STARRY_OVERLAY_DIR="$setup/overlay" \
    bash "$app/prebuild.sh"

  mkdir "$setup/mnt"
  (
    mount -o loop "$setup/rootfs.img" "$setup/mnt" || exit 1
    trap 'umount "$setup/mnt"' EXIT
    cp -a "$setup/overlay/." "$setup/mnt/"
    sync
    umount "$setup/mnt"
    trap - EXIT
  )
  chmod 600 "$setup/rootfs.img"
  mv "$setup/rootfs.img" "$DSH_VM/rootfs.img"
  rm -rf -- "$setup"
)
```

**更新现有（宿主机）。** 更新前先停止 DSH，在客户机运行 `sync`，再退出 QEMU，确认没有其他实例使用这块磁盘。回到宿主机仓库根目录执行下列命令。更新在磁盘副本上安装新的应用文件，不改 `DSH_HOME`；成功后保留原镜像作为备份。

```bash
export DSH_VM="$HOME/.local/share/starry-dsh"
(
  set -eu
  app="$PWD/apps/starry/deepseek-harness"
  install -d -m 700 "$DSH_VM"
  if [ ! -f "$DSH_VM/rootfs.img" ]; then
    echo "未找到持久化镜像，请先执行首次准备。" >&2
    exit 1
  fi

  setup="$(mktemp -d "$DSH_VM/setup.XXXXXX")"
  cp --reflink=auto --sparse=always "$DSH_VM/rootfs.img" "$setup/rootfs.img"
  STARRY_ARCH=x86_64 STARRY_ROOTFS="$setup/rootfs.img" \
    STARRY_STAGING_ROOT="$setup/staging" STARRY_OVERLAY_DIR="$setup/overlay" \
    bash "$app/prebuild.sh"

  mkdir "$setup/mnt"
  (
    mount -o loop "$setup/rootfs.img" "$setup/mnt" || exit 1
    trap 'umount "$setup/mnt"' EXIT
    if [ -d "$setup/mnt/opt/deepseek-harness/node_modules" ]; then
      rm -r -- "$setup/mnt/opt/deepseek-harness/node_modules"
    fi
    cp -a "$setup/overlay/." "$setup/mnt/"
    sync
    umount "$setup/mnt"
    trap - EXIT
  )
  chmod 600 "$setup/rootfs.img"
  backup="$DSH_VM/rootfs.before-upgrade.${setup##*.}.img"
  ln "$DSH_VM/rootfs.img" "$backup"
  echo "更新前镜像：$backup"
  mv "$setup/rootfs.img" "$DSH_VM/rootfs.img"
  rm -rf -- "$setup"
)
```

**每次启动（宿主机）。** 复用[交互式 QEMU 配置](./qemu-x86_64-web.toml)中的设备和回环端口转发，去掉仅供 app runner 使用的镜像准备配置。通过 `--rootfs` 指定自己的磁盘，并用 `--rootfs-write-policy persist` 将客户机写入保存在这块磁盘上。

```bash
export DSH_VM="$HOME/.local/share/starry-dsh"
app="$PWD/apps/starry/deepseek-harness"
sed '/^\[rootfs_preparation\]/,$d' "$app/qemu-x86_64-web.toml" \
  > "$DSH_VM/qemu-x86_64.toml"
cargo xtask starry qemu --arch x86_64 \
  --config "$app/build-x86_64-unknown-none.toml" \
  --qemu-config "$DSH_VM/qemu-x86_64.toml" \
  --rootfs "$DSH_VM/rootfs.img" --rootfs-write-policy persist
```

进入客户机后运行 `dsh-web`，用第 1.2 节的方法登录。退出前按 `Ctrl+C` 停止 DSH，在客户机运行 `sync`，再按 `Ctrl+A`、`X` 退出 QEMU。下次使用同一镜像和同一 `DSH_HOME` 即可继续使用原有会话和凭据。

## 3. 依赖与构建缓存

应用遵循 [Starry App rootfs 流程](https://rcore-os.cn/tgoskits/docs/rootfs/overview#52-starry-app)：预构建写入本次运行的 overlay，由 app runner 注入工作镜像，不修改共享 Alpine 镜像。

### 3.1 运行时准备

[预构建脚本](./prebuild.sh)通过共享的 [Node provisioning](../node-provision-common/node-provision.sh) 准备 Alpine v3.23 的 Node.js 24、ICU 数据、Bash 及其共享库。宿主机需要 QEMU 系统模拟器和 x86_64 用户态模拟器、`debugfs`、`readelf`、`flock`、`sha256sum`、`x86_64-linux-musl-g++`、Node.js 和 npm 10.6 或更新版本（建议 npm 11）。正常冷构建需要访问镜像仓库、Alpine 软件源和 npm registry。

[上游发布页](https://github.com/deepseek-ai/deepseek-harness/releases/tag/dsh-v0.3.0-rc.4)没有可下载的发行资产，TGOS 镜像 registry 也没有包含可用 PTY 和 Web 资源的 DSH 制品。npm tarball 的 `lib/bin.js` 仍依赖其他包，不能作为独立程序安装。因此 `build_application()` 从 [小型 manifest](./package.json) 的精确顶层版本出发，在构建目录执行 `npm install --package-lock-only --ignore-scripts`，再用 `npm ci --ignore-scripts` 安装；两次都选择 Linux x64 musl，包含开发和可选依赖。

`node-pty` 1.2.0-beta.15 的 Linux x64 预编译模块基于 glibc（见 [microsoft/node-pty#852](https://github.com/microsoft/node-pty/issues/852)）。即使加载成功，`spawn()` 创建终端时仍可能因未解析的 `fcntl64` 而崩溃。`build_musl_pty()` 使用锁定的 Node-API 头文件和 `node-pty` 源码针对 musl 编译 `pty.node`。`install_application()` 只安装运行与冒烟检查所需内容，不复制 npm 锁文件、构建用头文件和其他平台的 PTY addon。

### 3.2 构建缓存

npm 锁文件仅保存在 `target/deepseek-harness/locks/linux-x64-musl/<宿主 Node 版本>/npm-<npm 版本>/<manifest SHA-256>/package-lock.json`，依赖安装和 PTY 编译成功后才发布。热缓存复用锁定的版本和 npm 下载缓存，但仍执行 `npm ci` 和 PTY 编译。若 npm 无法读取缓存锁或按锁安装，构建会报错，不会换源或重解依赖；确认损坏后可删除该键下的锁文件并重新构建。

冷缓存没有外部固定快照，传递依赖会重新解析，不保证跨机器或跨时间完全可复现。要离线安装 npm 依赖，请先在线运行一次并保留同一构建锁和 npm 下载缓存（默认 `~/.npm`，或由 `npm_config_cache` 指定），再运行：

```sh
npm_config_offline=true cargo xtask starry app qemu -t deepseek-harness --arch x86_64
```

该设置只让 npm 离线；app runner 仍按其配置解析基础镜像，Alpine 软件源不可用时使用共享脚本支持的 `NODE_APK_CACHE/x86_64-node24`（默认 `download/nodejs-apks/x86_64-node24`），该缓存需另外准备并包含 Bash 及其依赖。DSH 在客户机的 Node.js 中运行；若宿主 Node.js 不满足 DSH 的引擎要求，npm 默认可能提示警告。[`dsh`](./dsh.sh) 向上游 CLI 透传参数，例如 `dsh --version`。
