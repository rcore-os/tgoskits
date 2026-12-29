<h1 align="center">axfs-ng-vfs</h1>

<p align="center">面向 ArceOS 的虚拟文件系统层</p>

<p align="center">
  <a href="https://crates.io/crates/axfs-ng-vfs"><img src="https://img.shields.io/crates/v/axfs-ng-vfs.svg" alt="crates.io"></a>
  <a href="https://docs.rs/axfs-ng-vfs"><img src="https://img.shields.io/docsrs/axfs-ng-vfs" alt="docs"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/edition-2024-orange.svg" alt="edition"></a>
  <a href="./LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="license"></a>
</p>

[English](README.md) | 简体中文

## 概述

`axfs-ng-vfs` 是 TGOSKits 的虚拟文件系统基础组件，用于把具体文件系统后端与 ArceOS 等操作系统适配层解耦。它在 `no_std` + `alloc` 环境中提供文件系统注册、挂载命名空间、目录项与节点操作、路径处理和统一错误语义。

- **统一的后端接入接口**：`FilesystemOps`、`NodeOps`、`DirNodeOps`、`RegularFileOps` 和 `SymlinkOps` 等 trait 分别描述文件系统、节点、目录、普通文件与符号链接的能力，供磁盘文件系统、伪文件系统和内存文件系统共同使用。
- **挂载、命名空间与生命周期管理**：`VfsDomain` 提供相互隔离的 VFS 实例边界；`MountNamespace` 和 `Mountpoint` 管理挂载树、挂载传播、只读限制、绑定挂载与卸载；`Location` 与 `PinnedLocation` 区分路径定位结果和钉住挂载资源的引用。
- **声明式内存文件系统**：`tree` 模块提供 `SimpleFs`、`DirSchema`、`SimpleDir`、`SimpleFile` 和 `SimpleSymlink`，支持静态条目与按需生成的节点，可用于伪文件系统、测试夹具和轻量目录视图。
- **共享的 VFS 错误模型**：`VfsResult` 与 `VfsError` 统一表达 `NotFound`、`NotADirectory`、`DirectoryNotEmpty`、`ReadOnlyFilesystem`、`CrossesDevices` 等失败，使调用方可以按 VFS 语义处理错误，而不必依赖具体后端类型。

## 快速开始

下面的示例以一个已经能够编译并链接 `ax-sync` 同步适配的宿主程序为前提。开始前请确认：

- 已有一个依赖 `axfs-ng-vfs` 的 `std` 可执行程序。`axfs-ng-vfs` 本身是 `no_std` + `alloc` 库；本示例只演示宿主内存文件系统，不涉及真实磁盘或内核挂载。
- 该程序已经接入可工作的 `ax-sync` 同步原语实现。本仓库的标准库测试配置可作参考：[`tests/std.rs`](./tests/std.rs#L18-L19) 通过 [`tests/support/host_sync.rs`](./tests/support/host_sync.rs) 接入宿主机夹具，相关特性和依赖见 [`Cargo.toml`](./Cargo.toml#L11-L32)。该夹具仅用于宿主机测试，不是组件的公开集成接口；真实 ArceOS 或其他内核环境应由对应适配层提供同步和中断实现，不能直接复用夹具中的占位中断逻辑。
- 在 TGOSKits 仓库中开发时，所使用的工具链、已安装组件和支持的目标由根目录的 [`rust-toolchain.toml`](../../../rust-toolchain.toml) 决定，不需要在项目中重复指定工具链版本。

### 使用方式

本节演示在满足上述条件的可执行程序中，使用 `SimpleFs` 创建一个只包含 `hello.txt` 的内存文件系统，再从根目录读取并打印文件内容，以便了解目录组织、路径查找和文件读取。

下面的 Rust 代码包含 `use` 声明和 `fn main`，是应用入口的主体。在已有宿主目标中，请用它替换原有的应用主逻辑和重复的导入，同时保留该目标原有的 `mod host_sync;` 等同步适配声明；不要用这段代码覆盖整个现有入口文件。如果没有现成的宿主可执行目标，需要先按前置条件准备好同步适配，不能直接跳过这一步运行示例。

```rust
use std::sync::Arc;

use axfs_ng_vfs::{
    VfsDomain, VfsResult,
    tree::{DirSchema, SimpleDir, SimpleFile, SimpleFs},
};

fn main() -> VfsResult<()> {
    let domain = VfsDomain::new();
    let filesystem = SimpleFs::new_with(&domain, "demo".into(), 1, |fs| {
        let mut root = DirSchema::new();
        root.add(
            "hello.txt",
            SimpleFile::new_regular(fs.clone(), || Ok("hello from axfs-ng-vfs")),
        );
        SimpleDir::new_maker(fs, Arc::new(root))
    });

    let root_entry = filesystem.root_dir();
    let root = root_entry.as_dir()?;
    let hello = root.lookup("hello.txt")?;
    let file = hello.as_file()?;

    let mut buffer = [0u8; 64];
    let bytes_read = file.read_at(&mut buffer, 0)?;
    let content = std::str::from_utf8(&buffer[..bytes_read]).unwrap();
    println!("{content}");

    Ok(())
}
```

如果该示例的目标就是可执行包的默认二进制目标，先确认当前终端位于可执行包的根目录，也就是能够看到该包 `Cargo.toml` 的位置，然后执行：

```bash
cargo run
```

如果示例位于单独命名的二进制目标中，请将下面命令里的 `<目标名>` 替换为实际的二进制目标名称：

```bash
cargo run --bin <目标名>
```

运行过程如下：

1. `VfsDomain::new()` 创建一个独立的 VFS 实例。
2. `SimpleFs::new_with()` 通过 `DirSchema` 注册根目录和 `hello.txt`，文件内容由闭包提上供。
3. 从根目录依次调用 `lookup("hello.txt")` 和 `as_file()`，再通过 `read_at()` 从偏移量 `0` 开始读取文件。
4. 将实际读取的字节转换为 UTF-8 字符串并打印。

Cargo 会输出编译进度和错误信息；程序正常运行时，标准输出为：

```text
hello from axfs-ng-vfs
```

进程应以状态码 `0` 退出。

### 文档

- [API 文档](https://docs.rs/axfs-ng-vfs)：公开模块、类型、trait 与各操作返回值的完整参考，适合查阅函数签名、参数含义和错误语义。
- [`tree` 模块源码](./src/tree/mod.rs)：声明式内存文件系统及目录、文件和符号链接的实现入口；需要了解 `SimpleFs`、`DirSchema` 等类型如何组合时，可从这里开始阅读。
- [变更记录](./CHANGELOG.md)：按版本记录新增、修复等接口和行为变化；升级依赖或核对文档与已发布版本的差异时，可先查阅这里的条目。

## 许可证

本软件包依据 [Cargo.toml](./Cargo.toml) 中的许可声明，以 Apache License 2.0 发布，完整条款见 [LICENSE](./LICENSE)。
