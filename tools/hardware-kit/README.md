# TGOS Studio 硬件适配与复测

## 1. 开发环境

在 Linux 的 TGOSKits 根目录运行。准备项目固定工具链、x86_64 QEMU、StarryOS 的 [Qt 图形应用依赖](../../apps/starry/qt-calc/README.md) 和 Python 3.9 以上版本。交互操作需要包含 [Studio 服务](https://github.com/drivercraft/ostool/issues/228) 的 ostool CLI。先在配套 ostool 分支执行 `cargo build --locked -p ostool --bin ostool`，将其 `target/debug` 放到 PATH 最前面。

### 1.1 检查环境与计划

`doctor` 检查运行中的服务能力。纯构建不要求服务在线。`inspect` 读取当前预设和板测配置，显示现有 UVC 支持，不推断实际接入的设备已经能工作。

```sh
python3 -m venv target/hardware-venv
. target/hardware-venv/bin/activate
python3 -m pip install -r tools/hardware-kit/requirements.txt
cargo xtask hardware doctor --json
cargo xtask hardware inspect --preset orangepi-5-plus --json
cargo xtask hardware plan check tools/hardware-kit/examples/opi-usb.json
python3 tools/hardware-kit/check.py
```

`check.py` 校验 [计划格式](spec/plan.schema.json)、引用及依赖环。合法计划可以包含阻塞步骤。缺少型号、协议或回环夹具时保留未知。运行入口只接受明确选择的交互配置，计划文字不会拼接到命令中。

## 2. 图形交互

`cargo xtask studio` 将当前工作区登记到本机服务并打印一次性配对码。在浏览器打开 `http://127.0.0.1:7840/`，远程使用时先执行 `ssh -N -L 127.0.0.1:7840:127.0.0.1:7840 linux-dev`。请勿将配对码写入项目日志或录屏。

### 2.1 启动和接管

使用下列命令提交一次运行。构建记录和复测输入保存在 `target/hardware/runs/RUN_ID`，其中根盘会占用数 GiB。返回的 `run_id` 关联工作区构建和报告，`job_id` 对应 ostool 的实际运行。两者都不代表验收成功。

```sh
cargo xtask studio
cargo xtask hardware run --plan tools/hardware-kit/examples/qemu-input.json \
  --profile qt-calc-interactive --detach --json
```

等待串口出现 `QT_CALC_INTERACTIVE_READY` 后接管。用鼠标点击 7 和乘号，键盘输入 8 并回车，观察客户机显示的 56 和串口事件，再交还控制。刷新页面后仍可选择原作业。交互用例使用 [Qt Quick 测试程序](../../apps/starry/qt-calc/Input.qml)，原版 Qalculate 启动测试仍由 `cargo xtask starry app qemu -t qt-calc --arch x86_64` 执行。

### 2.2 隔离复测与证据

`replay.py` 校验保留的 ELF、根盘和启动请求摘要，在新作业中用独立磁盘重放输入。只有客体鼠标与键盘事件顺序正确、结果为 56、没有人工接管且清理成功，才生成 `replay.json`。复测通过主动取消结束保活，作业终态为 canceled。手动运行需在工作台单独停止。

```sh
cargo xtask hardware report RUN_ID --json
cargo xtask hardware replay RUN_ID --json
```

服务重启后不能再附着原作业。保留项目目录和服务目录下 `runs/JOB_ID` 的日志供核查。运行报告仅覆盖该 QEMU 配置，不证明实板、未知外设或新体系结构通过。
