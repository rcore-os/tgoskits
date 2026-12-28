# 镜像管理

axbuild 负责从 [rcore-os/tgosimages](https://github.com/rcore-os/tgosimages) 获取 rootfs 和其他运行镜像。镜像管理分为两个独立目录：

- `download_dir` 保存从 registry 指向的压缩归档，由 axbuild 校验和覆盖。
- `extract_dir` 保存解压后的工作镜像，允许构建脚本、调试工具和 QEMU 修改。

## 配置

axbuild 第一次读取镜像配置时会生成 `<workspace>/tmp/axbuild/.image.toml`：

```toml
registry = "https://raw.githubusercontent.com/rcore-os/tgosimages/refs/heads/main/registry/default.toml"
download_dir = "/tmp/tgosimages"
```

下载目录取系统临时目录；Linux 上默认为 `/tmp/tgosimages`。未显式配置
`extract_dir` 时，axbuild 每次从 `cargo metadata` 读取当前 `target_directory`，并使用
`<target_directory>/axbuild/rootfs`。默认值不写入 `.image.toml`，因此切换
`CARGO_TARGET_DIR` 或 Cargo 配置后不会继续绑定旧目录。

配置文件是由 axbuild 管理的本机配置，已被 `.gitignore` 忽略。读取时只关心
`registry`、`download_dir` 和可选的 `extract_dir`，其他字段不解释也不迁移。
`registry`、`download_dir` 缺失、字段类型无效或文件不是有效 TOML 时，axbuild 使用默认值重新生成；规范化回写不会写入默认 `extract_dir`。旧配置中显式记录的
`extract_dir` 仍按用户配置执行，删除或修改该项后才会采用当前 metadata target。
相对目录以 workspace 为基准。

也可以使用环境变量或命令行覆盖目录：

| 配置 | 环境变量 | 命令行 |
|------|----------|--------|
| 下载目录 | `TGOS_IMAGE_DOWNLOAD_DIR` | `-D/--download-dir` |
| 解压目录 | `TGOS_IMAGE_EXTRACT_DIR` | `-E/--extract-dir` |
| registry | — | `-R/--registry` |

目录选择优先级为：命令行、环境变量、`.image.toml` 显式配置、metadata target
默认值。Registry 没有对应环境变量，命令行优先于 `.image.toml`。

例如，把下载缓存放到持久目录，同时把可修改 rootfs 留在当前工作区：

```bash
TGOS_IMAGE_DOWNLOAD_DIR=/data/tgosimages \
  cargo xtask starry qemu --arch riscv64
```

Linux 上的默认目录结构如下：

```text
/tmp/tgosimages/
├── images.toml
├── rootfs-riscv64-alpine.img.tar.xz
└── rootfs-riscv64-alpine.img.tar.xz.lock

<target_directory>/axbuild/rootfs/
├── rootfs-riscv64-alpine.img
└── rootfs-riscv64-alpine.img.lock
```

`images.toml` 是本次获取并展开 includes 后的 registry 副本，仅用于查看和诊断，不参与 registry 新旧判断。

## 更新规则

每次创建镜像存储时，axbuild 都会获取配置中的 registry，不使用同步时间戳或过期天数。

准备 managed rootfs 时执行以下流程：

1. 从 registry 解析镜像名称、版本、下载 URL 和 SHA-256。
2. 计算 `download_dir` 中现有归档的 SHA-256。
3. SHA-256 一致时复用归档，不访问镜像下载 URL。
4. 归档不存在或 SHA-256 不一致时，重新下载并覆盖归档。
5. `Extraction::begin()` 在目标锁内核对工作镜像的来源摘要。目标已存在且来源一致时保留本地改动，即使刚刚重新下载了相同的归档。
6. 目标缺失、已知来源改变或上次替换未完成时，先在同一文件系统的临时目录解包。准备完成后，`Extraction::publish()` 在替换前写入 `pending`，替换成功后记录新来源。

工作镜像的来源摘要记录在对应的 `.lock` 文件中。其他工作区或 `--no-extract` 命令提前更新了共享归档时，当前工作区仍能识别版本变化。如果旧工作镜像的来源记录缺失或损坏，axbuild 会报 `unknown image source` 并保留原文件。请先将提示中的工作镜像或解压目录移到备份位置，再重新拉取。已下载的归档无法证明旧工作镜像的来源。

使用 `TGOS_PREBUILT_ASSETS_DIR` 时，每次都从经过校验的预置文件生成私有副本，并在发布时记录 `prebuilt`。切回在线模式后会重新解压对应归档。准备失败不会改写旧工作镜像或其来源记录。

下载先写入同目录的 `.part` 文件，SHA-256 校验通过后才成为正式归档。校验失败的下载不会保留为正式文件。

`acquire_path_lock()` 分别为归档和解压目标取得操作系统文件锁，最长等待两小时。文件句柄关闭后锁会释放，磁盘上的 `.lock` 文件会保留。请勿在任务运行时删除锁文件。升级时应等旧版任务退出后再复用其目录，避免不同的加锁方式互相干扰。

## 固定版本调试

日常构建使用 `default.toml` 跟踪当前版本。本地需要长期修改 rootfs 时，将忽略提交的 `.image.toml` 指向不可变的版本 registry：

```toml
registry = "https://raw.githubusercontent.com/rcore-os/tgosimages/refs/heads/main/registry/v0.0.11.toml"
download_dir = "/tmp/tgosimages"
extract_dir = "/home/user/tgoskits/target/axbuild/rootfs"
```

只要该版本 registry 中的归档 SHA-256 不变，后续运行就会复用归档并保留修改后的 rootfs。升级时将 `registry` 改为另一个版本文件，或恢复为 `default.toml`。

版本 registry 和对应 release 归档发布后必须保持不可变；rootfs 内容变化时应发布新版本。

`image pull` 也接受 `name:version`：

```bash
cargo xtask image -R https://raw.githubusercontent.com/rcore-os/tgosimages/refs/heads/main/registry/v0.0.11.toml \
  pull rootfs-riscv64-alpine.img:0.0.11
```

指定版本必须存在于所选 registry 中。

## 命令

列出 registry 中的镜像：

```bash
cargo xtask image ls
cargo xtask image ls --verbose rootfs
```

准备指定 rootfs：

```bash
cargo xtask image pull rootfs-riscv64-alpine.img
```

按架构准备默认 rootfs：

```bash
cargo xtask image pull --arch riscv64
```

只下载通用镜像归档，不解压：

```bash
cargo xtask image pull qemu-aarch64 --no-extract
```

通用镜像默认解压到 `extract_dir/<name>`。Managed rootfs 则直接输出为 `extract_dir/<rootfs-name>.img`。

计算或校验本地文件 SHA-256：

```bash
cargo xtask image check target/axbuild/rootfs/rootfs-riscv64-alpine.img
cargo xtask image check rootfs.img --sha256 <expected-sha256>
```

扩展 ext rootfs：

`image resize` 只支持扩容，不支持缩容。不指定 `-o/--output` 时，它会直接修改输入的 `IMAGE` 文件；如果这份 rootfs 还要继续使用或没有备份，建议先复制一份，或者显式指定输出文件：

```bash
cargo xtask image resize rootfs-riscv64-alpine.img \
  --size-mib 4096 \
  -o rootfs-expanded.img
```

如果确实需要原地扩容，并已确认镜像可以修改或已有备份，可以省略 `-o`：

```bash
cargo xtask image resize rootfs-riscv64-alpine.img --size-mib 4096
```

## CI 配置

自托管 runner 默认复用 `/tmp/tgosimages` 中的下载缓存，无需额外配置。需要覆盖时仍只应共享下载目录：

```yaml
env:
  TGOS_IMAGE_DOWNLOAD_DIR: /tmp/tgosimages
```

不要默认跨任务共享 `extract_dir`。其中的 rootfs 允许被测试和 QEMU 修改，共享会让不同任务互相污染。未设置 `TGOS_IMAGE_EXTRACT_DIR` 且配置文件没有显式
`extract_dir` 时，它跟随当前 Cargo metadata target。

默认 rootfs 属于 Cargo target 下的可重建产物。使用相同 target 选择执行
`cargo clean` 会删除它；若通过 `CARGO_TARGET_DIR`、Cargo 配置或显式目录切换了
target，清理时也必须使用相同选择。`.image.toml`、运行状态和日志仍保留在
`tmp/axbuild`。axbuild 不读取或迁移旧的 `tmp/axbuild/rootfs`。

## 故障处理

registry 获取失败时，axbuild 会直接报错，不会用历史 registry 或固定 fallback 冒充最新版本。

归档损坏时无需手动清理；下次准备镜像会校验失败并重新下载。需要主动恢复工作 rootfs 时，删除 `extract_dir` 中对应的 rootfs 文件，再次运行准备命令：

```bash
rm target/axbuild/rootfs/rootfs-riscv64-alpine.img
cargo xtask image pull --arch riscv64
```

使用自定义 target 时，应删除 `<target_directory>/axbuild/rootfs` 中的对应文件。
