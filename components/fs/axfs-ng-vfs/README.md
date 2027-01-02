<h1 align="center">axfs-ng-vfs</h1>

<p align="center">Virtual filesystem layer for ArceOS</p>

<p align="center">
  <a href="https://crates.io/crates/axfs-ng-vfs"><img src="https://img.shields.io/crates/v/axfs-ng-vfs.svg" alt="crates.io"></a>
  <a href="https://docs.rs/axfs-ng-vfs"><img src="https://img.shields.io/docsrs/axfs-ng-vfs" alt="docs"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/edition-2024-orange.svg" alt="edition"></a>
  <a href="./LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="license"></a>
</p>

English | [简体中文](README_CN.md)

## Overview

`axfs-ng-vfs` is the virtual filesystem foundation component of TGOSKits. It decouples concrete filesystem backends from operating system adaptation layers such as ArceOS. In a `no_std` + `alloc` environment, it provides filesystem registration, a mount namespace, directory entry and node operations, path handling, and unified error semantics.

- **Unified backend interface**: traits such as `FilesystemOps`, `NodeOps`, `DirNodeOps`, `RegularFileOps`, and `SymlinkOps` describe the capabilities of filesystems, nodes, directories, regular files, and symbolic links, respectively, and are shared by disk-backed filesystems, pseudo filesystems, and in-memory filesystems.
- **Mount, namespace, and lifetime management**: `VfsDomain` provides boundaries between isolated VFS instances; `MountNamespace` and `Mountpoint` manage the mount tree, mount propagation, read-only restrictions, bind mounts, and unmounting; `Location` and `PinnedLocation` distinguish path resolution results from references that pin mounted resources.
- **Declarative in-memory filesystem**: the `tree` module provides `SimpleFs`, `DirSchema`, `SimpleDir`, `SimpleFile`, and `SimpleSymlink`. It supports static entries and nodes generated on demand, and can be used for pseudo filesystems, test fixtures, and lightweight directory views.
- **Shared VFS error model**: `VfsResult` and `VfsError` uniformly represent failures such as `NotFound`, `NotADirectory`, `DirectoryNotEmpty`, `ReadOnlyFilesystem`, and `CrossesDevices`, allowing callers to handle errors according to VFS semantics without depending on a concrete backend type.

## Quick Start

The example below assumes a host program that can already compile and link the `ax-sync` synchronization adaptation. Before you begin, make sure that:

- You already have a `std` executable that depends on `axfs-ng-vfs`. `axfs-ng-vfs` itself is a `no_std` + `alloc` library; this example only demonstrates an in-memory filesystem on the host and does not involve real disks or kernel mounts.
- The program already integrates a working implementation of `ax-sync` synchronization primitives. The repository's standard library test configuration can serve as a reference: [`tests/std.rs`](./tests/std.rs#L18-L19) integrates the host fixture through [`tests/support/host_sync.rs`](./tests/support/host_sync.rs), and the relevant features and dependencies are listed in [`Cargo.toml`](./Cargo.toml#L11-L32). This fixture is only for host tests and is not a public integration interface of the component; real ArceOS or other kernel environments must provide synchronization and interrupt implementations through the corresponding adaptation layer and cannot directly reuse the placeholder interrupt logic in the fixture.
- When developing in the TGOSKits repository, the toolchain, installed components, and supported targets in use are determined by [`rust-toolchain.toml`](../../../rust-toolchain.toml) at the repository root. There is no need to specify a toolchain version again in the project.

### Usage

This section demonstrates how to use `SimpleFs` to create an in-memory filesystem containing only `hello.txt` in an executable that meets the prerequisites above, then read and print the file contents from the root directory, so that you can learn how directory organization, path lookup, and file reading work.

The Rust code below includes the `use` declarations and `fn main` and is the body of an application entry point. In an existing host target, use it to replace the existing application main logic and duplicate imports, while retaining the target's existing synchronization adaptation declarations such as `mod host_sync;`. Do not overwrite the entire existing entry-point file with this code. If you do not have an existing host executable target, prepare the synchronization adaptation according to the prerequisites first; you cannot skip that step and run the example directly.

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

If the example is the default binary target of the executable package, first make sure that the current terminal is at the root of the executable package, where the package's `Cargo.toml` is visible, and then run:

```bash
cargo run
```

If the example is in a separately named binary target, replace `<target-name>` in the command below with the actual binary target name:

```bash
cargo run --bin <target-name>
```

The program runs as follows:

1. `VfsDomain::new()` creates an independent VFS instance.
2. `SimpleFs::new_with()` registers the root directory and `hello.txt` through `DirSchema`, with the file contents supplied by a closure.
3. Starting from the root directory, call `lookup("hello.txt")` and then `as_file()`, and then use `read_at()` to read the file starting at offset `0`.
4. Convert the bytes actually read into a UTF-8 string and print it.

Cargo prints build progress and error messages. When the program runs normally, its standard output is:

```text
hello from axfs-ng-vfs
```

The process should exit with status code `0`.

### Documentation

- [API documentation](https://docs.rs/axfs-ng-vfs): a complete reference for public modules, types, traits, and the return values of each operation; suitable for looking up function signatures, parameter meanings, and error semantics.
- [`tree` module source](./src/tree/mod.rs): the entry point for the declarative in-memory filesystem and the implementations of directories, files, and symbolic links; start here if you need to understand how types such as `SimpleFs` and `DirSchema` fit together.
- [Changelog](./CHANGELOG.md): records interface and behavior changes, such as additions and fixes, by version; when upgrading dependencies or checking differences between the documentation and a published version, consult the entries here first.

## License

This package is distributed under the Apache License 2.0 in accordance with the license declaration in [Cargo.toml](./Cargo.toml). See [LICENSE](./LICENSE) for the full terms.
