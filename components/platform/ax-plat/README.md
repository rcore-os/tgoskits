# ax-plat

This crate defines the hardware contracts used by TGOSKits kernels.
Each final image selects one implementation of every required board interface.
The kernels re-export these contracts as `platform`; an image that uses
`use arceos::platform` (or the equivalent Axvisor or Starry re-export) does not
need a direct `ax-plat` dependency.

Define providers with ordinary Rust `impl`s, then put `#[platform::export]`
on a concrete `impl platform::Platform for Machine` to bind the selected
providers to the static calling functions below. `Platform` alone does not
emit any exports. The attribute also supplies the `ExportedPlatform`
credential needed by `Kernel<Machine>` and rejects multiple assemblies in
one crate. Bind architecture and optional interfaces separately through
`trait-ffi`.

## Platform responsibilities

The platform owns the executable, boot stack, memory map and processor-local
storage. It constructs a primary boot token after installing the required CPU
state and masking local interrupts. Each secondary CPU receives its own token.
The kernel initializes the allocator, scheduler and selected services before
entering application code.

| Hardware capability | Interface |
| --- | --- |
| Boot resources and memory ownership | `boot`, `mem` |
| Initialization, identity, topology and power | `init`, `platform`, `cpu`, `power` |
| Early output and runtime handoff | `console` |
| Interrupt controllers and timers | `irq`, `time` |
| Processor registers, traps, context switches and translation | `arch` |

The official dynamic platform uses `axplat-dyn` and `axplat-arch`. A board
with a fixed hardware layout can implement the same contracts directly.
Interrupt registration lives in `ax-irq`, clock conversion in `ax-time` and
runtime page tables in `ax-mm`. Enabling `smp` requires the corresponding
secondary CPU operations. Select `fdt` only when a provider needs a device tree.
The `host-test` feature selects hosted test providers.

See the [standalone platform](https://github.com/rcore-os/tgoskits/tree/dev/platforms/static-virt)
and [official platform projects](https://github.com/rcore-os/tgoskits/tree/dev/platforms/axplat-dyn/bin).
