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

板级 `linux` 分区从厂商 4 MiB 扩展为 6 MiB，`rootfs` 与 `data` 随之后移：

| 分区 | 偏移 | 大小 |
|---|---|---|
| nvs | `0x9000` | 24 KiB |
| phy_init | `0xF000` | 4 KiB |
| opensbi | `0x10000` | 256 KiB |
| factory（loader） | `0x50000` | 1792 KiB |
| linux | `0x210000` | 6 MiB |
| linux manifest | `0x80F000` | 分区末 4 KiB |
| rootfs | `0x810000` | 7 MiB |
| data | `0xF10000` | 960 KiB |

`partition-table.bin` 为 ESP-IDF 二进制格式（3072 字节，条目后的 MD5 条目为
`0xEBEB + 14×0xFF + md5(前 7 项)`，其余填充 `0xFF`），由 `partition-table.csv` 生成；写入偏移 `0x8000`。

`partition-table.csv` 是分区布局的唯一来源：`layout.py` 从该 CSV 导出偏移、分区大小与
清单大小，供 `pack.py`、`board-test.py` 与 `extract-userland.sh` 共用。

分区表变化后，厂商 `rootfs.squashfs` 必须移动到 `0x810000`；`data` 分区首次启动会重新格式化。

重新生成：

```bash
python3 - <<'PY'
import hashlib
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
buf += b"\xEB\xEB" + b"\xff" * 14 + hashlib.md5(buf).digest()
buf += b"\xff" * (0xC00 - len(buf))
open("scripts/esp32s31/partition-table.bin", "wb").write(buf)
PY
```

## 刷写（espflash）

```bash
PORT=/dev/ttyUSB0
FLASH=~/.cargo/bin/espflash

$FLASH write-bin -c esp32s31 -p $PORT -B 921600 0x8000   partition-table.bin
$FLASH write-bin -c esp32s31 -p $PORT -B 921600 0x810000 rootfs.squashfs
$FLASH write-bin -c esp32s31 -p $PORT -B 921600 0x210000 Image
$FLASH write-bin -c esp32s31 -p $PORT -B 921600 0x80F000 linux.size   # 最后写入
```

仅更新内核时只写 `Image`（`0x210000`）与清单（`0x80F000`），清单最后写。

## pack.py（构建后打包）


`pack.py` 由板级预设的 `AXBUILD_POST_BUILD` 在构建后自动执行：

| 环境 | 来源 | 含义 |
|---|---|---|
| `AXBUILD_POST_BUILD_ELF` | axbuild | 构建产出的 ELF |
| `AXBUILD_POST_BUILD_TARGET_DIR` | axbuild | cargo target 目录 |
| `ESP32S31_PARTITION_SIZE` | 可选环境变量 | 覆盖 `linux` 分区大小（字节），默认取 `partition-table.csv` 的 `0x600000` |
| `ESP32S31_OUT_SUBDIR` | 预设 | 未设置 `ESP32S31_OUT_DIR` 时的子目录，默认 `esp32s31`；`esp32s31` 预设为 `esp32s31-arceos` |
| `ESP32S31_OUT_DIR` | 可选 | 显式输出目录，覆盖 `<target>/<ESP32S31_OUT_SUBDIR>` |

产物：

- `Image`：objcopy 生成的 RISC-V 镜像，校验入口、magic、span 与分区容量；
- `linux.size`：4096 字节，末 12 字节为 `{0x455A4953, image_size, crc32}`。

清单必须最后写入 `linux` 分区末扇区；写入地址打印在脚本输出中。

## ext2 根文件系统（flash 窗口）

板级 Starry 从 ESP-Hosted 的 flash 窗口只读挂载 `rootfs` 分区中的 ext2：

- `ax-driver` 的 ESP32-S31 flash 窗口驱动在根 compatible 匹配本板后读取 `0x2f050000`
  的 ESP-Hosted 共享块，校验共享块 magic、窗口地址/大小与 ext2 superblock magic；
  DTB 不描述该窗口；
- `axruntime` 通过 `ax-driver` 的通用板级启动根镜像 hook 取得该只读窗口并只读挂载 ext2；
- 块设备声明为只读，root 通过 `/chosen/bootargs = "ro"` 只读挂载；
- 窗口或 ext2 校验失败时保留内置 initramfs root，不会 panic。

生成 rootfs：

```bash
# 从原厂 squashfs / 整片 flash 提取 busybox 与 libc
./scripts/esp32s31/extract-userland.sh rootfs.squashfs 0 out/userland
# 或从整片镜像的 rootfs 分区（本仓库布局为 0x810000）提取
./scripts/esp32s31/extract-userland.sh flash.bin 0x810000 out/userland

./scripts/esp32s31/make-ext2-rootfs.sh out/userland out/rootfs.ext2 0x200000
```

依赖 `unsquashfs`（squashfs-tools）、`mke2fs/e2fsck`（e2fsprogs）与 `fakeroot`。
镜像默认 2 MiB，最大 8 MiB；文件属主在 `fakeroot` 下置为 root。

脚本生成的镜像包含 `/init` 脚本：导出 `HOME`、`PATH` 与固定提示符 `PS1='~ # '`，
输出 `STARRY_RV32_BOARD_INIT_PASSED` 后 `exec /bin/sh`，使板级启动进入可交互的
动态 BusyBox shell。传入第四个参数 `EXTRA` 目录时可追加或覆盖文件。

烧写 rootfs 分区：

```bash
espflash write-bin -c esp32s31 -p PORT -B 921600 0x810000 out/rootfs.ext2
```

不需要重新烧写内核；`/dev/console` 仍由 UART0 `ttyS0` 提供，输出走 HAL console，
输入走 UART0 RX IRQ；不注册独立的 ESP32 UART runtime controller。

## board-test.py（板级自动化验证）

`board-test.py` 在连接于 `/dev/ttyUSB0` 的 ESP32-S31 实板上执行端到端验证：

1. 可选执行 `cargo xtask starry build --preset esp32s31`；
2. 首次烧写前校验串口可打开、波特率可解析、`espflash` 可执行、日志路径可写；
3. 校验 `Image` 的 RISC-V 头 magic、span、载荷上限（`<= 0x600000 - 4096`，即分区减去
   4 KiB 清单），以及 `linux.size` 恰好 4096 字节、magic、镜像大小与 CRC32；任一失败在烧写前拒绝；
4. 按顺序烧写分区表（可选）、rootfs（可选）、`Image`（`0x210000`）、
   清单 `linux.size`（`0x80F000`，最后写入）；
5. 通过 CP210x 的 DTR/RTS 线复位进入正常启动，捕获 115200 8N1 串口日志；
6. 检查 StarryOS RV32 banner、内核初始化日志、内置 initramfs、ext2 只读根挂载
   与用户态 init 标记 `STARRY_RV32_BOARD_INIT_PASSED`；
7. 交互执行 `echo`，循环采样 `cat /proc/uptime` 直到跨过 32 位 tick 回绕
   `13.42 s`（首采样早于回绕时显式断言首采样 `< 13.42 s`、末采样 `> 13.42 s`；
   慢启动已在回绕之后时断言 uptime 继续单调前进，均带超时），再执行
   `uname -a` 与稳定标记，确认 CLIC timer、动态用户态与 shell 持续可用；
8. 扫描日志中的 panic、未知 trap、未路由 CLIC 输入、init 查找失败与
   `RuntimeFailure(4)`，把完整串口日志写入 `target/esp32s31-starry/board-test.log`。

完整板测流程（首次从厂商分区布局切换时烧写分区表）：

```bash
cargo xtask starry build --preset esp32s31
./scripts/esp32s31/extract-userland.sh <squashfs-or-flash> [offset] out/userland
./scripts/esp32s31/make-ext2-rootfs.sh out/userland out/rootfs.ext2 0x200000
python3 scripts/esp32s31/board-test.py \
    --partition-table scripts/esp32s31/partition-table.bin \
    --rootfs out/rootfs.ext2
```

或先用 `espflash` 单独写入分区表：

```bash
espflash write-bin -c esp32s31 -p /dev/ttyUSB0 -B 921600 0x8000 \
    scripts/esp32s31/partition-table.bin
```

分区表已写入后只更新 rootfs/内核：

```bash
python3 scripts/esp32s31/board-test.py --rootfs out/rootfs.ext2
```

只更新内核并复用板上已有 rootfs：

```bash
python3 scripts/esp32s31/board-test.py
```

不烧写、仅复位并校验当前镜像：

```bash
python3 scripts/esp32s31/board-test.py --no-flash
```
