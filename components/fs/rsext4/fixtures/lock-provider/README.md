# rsext4 external mutex provider fixture

This independent Cargo workspace has no runtime or business dependency other
than the local `rsext4` crate. The bare-metal image provides its own entry
assembly, linker script, BSS initialization, static bump allocator, UART
diagnostics and QEMU test exit. All backend modes run the same rsext4 workflow:
format a memory disk, mount ext4, create `/known-inode`, resolve its inode
number, read it with `read_inode_data_into`, and compare the exact contents.

## RISC-V QEMU runtime

The image is linked at `0x80200000`. `_start` initializes `sp`, clears BSS,
then enters Rust. The guest is single-hart; UART0 reports the result and the
SiFive test device exits QEMU with success or failure.

```bash
cd components/fs/rsext4/fixtures/lock-provider
sh run-riscv-qemu.sh lock-api-spin
sh run-riscv-qemu.sh lock-api-irqsave
sh run-riscv-qemu.sh native-provider
```

The script performs a final-link build, runs QEMU with a 30-second default
timeout, and requires the mount/inode-read success marker. Override the timeout
with `QEMU_TIMEOUT_SECONDS`; set `CARGO_TARGET_DIR` to place Cargo output
elsewhere. For example:

```bash
CARGO_TARGET_DIR=/tmp/rsext4-fixture-target QEMU_TIMEOUT_SECONDS=60 \
  sh run-riscv-qemu.sh lock-api-spin
```

The 0.5 spin backend uses `AtomicBool` Acquire/Release. The 0.5 IRQ-save
backend saves the incoming RISC-V supervisor interrupt-enable bit for each
acquisition and restores exactly that state after unlock; failed try-lock
restores immediately. The native fixture backend implements `MutexOps` over
the current inline `MutexStorage`/`MutexState` API. These are minimal
single-hart demonstrations, not general SMP providers.

The IRQ-save runtime path checks the real `sstatus.SIE` bit before, during and
after lock/unlock. It also checks failed try-lock restoration from both
initially enabled and disabled states. The S-mode entry assembly masks every
supervisor interrupt source through `sie` and clears global SIE before Rust
starts. The check enables SIE only while all sources remain masked, so a
disabled source cannot route into an unconfigured supervisor trap vector.

## Host blocking backend

Host mode uses a one-byte `AtomicBool` lock object with a process-wide
`std::sync::Mutex`/`Condvar` wait gate behind a lock_api 0.5 `RawMutex`. The
wait machinery is not stored inline in each lock; a compile-time check verifies
that the raw object fits `MutexStorage`'s size and alignment. It executes the
same memory-disk format, mount and inode-read workflow, but is not evidence for
bare-metal interrupt behavior.

```bash
cargo run \
  --manifest-path components/fs/rsext4/fixtures/lock-provider/Cargo.toml \
  --release \
  --no-default-features \
  --features host-blocking
```

## Link checks

An unbound RISC-V application references the same rsext4 mutex code without
emitting a provider. The command must fail at final link with an unresolved
mutex interface symbol; `cargo check` or rlib-only output is not sufficient.

```bash
cd components/fs/rsext4/fixtures/lock-provider
RUSTFLAGS="-C link-arg=-T$PWD/linker-riscv64.ld -C link-arg=--gc-sections -C relocation-model=static" \
  cargo build --release --target riscv64gc-unknown-none-elf \
  --no-default-features --features unbound-link-api
```

The x86_64 path is a final-link reproduction entry using its own entry point,
static allocator and linker script; runtime is not claimed for this target:

```bash
cd components/fs/rsext4/fixtures/lock-provider
RUSTFLAGS="-C link-arg=-T$PWD/linker-x86_64.ld -C link-arg=--gc-sections -C relocation-model=static" \
  cargo build --release --target x86_64-unknown-none \
  --no-default-features --features lock-api-spin
```

Successful runtime output is
`RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_PASSED`. Failed mount, allocation,
or inode read exits through the target's failure path. No run/build result is
asserted here; the commands are provided for the integration owner to execute
under the requested verification gate.
