# Raspberry Pi 4 串口加载与调试

链式加载器提供串口传输所需的 `kernel8.img`。ArceOS 镜像由支持该板卡的外部平台工程构建。

1. 在本目录执行 `make -C chainloader BSP=rpi4`，将生成的 `chainloader/kernel8.img` 和板卡对应的固件、设备树一同放入启动介质。
2. 将外部平台工程构建的原始镜像复制到 `chainloader/payload.bin`。
3. 执行 `make -C chainloader chainboot DEV_SERIAL=/dev/ttyUSB0 CHAINBOOT_DEMO_PAYLOAD=payload.bin`，等待串口连接后启动板卡。Linux 上该命令使用容器运行串口传输程序。

用 `JTAG=y` 构建链式加载器可启用 JTAG 调试流程。接线、OpenOCD 配置和 GDB 操作见 [JTAG 调试记录](jtag-debug.md)，加载器细节见[链式加载器说明](chainloader/README.CN.md)。
