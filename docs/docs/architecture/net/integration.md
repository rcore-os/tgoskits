---
sidebar_position: 11
sidebar_label: "系统集成"
---

# 系统集成

Starry 将 Linux 调用中的任务、文件描述符和用户地址转换成运行时能处理的对象。网络空间和请求提交者的地址空间各自决定不同的访问范围。

## 1. 系统调用边界

`kernels/starry/src/namespace/net.rs` 管理网络空间身份，`file/io_uring/network.rs` 保存异步请求所需的文件和任务引用。

### 1.1 网络命名空间

根空间使用含硬件设备的运行时。`NetNamespace::create` 新建独立的 `NetworkNamespace`，初始只有未启用的回环接口。进入新空间后要先启用回环才能测试本地通信。原有套接字继续引用创建时的空间。

### 1.2 异步网络操作

`io_uring` 的 `Request` 保存 `Arc<Socket>`、提交任务弱引用和 SQE。重试使用原套接字，避免描述符被复用后操作另一文件。接收与接受连接等待可读，发送与连接等待可写，同时关注错误和挂断。选择缓冲区时，`Group::front` 对空队列或空环返回 `ENOBUFS`。
