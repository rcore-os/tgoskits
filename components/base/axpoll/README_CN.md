<h1 align="center">axpoll</h1>

<p align="center">与调度器无关的类型化 I/O readiness 契约</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/axpoll.svg)](https://crates.io/crates/axpoll)
[![Docs.rs](https://docs.rs/axpoll/badge.svg)](https://docs.rs/axpoll)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

[English](README.md) | 中文

# 查询与订阅

`axpoll` 使用 `no_std` 和 `alloc`。文件先通过 `Readiness` 登记稳定的源，再读取自己维护的状态。
`readiness()` 只取快照，`Query::observe` 还会收集订阅。保留订阅直到等待或监听结束，
检查 `Query::finish`，失败时释放已经登记的部分。通知只表示值得重查，不保证资源仍可用。

```rust
use axpoll::{IoEvents, Query, Readiness, Source};
use core::sync::atomic::{AtomicBool, Ordering};

struct Input {
    changed: Source,
    available: AtomicBool,
}

impl Readiness for Input {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        q.watch(&self.changed, IoEvents::IN);
        if self.available.load(Ordering::Acquire) {
            IoEvents::IN
        } else {
            IoEvents::empty()
        }
    }
}

impl Input {
    fn publish(&self) {
        self.available.store(true, Ordering::Release);
        self.changed.notify(IoEvents::IN);
    }
}
```

`Source` 分别处理共享观察、竞争观察和直接消费，三者不抢同一个名额。
生产者先发布状态，释放资源锁，再在任务或延后执行的上下文中通知。硬中断不执行订阅回调。
运行时提供 `ax-sync` 锁后端、线程阻塞和时钟。`mux::ReadyQueue` 存候选身份，
不存文件引用或可直接返回的事件。

详见[设计和迁移说明](../../../docs/design/axpoll-linux-waitqueue.md)。
