// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! [ArceOS-Hypervisor](https://github.com/arceos-hypervisor/) guest VM address space management module.

#![no_std]
#[macro_use]
extern crate log;
extern crate alloc;

mod address_space;
#[cfg(target_arch = "x86_64")]
mod ept;
mod error;
mod memory_accessor;
#[cfg(target_arch = "x86_64")]
mod npt;
mod paging;
mod stage2;

pub use address_space::{AddrSpace, Backend, LinearMapping};
pub use axvm_types::MappingFlags;
#[cfg(target_arch = "x86_64")]
pub use ept::EptPageTableMetadata;
pub use error::{AddrSpaceError, AddrSpaceResult};
pub use memory_accessor::GuestMemoryAccessor;
#[cfg(target_arch = "x86_64")]
pub use npt::NptPageTableMetadata;
pub use paging::{NestedPageTableOps, PageSize};
pub use stage2::{MappingOwner, Stage2Root, guest_ram_flags};
