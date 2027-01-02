# BST A1000B FADA 启动镜像

此目录保存 U-Boot FIT 镜像描述，设备树位于 [`hardware`](../hardware)。取得该板卡可用的 ArceOS 原始二进制后，在本目录执行：

```bash
gzip -9 -c /path/to/arceos.bin > arceos-fada.bin.gz
mkimage -f bsta1000b-fada-arceos.its arceos-fada.itb
```

`arceos-fada.itb` 包含压缩的内核与设备树。内核加载地址和执行入口均由镜像描述设为 `0x81000000`。
