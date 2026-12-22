// SPDX-License-Identifier: MIT
//! Portable Linux-kernel API mechanisms consumed by the shared DRM core.
//!
//! This crate contains DRM-relevant Linux semantics and algorithms only. It
//! has no operating-system dependency: memory, task scheduling, current-user
//! address-space access, file descriptors, and device services cross narrow
//! provider interfaces. The ArceOS and Starry integrations install concrete
//! providers from their own runtime layers.
#![no_std]
extern crate alloc;
#[cfg(test)]
extern crate std;

/// Assertion and warning primitives with Linux DRM failure semantics.
pub mod assert;
pub mod bitmap;
/// Portable bit operations and atomic word helpers for DRM code.
pub mod bits;
pub mod clock;
pub mod completion;
/// Compile-time Linux configuration values and ABI constants.
pub mod config;
pub mod dma;
pub mod dma_fence;
pub mod dma_fence_array;
pub mod dma_fence_chain;
/// Flattening iterators for nested DMA fences.
pub mod dma_fence_unwrap;
pub mod dma_resv;
pub mod drm_mm;
/// C-layout carriers for `va_list` formatting and DRM printer state.
pub mod fields;
/// C-layout memory, resource, notifier, and page-protection records.
pub mod gem_memory;
pub mod i2c;
pub mod idr;
pub mod iopoll;
pub mod irq_work;
pub mod kernel_core;
pub mod kernel_services;
pub mod kthread;
/// Linux intrusive linked lists and traversal macros.
pub mod list;
pub mod locks;
pub mod memory;
pub mod mm;
pub mod mm_native;
pub mod mmu_notifier;
pub mod mmu_notifier_domain;
pub mod mutex;
pub mod page_cache;
pub mod primitives;
/// DRM log levels, formatting helpers, and printk-style macros.
pub mod print;
/// Linux intrusive red-black trees and ordered lookup helpers.
pub mod rbtree;
pub mod rcu;
/// Scatter-gather table storage and DMA mapping helpers.
pub mod scatterlist;
pub mod seq_file;
pub mod shmem;
pub mod signal;
/// Sync-file records, fence queries, and ioctl compatibility constants.
pub mod sync_file;
pub mod task_runtime;
pub mod timer;
/// C-compatible kernel record layouts shared by DRM compatibility modules.
pub mod types;
pub mod vm;
pub mod wait;
pub mod workqueue;
pub mod ww_mutex;
pub mod xarray;
