# liburing 缓冲区环映射生命周期

[src/buf-ring-put.c](src/buf-ring-put.c) 逐字取自 [liburing 2.15](https://github.com/axboe/liburing/blob/d41bf9220ec39277ff235379e9089d9e0fd6c2a5/test/buf-ring-put.c)，SHA256 为 `6f855bf4e337023dcbc312fc2f8e29810330d634777e59aef905dc041951528a`。许可证见 [LICENSE](LICENSE)。

交叉编译工具链没有 liburing 库，部分 Linux 头文件也早于缓冲区环接口。两个本地头文件仅提供本例使用的四个函数、结构体和退出码。建环时省略本例从未访问的 SQ、CQ 和 SQE 映射，实际调用 io_uring_setup、io_uring_register 和 close。上游代码自行执行十次 mmap，注销后反复写入旧映射。保留上游的失败码 1 和跳过码 77，只有 0 表示通过。

在仓库根目录运行 `cargo xtask starry test qemu --arch x86_64 -c qemu/system/liburing-buf-ring-put`。本例不验证描述符消费和数据传输，这两项由同组的 uring-network 检查。
