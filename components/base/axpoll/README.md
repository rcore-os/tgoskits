<h1 align="center">axpoll</h1>

<p align="center">Scheduler-independent typed I/O readiness contracts</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/axpoll.svg)](https://crates.io/crates/axpoll)
[![Docs.rs](https://docs.rs/axpoll/badge.svg)](https://docs.rs/axpoll)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

English | [中文](README_CN.md)

# Readiness queries and subscriptions

`axpoll` is a `no_std` + `alloc` library. A `Readiness` implementation registers
stable sources **before** inspecting the state it owns. `readiness()` is a
snapshot; `Query::observe` additionally collects cancellable subscriptions.
Keep the returned leases until the wait or watch ends. Check `Query::finish`
and release partial registrations on failure. Always revalidate a notification:
it is not evidence that an operation will still succeed.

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

A `Source` notifies shared observers, competing observers and direct consumers
with separate budgets. Publish state first, drop producer locks, then notify in
task or deferred context. Do not dispatch callbacks in hard IRQ context. The
runtime supplies `ax-sync` lock providers, parking and clocks. `mux::ReadyQueue`
holds candidate identities, not file references or cached results.

See the [design and migration notes](../../../docs/design/axpoll-linux-waitqueue.md).
