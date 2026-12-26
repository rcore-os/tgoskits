# ESP32-S31 打包

`pack.py` 由板级预设的 `AXBUILD_POST_BUILD` 在构建后自动执行：

| 环境 | 来源 | 含义 |
|---|---|---|
| `AXBUILD_POST_BUILD_ELF` | axbuild | 构建产出的 ELF |
| `AXBUILD_POST_BUILD_TARGET_DIR` | axbuild | cargo target 目录 |
| `ESP32S31_PARTITION_SIZE` | 预设 | `linux` 分区大小（字节） |
| `ESP32S31_OUT_SUBDIR` | 预设 | 未设置 `ESP32S31_OUT_DIR` 时的子目录，默认 `esp32s31`；`esp32s31` 预设为 `esp32s31-arceos` |
| `ESP32S31_OUT_DIR` | 可选 | 显式输出目录，覆盖 `<target>/<ESP32S31_OUT_SUBDIR>` |

产物：

- `Image`：objcopy 生成的 RISC-V 镜像，校验入口、magic、span 与分区容量；
- `linux.size`：4096 字节，末 12 字节为 `{0x455A4953, image_size, crc32}`。

清单必须最后写入 `linux` 分区末扇区；写入地址打印在脚本输出中。
