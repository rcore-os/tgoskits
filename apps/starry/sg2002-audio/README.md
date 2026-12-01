# SG2002 录音诊断

`sg2002-audio-check` 使用 Linux ALSA ioctl 检查板载 S16_LE 单声道采集。StarryOS 的 `starry-kernel/sg2002-audio` 功能启用 ADC、I²S 和循环 DMA。该诊断及 ALSA 结构布局沿用 uranox 在 #2497 中的工作。 [#2497](https://github.com/rcore-os/tgoskits/pull/2497)

`--board` 连续检查 16 kHz 和 48 kHz。每档覆盖 control 发现、参数约束、DMA 环回绕、阻塞与非阻塞切换、信号中断、参数变更唤醒、溢出恢复以及最后一个 `dup`/`fork` 引用释放。两档均成功才输出 `SG2002_AUDIO_BOTH_RATES_PASSED`。

`controlC0` 提供声卡和 PCM 设备查询。当前驱动接口公开 PCM 流，控制元素列表为空。

## 会话文件运行

两个板型共用 `board-sg2002/audio` 选择器和同一诊断程序。设置运行环境的 `STARRY_WIFI_SSID` 与 `STARRY_WIFI_PASSWORD` 后，运行器会构建 C 程序，并通过板卡会话 HTTP 服务传输。缺少所需环境变量时，测试记录为跳过。

```sh
cargo xtask starry test board --board aka-00-sg2002 -c board-sg2002/audio
cargo xtask starry test board --board licheerv-nano-sg2002 -c board-sg2002/audio
```

## 通过 U-Boot FIT 运行

缺少板端 Wi-Fi 时，可用板卡运行器已有的 FIT initramfs 路径启动同一诊断。脚本需要 `riscv64-linux-musl-gcc` 和 `cpio`，可用 `SG2002_AUDIO_CC` 指定其他支持静态链接的 RISC-V64 Linux 编译器。RAM 根文件系统中的 PID 1 启动诊断子进程，并通过 `/dev/kmsg` 或继承的串口输出启动和结果标记。PID 1 在回收子进程后继续运行，板卡运行器从串口判定结果。

```sh
output_dir=target/sg2002-audio-initramfs
bash apps/starry/sg2002-audio/prepare-board-initramfs.sh "$output_dir"
build_config=test-suit/starryos/board/sg2002/audio/build-riscv64gc-unknown-none-elf.toml
cargo xtask starry board -c "$build_config" --board-config "$output_dir/board-aka-00-sg2002.toml"
cargo xtask starry board -c "$build_config" --board-config "$output_dir/board-licheerv-nano-sg2002.toml"
```

## 使用 `arecord` 录音

已有 `alsa-utils` 的板卡根文件系统可用以下命令验证 alsa-lib 协商和 WAV 输出。试听录音可检查实际麦克风信号。

```sh
arecord -D hw:0,0 -c 1 -f S16_LE -r 16000 -d 5 -t wav mic-16k.wav
arecord -D hw:0,0 -c 1 -f S16_LE -r 48000 -d 5 -t wav mic-48k.wav
```

宿主运行 `sg2002-audio-check --abi-check` 可与 Linux C 头文件核对 LP64 布局。单档定向诊断可用 `--lifecycle`、`--blocking`、`--drain` 或 `--geometry`，后接 `16000` 或 `48000`。
