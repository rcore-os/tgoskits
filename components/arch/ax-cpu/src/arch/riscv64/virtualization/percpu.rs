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

//! Per-hart H-extension ownership and hardware capability discovery.

use core::{arch::asm, marker::PhantomData};

use super::VirtualizationError;

macro_rules! read_csr {
    ($csr:literal) => {{
        let value;
        // SAFETY: the enclosing transaction owns privileged access on this hart.
        unsafe { asm!(concat!("csrr {}, ", $csr), out(reg) value, options(nostack)); }
        value
    }};
}
macro_rules! write_csr {
    ($csr:literal, $value:expr) => {{
        // SAFETY: the transaction owns this CSR and supplies a saved or defined value.
        unsafe { asm!(concat!("csrw ", $csr, ", {}"), in(reg) $value, options(nostack)); }
    }};
}

#[derive(Debug)]
struct HostState {
    hedeleg: usize,
    hideleg: usize,
    hcounteren: usize,
    hvip: usize,
    hgatp: usize,
}

/// H-extension state belonging to one host hart.
///
/// This object neither enables physical IRQ sources nor owns a CPU-local area.
/// Its owner must disable it on the original hart before retiring it.
#[derive(Debug, Default)]
pub struct PerCpu {
    host: Option<HostState>,
    max_levels: usize,
    _not_send_sync: PhantomData<*mut ()>,
}

impl PerCpu {
    /// Constructs an inactive per-hart owner without touching hardware.
    pub const fn new() -> Self {
        Self {
            host: None,
            max_levels: 0,
            _not_send_sync: PhantomData,
        }
    }

    /// Reports whether this owner has installed its delegation policy.
    pub const fn is_enabled(&self) -> bool {
        self.host.is_some()
    }

    /// Enables the existing VS exception/interrupt delegation and counter access.
    ///
    /// # Safety
    /// The caller must exclusively own the hart's virtualization hardware,
    /// remain pinned with IRQs disabled, and have no active guest binding.
    /// It must retain this owner and call `disable` on this same hart before
    /// releasing hardware ownership or retiring the owner.
    pub unsafe fn enable(&mut self) -> Result<(), VirtualizationError> {
        if self.host.is_some() {
            return Err(VirtualizationError::AlreadyEnabled);
        }
        if !crate::capability::has_hypervisor_extension() {
            return Err(VirtualizationError::Unavailable);
        }
        let host = HostState {
            hedeleg: read_csr!("hedeleg"),
            hideleg: read_csr!("hideleg"),
            hcounteren: read_csr!("hcounteren"),
            hvip: read_csr!("hvip"),
            hgatp: read_csr!("hgatp"),
        };
        let mut max_levels = 0;
        for (mode, levels) in [(9usize, 4), (8, 3)] {
            write_csr!("hgatp", mode << 60);
            let observed: usize = read_csr!("hgatp");
            if observed >> 60 == mode {
                max_levels = levels;
                break;
            }
        }
        write_csr!("hgatp", host.hgatp);
        // SAFETY: this exclusive HS transaction restores the original root
        // before invalidating translations possibly retained during probing.
        unsafe {
            fence_guest_translations();
        }
        if max_levels == 0 {
            return Err(VirtualizationError::UnsupportedPaging);
        }
        // Preserve the established guest-visible delegation and counter policy.
        write_csr!(
            "hedeleg",
            (1usize << 0) | (1 << 2) | (1 << 3) | (1 << 8) | (1 << 12) | (1 << 13) | (1 << 15)
        );
        write_csr!("hideleg", (1usize << 2) | (1 << 6) | (1 << 10));
        write_csr!("hvip", 0usize);
        write_csr!("hcounteren", usize::MAX);
        self.max_levels = max_levels;
        self.host = Some(host);
        Ok(())
    }

    /// Probe implemented guest external interrupt lines. Bit zero is reserved.
    ///
    /// # Safety
    /// Run once on this enabled hart with interrupts masked, before publishing
    /// any guest file or registering a notification handler. The platform must
    /// provide H. HGEIE alone does not prove that guest files exist.
    pub unsafe fn guest_file_mask(&self) -> Result<usize, VirtualizationError> {
        if !self.is_enabled() {
            return Err(VirtualizationError::NotEnabled);
        }
        let saved: usize = read_csr!("hgeie");
        write_csr!("hgeie", usize::MAX);
        let mask: usize = read_csr!("hgeie");
        write_csr!("hgeie", saved);
        Ok(mask & !1)
    }

    /// Measure the full RV64 guest file in 64-bit banks. Zero means
    /// the file is inaccessible or has an unsupported layout.
    ///
    /// # Safety
    /// Run on this enabled hart with interrupts masked and exclusive H/VS
    /// ownership, before any guest file or notification handler is active.
    pub unsafe fn probe_guest_file(&self, index: usize) -> usize {
        use super::{super::capability, binding::HSTATEEN0_AIA};

        if !self.is_enabled() || !(1..=63).contains(&index) {
            return 0;
        }
        // SAFETY: HGEIE is part of H. The caller excludes live notifications.
        let mask = unsafe { self.guest_file_mask() }.unwrap_or(0);
        if mask & (1 << index) == 0 {
            return 0;
        }
        let Some(selector) = capability::read_vsiselect() else {
            return 0;
        };
        if let Some(saved) = capability::read_hstateen0() {
            write_csr!("0x60c", saved | HSTATEEN0_AIA);
            let actual: usize = read_csr!("0x60c");
            write_csr!("0x60c", saved);
            if actual & HSTATEEN0_AIA != HSTATEEN0_AIA {
                return 0;
            }
        }
        let saved: usize = read_csr!("hstatus");
        write_csr!("hstatus", (saved & !(63 << 12)) | (index << 12));
        let actual: usize = read_csr!("hstatus");
        let accessible = |reg: usize| {
            write_csr!("0x250", reg);
            let selected: usize = read_csr!("0x250");
            selected == reg && capability::vsireg_accessible()
        };
        let mut count = 0;
        if (actual >> 12) & 63 == index && accessible(0x72) && accessible(0x70) {
            // Disable delivery while testing EIE. Unimplemented identities
            // may read as zero even when their selector is accessible.
            let delivery: usize = read_csr!("0x251");
            write_csr!("0x251", 0usize);
            for bank in 0..32 {
                if !accessible(0xc0 + 2 * bank) {
                    break;
                }
                let enabled: usize = read_csr!("0x251");
                write_csr!("0x251", usize::MAX);
                let implemented: usize = read_csr!("0x251");
                write_csr!("0x251", enabled);
                if implemented == 0 {
                    break;
                }
                // AIA defines contiguous IDs starting at one. A partial
                // bank or an inaccessible matching EIP cannot be swapped.
                let expected = if bank == 0 { !1usize } else { usize::MAX };
                if implemented != expected || !accessible(0x80 + 2 * bank) {
                    count = 0;
                    break;
                }
                count += 1;
            }
            write_csr!("0x250", 0x70usize);
            write_csr!("0x251", delivery);
        }
        write_csr!("0x250", selector);
        write_csr!("hstatus", saved);
        count
    }

    /// Arm one file after publishing its waiter, or disarm it on cancellation.
    /// Returns whether an interrupt is already pending. In that case the
    /// notification is left masked and the waiter must not sleep. Otherwise
    /// recheck software work before committing the wait.
    ///
    /// # Safety
    /// The caller owns this implemented file on the enabled hart with IRQs
    /// and migration disabled. A host guest-external interrupt handler and
    /// its owner table must be ready before arming any file.
    pub unsafe fn set_guest_notification(
        &self,
        index: usize,
        armed: bool,
    ) -> Result<bool, VirtualizationError> {
        if !self.is_enabled() {
            return Err(VirtualizationError::NotEnabled);
        }
        if !(1..=63).contains(&index) {
            return Err(VirtualizationError::Unavailable);
        }
        let bit = 1usize << index;
        // SAFETY: IRQ exclusion serializes this hart's notification owner.
        if armed {
            unsafe { asm!("csrs hgeie, {}", in(reg) bit, options(nostack)) };
            let enabled: usize = read_csr!("hgeie");
            if enabled & bit == 0 {
                return Err(VirtualizationError::Unavailable);
            }
        }
        let pending: usize = read_csr!("hgeip");
        if !armed || pending & bit != 0 {
            // SAFETY: the caller still owns the same file.
            unsafe { asm!("csrc hgeie, {}", in(reg) bit, options(nostack)) };
        }
        Ok(pending & bit != 0)
    }

    /// Mask and return the notified file bitmap without claiming any EIID.
    /// The handler must wake the published owners before returning.
    ///
    /// # Safety
    /// The caller owns the enabled hart's entire notification bank with
    /// migration and local IRQs disabled. All armed file owners remain live.
    pub unsafe fn take_guest_notifications(&self) -> Result<usize, VirtualizationError> {
        if !self.is_enabled() {
            return Err(VirtualizationError::NotEnabled);
        }
        let enabled: usize = read_csr!("hgeie");
        let pending: usize = read_csr!("hgeip");
        let ready = enabled & pending & !1;
        // SAFETY: only this hart's owner modifies HGEIE in this window.
        unsafe { asm!("csrc hgeie, {}", in(reg) ready, options(nostack)) };
        Ok(ready)
    }

    /// Disable delivery and reset a quiescent IMSIC file on this hart.
    ///
    /// # Safety
    /// The caller exclusively owns this implemented nonzero file and the
    /// HS/VS CSR banks with interrupts and migration disabled. No binding,
    /// guest mapping, notification or in-flight device write may reference
    /// the file. Supply its full hardware identity limit, even if the guest
    /// was advertised a smaller range. Smaia must be accessible from HS.
    pub unsafe fn clear_guest_file(
        &self,
        index: usize,
        max_id: usize,
    ) -> Result<(), VirtualizationError> {
        if !self.is_enabled() {
            return Err(VirtualizationError::NotEnabled);
        }
        if !(1..=63).contains(&index)
            || !(63..=2047).contains(&max_id)
            || !(max_id + 1).is_multiple_of(64)
        {
            return Err(VirtualizationError::Unavailable);
        }
        let status: usize = read_csr!("hstatus");
        let selector: usize = read_csr!("0x250");
        write_csr!("hstatus", (status & !(63 << 12)) | (index << 12));
        let actual: usize = read_csr!("hstatus");
        if (actual >> 12) & 63 != index {
            write_csr!("hstatus", status);
            return Err(VirtualizationError::Unavailable);
        }
        // VSIREG accesses the selected physical file directly. RV64
        // implements even-numbered EIP and EIE selectors only.
        for register in [0x70usize, 0x72]
            .into_iter()
            .chain((0..=max_id / 64).flat_map(|word| [0xc0 + 2 * word, 0x80 + 2 * word]))
        {
            write_csr!("0x250", register);
            write_csr!("0x251", 0usize);
        }
        write_csr!("0x250", selector);
        write_csr!("hstatus", status);
        Ok(())
    }

    /// Restores the hardware state saved by `enable`.
    ///
    /// # Safety
    /// The caller must be on the original hart with IRQs disabled and own all
    /// H-extension state. Every guest must be unbound before this operation.
    pub unsafe fn disable(&mut self) -> Result<(), VirtualizationError> {
        let host = self.host.take().ok_or(VirtualizationError::NotEnabled)?;
        write_csr!("hgatp", host.hgatp);
        // SAFETY: all guests have been unbound and the host root is restored.
        unsafe {
            fence_guest_translations();
        }
        write_csr!("hvip", host.hvip);
        write_csr!("hcounteren", host.hcounteren);
        write_csr!("hideleg", host.hideleg);
        write_csr!("hedeleg", host.hedeleg);
        self.max_levels = 0;
        Ok(())
    }

    /// Returns the capability recorded during successful hardware enable.
    pub const fn max_guest_page_table_levels(&self) -> usize {
        self.max_levels
    }

    /// Returns the corresponding implemented G-stage input address width.
    pub const fn guest_phys_addr_bits(&self) -> usize {
        match self.max_levels {
            3 => 41,
            4 => 50,
            _ => 0,
        }
    }
}

unsafe fn fence_guest_translations() {
    // SAFETY: the caller owns the current HS translation state.
    unsafe {
        asm!(
            ".option push",
            ".option arch, +h",
            "hfence.gvma",
            ".option pop",
            options(nostack)
        );
    }
}
