//! Exhaustive `loom` concurrency model checks for `ax-task` RTOS primitives
//! without requiring a linked `TaskRuntime` provider.

extern crate alloc;

#[path = "../src/sync/rtos/loom_tests.rs"]
mod loom_tests;
