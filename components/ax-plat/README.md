# ax-plat

This crate defines the hardware contracts used by TGOSKits kernels.
A platform provides one implementation of each required trait in the final
image. The selected kernel re-exports the interfaces and the `trait-ffi`
implementation macros through its `platform` module.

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

See the [standalone platform](https://github.com/rcore-os/tgoskits/tree/dev/platforms/examples/static)
and [official platform projects](https://github.com/rcore-os/tgoskits/tree/dev/platforms/examples/axplat-dyn).
