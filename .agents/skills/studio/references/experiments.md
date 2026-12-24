## 发现测试与创建实验

先使用当前 OS 的真实入口和 `--help`。已有测例优先通过对应系统的测试列表发现，例如 `cargo xtask arceos test qemu --list`。需要模板时使用系统的 `config ls` 和配置查看命令核对实际字段。

新实验必须从选定的基础配置生成独立目录。按需选用以下命令。

```sh
cargo xtask experiment templates --os arceos
cargo xtask experiment create NAME --os arceos --preset qemu-aarch64
cargo xtask experiment clone NAME NEW_NAME
cargo xtask experiment list
cargo xtask experiment show NAME
```

运行实验使用 `cargo xtask experiment run NAME`。

只编辑 `.tgos/experiments/NAME/` 中属于该实验的文件。运行前检查展开后的配置、目标、架构和测试选择。不得为了实验改写项目原始 TOML、全局 ostool 配置或其他实验目录。运行记录在 `.tgos/runs/<id>/`，以 `run.json` 核对实际命令、来源、时间和退出状态。向用户返回工作区对应的运行引用，而不是把推测结果当作通过。

## 应用实验

通过 `cargo xtask starry app list --kind qemu` 和实际案例文件确定应用、启动方式、依赖和成功标记。优先使用用户指定目标或工作区已有的匹配实验。演示程序未指定架构时选择本机已具备模拟器、工具链和镜像的兼容架构，优先宿主同架构，并说明选择。只有选择改变开发目标、无法判断具体案例或会占用真实硬件时才需要补问。

例如当前 StarryOS 的 Rust Hello World 对应 `qemu/rust-hello`。下列命令仅准备实验，不运行客户机。

```sh
"$studio" experiment create starry-hello --os starry --app qemu/rust-hello --arch x86_64
"$studio" experiment show starry-hello
```

配置完成后，检查总览和实验列表中的入口。若用户希望运行，继续执行受管启动并核对案例本身的成功条件。此例应看到客体执行 `/usr/bin/rust-hello`、输出 `TEST PASSED` 且进程正常退出。运行结束后可以在实验列表重跑。自动检查已结束时不要宣称 Shell 仍在线。
