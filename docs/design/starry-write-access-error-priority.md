# Starry write-access error priority

Status: implemented and verified; original regression set and reviewer
follow-up RISC-V QEMU case passed
Target reference: Linux 6.18, commit
[`7d0a66e4bb9081d75c82ec4957c50034cb0ea449`](https://github.com/torvalds/linux/commit/7d0a66e4bb9081d75c82ec4957c50034cb0ea449)

## Problem and success criteria

A frozen KernDiff scenario combines a pipe read endpoint with an invalid write
buffer. Linux 6.18 returns `EBADF`, while Starry imports the user buffer first
and returns `EFAULT`. The same ordering defect affects scalar, vectored, and
positioned writes.

The affected users are applications that depend on Linux syscall errno
semantics and KernDiff runs that compare Starry with the fixed Linux reference.
The change is complete when:

- `write` and stream-style vectored writes reject a descriptor that is not open
  for writing before importing user buffers;
- special descriptors report their object-level write error before importing
  user buffers, including descriptors whose ordinary `write` operation is not
  supported;
- positioned vectored writes reject nonseekable objects with `ESPIPE` and
  read-only seekable files with `EBADF` before importing `iovec`;
- Eventfd length, Memfd seal, flags, offset, and zero-length priorities remain
  unchanged;
- the direct-syscall QEMU regression, related QEMU cases, and the frozen
  KernDiff scenario pass.

Keeping the old order makes Linux-compatible software observe a different
errno whenever descriptor state and an invalid user pointer are both present.
This is an ABI defect rather than a test-only discrepancy.

## Linux 6.18 reference semantics

The public contract says `EBADF` applies when a descriptor is not open for
writing and `EFAULT` applies to an inaccessible buffer
([`write(2)`](https://man7.org/linux/man-pages/man2/write.2.html)). The man page
does not define their priority, so the fixed Linux source is authoritative:

- [`vfs_write`](https://github.com/torvalds/linux/blob/7d0a66e4bb9081d75c82ec4957c50034cb0ea449/fs/read_write.c)
  checks `FMODE_WRITE` before `access_ok`;
- [`vfs_writev`](https://github.com/torvalds/linux/blob/7d0a66e4bb9081d75c82ec4957c50034cb0ea449/fs/read_write.c)
  checks `FMODE_WRITE` before `import_iovec`;
- [`do_pwritev`](https://github.com/torvalds/linux/blob/7d0a66e4bb9081d75c82ec4957c50034cb0ea449/fs/read_write.c)
  returns `ESPIPE` unless the descriptor supports positioned writes, then calls
  `vfs_writev`, which distinguishes a read-only file with `EBADF`;
- [`pwritev2`](https://github.com/torvalds/linux/blob/7d0a66e4bb9081d75c82ec4957c50034cb0ea449/fs/read_write.c)
  routes offset `-1` through stream `writev` and other offsets through
  positioned `pwritev`.

The same six inputs were run directly on host Linux
`6.18.33.2-microsoft-standard-WSL2`; the complete test reported 76 passes and
zero failures.

## Starry call chain and affected interfaces

The dispatch path is:

1. `os/StarryOS/kernel/src/syscall/mod.rs` selects `sys_write`, `sys_writev`,
   `sys_pwritev`, `sys_pwritev2`, or `sys_io_uring_enter`.
2. `os/StarryOS/kernel/src/syscall/fs/io.rs` resolves the descriptor, validates
   operation-specific arguments, imports user memory, applies Memfd seal
   policy, and executes the write.
3. `os/StarryOS/kernel/src/file/mod.rs` exposes the `FileLike` capability
   boundary. Every implementation must explicitly declare its write-access
   result; file-backed wrappers delegate to their underlying `File`, while
   special descriptors return their object-specific error.
4. `os/StarryOS/kernel/src/syscall/fs/io_uring.rs` routes
   `IORING_OP_WRITEV` through `sys_pwritev2` and stream `IORING_OP_WRITE`
   through `sys_write`, so `io_uring_enter` observes the same validation.

The standard mapping required for the shared helper is:

| Syscall | Conclusion | Reference | Basis |
| --- | --- | --- | --- |
| `write` | Aligned after this change | [`write(2)`](https://man7.org/linux/man-pages/man2/write.2.html), [Linux `vfs_write`](https://github.com/torvalds/linux/blob/7d0a66e4bb9081d75c82ec4957c50034cb0ea449/fs/read_write.c) | Write mode is checked before scalar user-buffer access. |
| `writev` | Aligned after this change | [`writev(2)`](https://man7.org/linux/man-pages/man2/readv.2.html), [Linux `vfs_writev`](https://github.com/torvalds/linux/blob/7d0a66e4bb9081d75c82ec4957c50034cb0ea449/fs/read_write.c) | Write mode is checked before importing the `iovec` array. |
| `pwritev` | Aligned after this change | [`pwritev(2)`](https://man7.org/linux/man-pages/man2/readv.2.html), [Linux `do_pwritev`](https://github.com/torvalds/linux/blob/7d0a66e4bb9081d75c82ec4957c50034cb0ea449/fs/read_write.c) | Nonseekable descriptors return `ESPIPE`; a read-only seekable file reaches the write-mode check and returns `EBADF`. |
| `pwritev2` | Aligned after this change | [`pwritev2(2)`](https://man7.org/linux/man-pages/man2/readv.2.html), [Linux `pwritev2` routing](https://github.com/torvalds/linux/blob/7d0a66e4bb9081d75c82ec4957c50034cb0ea449/fs/read_write.c) | Offset `-1` uses stream ordering; positioned offsets use `pwritev` ordering. |
| `io_uring_enter` | Indirectly aligned after this change | [`io_uring_enter(2)`](https://man7.org/linux/man-pages/man2/io_uring_enter.2.html), [Linux write-mode boundary](https://github.com/torvalds/linux/blob/7d0a66e4bb9081d75c82ec4957c50034cb0ea449/fs/read_write.c) | Starry executes write SQEs through the same corrected syscall helpers and reports their errno in CQEs. |

No ABI layout, syscall number, credential, namespace, shared-resource, blocking,
signal, or restart behavior changes. The new check reads immutable/open-file
description state and does not introduce a new lock or state transition.

## Design and ordering

`FileLike::validate_write_access()` is an internal capability preflight with no
default implementation. Requiring every `FileLike` implementation to provide
the method makes newly added descriptor types fail to compile until their write
semantics are declared. Implementations fall into three groups:

- writable anonymous objects such as `EventFd`, `Socket`, and `NetlinkSocket`
  return success;
- `File` checks `FileFlags::WRITE`, `Pipe` checks its endpoint direction, and
  wrappers such as `Memfd`, `MountTableFile`, `UsbDeviceFile`, `Card1File`, and
  `RgaFile` delegate to the wrapped `File`;
- non-writable special descriptors return the same object-level error as their
  ordinary write path, before a syscall imports user memory.

The reviewer follow-up identified special descriptors that previously inherited
an unconditional success result. Their explicit policies preserve Linux's mode
checks and each object's unsupported-operation behavior:

| Descriptor | `validate_write_access()` result | Reason |
| --- | --- | --- |
| `Timerfd` | `EINVAL` | The descriptor is writable by mode, but has no ordinary write operation. |
| `Inotify` | `EBADF` | `inotify_init1` creates a read-only descriptor. |
| `PidFd` | `EINVAL` | The descriptor is writable by mode, but has no ordinary write operation. |
| `IonBufferFile` | `EINVAL` | Direct stream writes are unsupported by this project-specific object. |
| `MqDescriptor` opened read-only | `EBADF` | The open mode rejects writing. |
| `MqDescriptor` opened write-only or read-write | `EINVAL` | POSIX message queues use `mq_send`, not ordinary `write`. |

Memfd seals remain outside the access preflight. They are operation-specific
state checks and therefore stay after user-region validation, preserving the
existing `EFAULT` before `EPERM` priority.

The syscall order is:

| Path | Validation order |
| --- | --- |
| `write` | fd → write access → object length rule → user buffer → Memfd seal → write |
| `writev` | fd → write access → aggregate/object length rule → user segments → Memfd seal → write |
| `pwritev` / positioned `pwritev2` | offset → fd and positioned capability → write access → user segments → RWF flags → Memfd seal → write-at |
| `pwritev2(offset=-1)` | offset → fd → write access → object length rule → user segments → RWF flags → Memfd seal → stream write |

The later RWF-flag work moved flag validation after the `iovec` import to match
Linux `kiocb_set_rw_flags` (unknown bits and `RWF_NOWAIT` report `EOPNOTSUPP`,
and the contradictory `RWF_APPEND | RWF_NOAPPEND` pair reports `EINVAL`, only
after descriptor, offset, and vector errors have been decided), and added
`RWF_APPEND` / `RWF_NOAPPEND` support, including O_APPEND handling for
positioned `pwrite64` / `pwritev2` writes.

This preserves the following established behavior:

- Eventfd rejects a non-8-byte scalar write or vectored total with `EINVAL`
  before touching a bad segment address. A bad `iovec` array still produces
  `EFAULT` because its entries are required to compute the total.
- A sealed Memfd with an invalid user address returns `EFAULT` before `EPERM`.
  The access hook checks only open mode; seal checks remain after user-region
  validation.
- A `pwritev2` offset below `-1` is rejected with `EINVAL` before the
  descriptor is resolved, while unsupported `RWF_*` flags are rejected with
  `EOPNOTSUPP` after the `iovec` import, matching Linux `do_pwritev` and
  `kiocb_set_rw_flags`.
- A zero-length vectored read/write returns `0` once the descriptor mode and
  the `iovec` import (and the stream `validate_vectored_io`) have passed, but
  before `RWF_*` flag validation and any seal check; descriptor mode
  (`EBADF`) and nonseekable (`ESPIPE`) errors still take precedence.
- A positioned read/write whose signed `offset + len` exceeds `i64::MAX`
  reports `EINVAL` after the user-buffer/`iovec` validation but before
  `RWF_*` flag validation, Memfd seal checks, and any `O_APPEND`/`RWF_APPEND`
  relocation to EOF.
- Zero-length operations retain their existing object-specific result; in
  particular, a zero-length write does not synthesize a Memfd seal failure.

## Alternatives

The design was selected by comparing where the error can be decided, how many
syscall paths share that decision, and whether future `FileLike`
implementations remain safe by default.

| Alternative | Decision |
| --- | --- |
| Special-case Pipe in `writev` | Rejected. It would fix only the frozen input and leave scalar writes, read-only regular files, positioned writes, and `io_uring` inconsistent. |
| Import user memory and remap `EFAULT` afterward | Rejected. It hides the real validation order, can fault or allocate unnecessarily, and cannot safely infer which competing error should win. |
| Infer access generically from `open_flags()` | Rejected. Anonymous objects do not all encode direction with regular-file flags, while Pipe direction is owned by the endpoint object. |
| Add a required internal `FileLike` capability preflight | Chosen. The object that owns the write invariant reports it once, all shared write entry points use the same boundary, and the compiler prevents a new implementation from silently accepting writes. |

## Non-goals and rollback

The change is limited to ordering checks for ordinary write entry points. It
does not broaden the supported operations or alter unrelated ABI state.

- The mirrored `readv(pipe write endpoint, bad iovec)` discrepancy is not part
  of this change and requires its own read-access analysis and regression.
- KernDiff, its adapter/oracle, and the frozen session are not modified.
- This change does not add support for new `RWF_*` flags or alter Memfd seal
  semantics.
- It does not add a corresponding read-access capability or otherwise change
  the `FileLike` read path; only write-access ordering is declared exhaustively.

The change is stateless and has no migration requirement. Reverting the code,
test, and this document restores the previous behavior.

## Validation record

### Regression effectiveness

The following command was used for the original regression. The active gate
now uses LTP `write01`, `write03`, `writev07`, and `pwritev201` for these syscall
entry points. The original special-descriptor and precedence assertions were
retired with the native probe.

```bash
cargo xtask starry test qemu --arch x86_64 \
  -c qemu/system/syscall-test-vectored-io
```

Before the fix on 2026-08-16, the user-reported run produced 70 passes and six
failures. Every new case returned `EFAULT` instead of the expected result:

| Scenario | Linux / expected | Pre-fix Starry |
| --- | --- | --- |
| Pipe read endpoint + bad `write` buffer | `EBADF` | `EFAULT` |
| Pipe read endpoint + bad `writev` array | `EBADF` | `EFAULT` |
| `O_RDONLY` file + bad `writev` array | `EBADF` | `EFAULT` |
| `O_RDONLY` file + bad `pwritev` array | `EBADF` | `EFAULT` |
| `pwritev2(offset=-1)` on Pipe read endpoint + bad array | `EBADF` | `EFAULT` |
| Positioned `pwritev2` on Pipe + bad array | `ESPIPE` | `EFAULT` |

The grouped runner propagated the failure with
`STARRY_GROUPED_TEST_FAILED` and a nonzero xtask result, confirming the new
coverage is discovered and cannot silently pass.

### Completed local post-fix validation

Run on 2026-08-16:

| Command | Result |
| --- | --- |
| `cargo fmt --all --check` | Passed. |
| `cargo xtask clippy --package starry-kernel` | Passed all 26 configurations with warnings denied. A SHA-256-verified temporary AIC8800 firmware cache was supplied to avoid a stalled GitHub Raw request in the `sg2002-wifi` build script. |
| `git diff --check` | Passed. |
| Host compile and execution of `syscall-test-vectored-io` | Passed: 76 passes, zero failures on Linux `6.18.33.2-microsoft-standard-WSL2`. |

### Completed frozen KernDiff validation

On 2026-08-16, the user ran the frozen minimal scenario against this Starry
workspace. The guest reported `exit_code=0` and confirmed that coverage was
triggered. KernDiff completed the single execution with:

```text
[kerndiff] command=run status=match exit=0 executions=1 continued=false reused=false session=/home/cloud/gitArceOS/KernDiff/.kerndiff/sessions/run-scenario-20260816T084034Z-6cde9255
```

This confirms the original Linux `EBADF` versus Starry `EFAULT` fingerprint no
longer differs in the frozen scenario.

### Completed post-fix QEMU validation

On 2026-08-16, the user ran the direct regression after the fix:

| Case | Result |
| --- | --- |
| `qemu/system/syscall-test-vectored-io` | Passed: 76 passes, zero failures; `STARRY_GROUPED_TESTS_PASSED`; xtask summary 1/1. |
| `qemu/system/syscall-test-eventfd2` | Passed: 94 passes, zero failures; `STARRY_GROUPED_TESTS_PASSED`; xtask summary 1/1. |
| `qemu/system/syscall-test-modern-fd-family` | Passed: 245 passes, zero failures; `STARRY_GROUPED_TESTS_PASSED`; xtask summary 1/1. |
| `qemu/system/syscall-test-io-uring` | Passed: 50 passes, zero failures; `STARRY_GROUPED_TESTS_PASSED`; xtask summary 1/1. |

All four QEMU commands reported their normal all-passed marker and exited
successfully. Together with the frozen KernDiff match, this completes the
required runtime validation.

### Reviewer follow-up validation

The follow-up regression added `test-special-fd-write-precedence` to
`qemu/system/syscall-test-vectored-io`. It called `write`, `writev`, and
`pwritev2(offset=-1)` with an invalid data address on Timerfd, Inotify, PidFd,
and read-only and read-write POSIX message-queue descriptors. The expected
result is the descriptor-level `EINVAL` or `EBADF`, never `EFAULT`.

Before the follow-up implementation on 2026-09-13, the user-run RISC-V grouped
case emitted `STARRY_GROUPED_TEST_FAILED` and exited nonzero. Inspection of the
generated rootfs confirmed that the new binary was built and installed, so the
failure is valid pre-fix regression evidence.

After the implementation, the user reran the same command and the grouped case
passed in 7.08 seconds. The xtask summary reported 1/1 cases passed and
`all starry qemu tests passed`, confirming that all special-descriptor checks
now observe the object-level error before the invalid user address.

The local follow-up gates also passed on 2026-09-13: `cargo fmt`,
`cargo xtask clippy --package starry-kernel` across all 92 configurations,
`cargo xtask test --since HEAD^` for the selected `starry-kernel` unit,
integration, and documentation tests, and `git diff --check`.
