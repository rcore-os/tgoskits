# ax-alloc

ArceOS global memory allocator. Provides [`GlobalAllocator`] implementing [`core::alloc::GlobalAlloc`] for use with `#[global_allocator]`.

Pages are allocated through [`GlobalAllocator::allocate_pages`], which takes a
[`PageRequest`] and returns a move-only [`OwnedPages`] owner: contiguous or
scattered, placed anywhere or inside an explicit physical range, and accounted
against a [`UsageKind`]. Allocation does not zero memory; [`OwnedPages::zero`]
is the explicit initialization step, and the owner exposes neither slices nor
references over uninitialized or shared pages.

## Features

- `buddy-slab` – buddy page allocation plus per-CPU slab allocation, backed by `buddy-slab-allocator`. This is the only backend that serves pages.
- `global-allocator` – register the selected backend as `#[global_allocator]`
- `alloc-audit` – register a counting wrapper instead, and expose `alloc_audit` for tests that prove a call path never allocates
- `tracking` – allocation tracking (requires `ax-percpu`, `axbacktrace`)

Without a backend the crate still builds and reports every page allocation as
`NotInitialized`; no page owner can be constructed in that configuration.

## Raw page hand-off

Callers that must own bare addresses, such as page tables and other mature raw
frameworks, use [`OwnedPages::into_raw_contiguous`] to obtain a single-block
[`PageSegment`] and give the release obligation back with
`unsafe GlobalAllocator::release_raw_contiguous`. Ordinary owners release their
pages through `Drop` and never need that pair.

## License

GPL-3.0-or-later OR Apache-2.0 OR MulanPSL-2.0
