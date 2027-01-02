# ax-sync public contract fixture

运行脚本先在主工作区检查可移植接口，再用独立 Cargo 工作区验证公开 API。
首次运行前用 `rustup target add riscv32imac-unknown-none-elf` 安装交叉编译目标。
脚本仅检查该目标上的组件，不启动 RV32 内核。

只验证 DMA 时，在仓库根目录运行 `bash tools/ci/ax-sync-contract/run.sh --dma-only`。
`dma-consumer` 只直接依赖 `dma-api`。默认配置不引入 `ax-sync`，直接读写描述符；
打开 `pool` 后只从 `dma_api::sync` 接入 `SpinOps`、`ContextOps`，实际验证固定池
耗尽、归还、复用和上下文恢复。反例分别检查缺失和重复的绑定符号，以及
`bool`、引用、非零整数、带填充的普通 `Copy` 类型不能用作描述符。
RV32 检查单独编译 `dma-api/pool`，不使用宿主程序或 `host-test`。
示例的模拟 CPU 和地址只在进程内有效，不验证真实硬件上的中断、缓存或总线窗口。

## Coverage

- RV32 只开启 `ax-sync/mutex`。检查普通依赖树中没有 `ax-atomic` 和 `portable-atomic`，
  再在缺少原生 64 位原子操作的目标上编译，防止内联存储重新引入宽原子要求。

- `rsext4-consumer` has exactly one direct dependency: `rsext4`. It binds the
  re-exported 0.5 `RawMutex` through `bind_mutex!`, checks nonblocking
  `try_lock`, observes that each lock's non-zero acquisition token is consumed
  by its matching unlock, checks drop of an unused initialized mutex, repeated
  initialization, move-and-drop, and explicitly prewarms a const-created mutex.
  The ordinary dynamically created mutex uses `new_initialized`.
- `shared-user` is a second library consumer of the rsext4 mutex. The final
  consumer binds the interface once and calls both libraries through that one
  binding.
- `families` binds independent 0.5 raw providers for mutex, spin, and rwlock.
  The providers own their lock state and return distinct, non-zero guard tokens;
  the fixture does not construct or inspect ax-sync's erased state. It checks
  paired release for each lock family, shared versus exclusive rwlock behavior,
  and failed attempts while an incompatible guard is live.
- Separate packages prevent the rsext4 consumer from inheriting `ax-sync`
  features enabled by the other package. No provider is registered by
  `host-test` or by a workspace-wide feature union.
- `layout-base` and `layout-expanded` report object and ordinary Guard size and
  alignment for all three families. The runner compares profiles with and
  without context, lockdep, and lock-api enabled; enabling unrelated features
  must not alter those layouts.
- `negative/missing-provider` verifies that a used mutex cannot link without a
  binding. `negative/duplicate-provider` verifies that binding the same mutex
  interface twice is rejected at link time. Both checks require the actual
  trait-ffi binding symbol as well as the corresponding missing/duplicate
  symbol diagnostic; the package name or a generic RawMutex error cannot pass.
- `negative/oversized-backend` and `negative/oversized-token` separately verify
  the public binding-time limits for erased raw lock objects and acquisition
  tokens.
- `negative/unprewarmed` calls a const-created static mutex before exclusive
  `init_backend`; the process must stop with an explicit initialization
  diagnostic instead of reading backend storage or silently waiting.
- `negative/non-sleeping-reverse-adapter` ensures that a generic lock class
  cannot opt into the exported sleeping adapter without the runtime's explicit
  `SleepingMutexClass` safety implementation. The positive reverse-adapter
  API is type-checked generically in `reverse-adapter`; its class bound can
  only be supplied by a runtime with an actual native sleeping mutex. This
  host fixture does not fabricate that guarantee or run the adapter.

The test is an in-process contract fixture. Its spin-backed mutex is purposely
not evidence that a blocking allocator is safe under a spin lock, that an IRQ
state is restored on hardware, or that a real scheduler makes progress.
Context/IRQ behavior and actual filesystem mounting remain for the corresponding
kernel and bare-metal fixtures.

## Running

From the repository root, run `bash tools/ci/ax-sync-contract/run.sh`. Each
executable fails on an unmet contract assertion; the script propagates
Cargo's nonzero exit status. This fixture is intentionally not added to the
repository's CI matrix.
