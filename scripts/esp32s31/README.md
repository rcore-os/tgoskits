# ESP32-S31 板级资源

## initramfs.cpio

板级 StarryOS 的内置 initramfs（newc 格式），内容：

| 路径 | 内容 |
|---|---|
| `init` | 静态 ELF32 init，取自 `test-suit/starryos/qemu/standard/rv32-initramfs/root/init`，模式 `0755` |

由 `someboot` 的 `SOMEBOOT_BUILTIN_INITRAMFS` 嵌入镜像；板级预设引用本文件。
`init` 为静态 `ET_EXEC`，满足 RV32 无重定位约束。

重新生成：

```bash
python3 - <<'PY'
data = open("test-suit/starryos/qemu/standard/rv32-initramfs/root/init", "rb").read()

def entry(name, data, mode=0o100755, ino=1):
    name_bytes = name.encode() + b"\0"
    fields = [ino, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name_bytes), 0]
    out = bytearray(b"070701" + b"".join(f"{v:08x}".encode() for v in fields) + name_bytes)
    out += b"\0" * ((4 - len(out) % 4) % 4)
    out += data
    out += b"\0" * ((4 - len(out) % 4) % 4)
    return out

buf = entry("init", data)
buf += entry("TRAILER!!!", b"", mode=0, ino=0)
open("scripts/esp32s31/initramfs.cpio", "wb").write(buf)
PY
```

## partition-table.csv / partition-table.bin

板级 `linux` 分区从厂商 4 MiB 扩展为 5 MiB，`rootfs` 与 `data` 随之后移：

| 分区 | 偏移 | 大小 |
|---|---|---|
| nvs | `0x9000` | 24 KiB |
| phy_init | `0xF000` | 4 KiB |
| opensbi | `0x10000` | 256 KiB |
| factory（loader） | `0x50000` | 1792 KiB |
| linux | `0x210000` | 5 MiB |
| linux manifest | `0x70F000` | 分区末 4 KiB |
| rootfs | `0x710000` | 8 MiB |
| data | `0xF10000` | 960 KiB |

`partition-table.bin` 为 ESP-IDF 二进制格式（3072 字节，条目后 `0xEBEB` 结束标记，其余 `0xFF`），
由 `partition-table.csv` 生成；写入偏移 `0x8000`。

分区表变化后，厂商 `rootfs.squashfs` 必须移动到 `0x710000`；`data` 分区首次启动会重新格式化。

重新生成：

```bash
python3 - <<'PY'
import struct
rows = []
for line in open("scripts/esp32s31/partition-table.csv"):
    line = line.split("#", 1)[0].strip()
    if not line:
        continue
    name, ptype, subtype, off, size, *_ = [x.strip() for x in line.split(",")]
    t = {"app": 0, "data": 1}[ptype]
    sub = int(subtype, 16) if subtype.startswith("0x") else {"nvs": 2, "phy": 1, "factory": 0}[subtype]
    rows.append((name, t, sub, int(off, 16), int(size, 16)))
buf = bytearray()
for name, t, sub, off, size in rows:
    buf += struct.pack("<HBBII", 0x50AA, t, sub, off, size)
    buf += name.encode() + b"\0" * (16 - len(name)) + struct.pack("<I", 0)
buf += b"\xEB\xEB" + b"\xff" * 30
buf += b"\xff" * (0xC00 - len(buf))
open("scripts/esp32s31/partition-table.bin", "wb").write(buf)
PY
```

## 刷写（espflash）

```bash
PORT=/dev/ttyUSB0
FLASH=~/.cargo/bin/espflash

$FLASH write-bin -c esp32s31 -p $PORT -B 921600 0x8000   partition-table.bin
$FLASH write-bin -c esp32s31 -p $PORT -B 921600 0x710000 rootfs.squashfs
$FLASH write-bin -c esp32s31 -p $PORT -B 921600 0x210000 Image
$FLASH write-bin -c esp32s31 -p $PORT -B 921600 0x70F000 linux.size   # 最后写入
```

仅更新内核时只写 `Image`（`0x210000`）与清单（`0x70F000`），清单最后写。

## pack.py（构建后打包）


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

## ext2 根文件系统（flash 窗口）

板级 Starry 从 ESP-Hosted 的 flash 窗口只读挂载 `rootfs` 分区中的 ext2：

- 板级 DTB 增加 `espressif,esp32s31-flash` 节点；`ax-driver` 在 FDT 探测时读取
  `0x2f050000` 的共享块，校验 magic、窗口地址/大小与 ext2 superblock magic；
- 块设备声明为只读，root 通过 `/chosen/bootargs = "ro"` 只读挂载；
- 窗口或 ext2 校验失败时返回 `NotMatch`，继续使用内置 initramfs root，不会 panic。

生成 rootfs：

```bash
# 从原厂 squashfs / 整片 flash 提取 busybox 与 libc
./scripts/esp32s31/extract-userland.sh rootfs.squashfs 0 out/userland
# 或从整片镜像的 rootfs 分区（本仓库布局为 0x710000）提取
./scripts/esp32s31/extract-userland.sh flash.bin 0x710000 out/userland

./scripts/esp32s31/make-ext2-rootfs.sh out/userland out/rootfs.ext2 0x200000
```

依赖 `unsquashfs`（squashfs-tools）、`mke2fs/e2fsck`（e2fsprogs）与 `fakeroot`。
镜像默认 2 MiB，最大 8 MiB；文件属主在 `fakeroot` 下置为 root。

烧写 rootfs 分区：

```bash
espflash write-bin -c esp32s31 -p PORT -B 921600 0x710000 out/rootfs.ext2
```

不需要重新烧写内核；`/dev/console` 仍由 UART0 `ttyS0` 提供。
