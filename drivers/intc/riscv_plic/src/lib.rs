//! RISC-V Platform-Level Interrupt Controller
//! <https://github.com/riscv/riscv-plic-spec/blob/master/riscv-plic.adoc>

#![no_std]

use core::{num::NonZeroU32, ptr::NonNull};

use tock_registers::{
    register_structs,
    registers::{ReadOnly, ReadWrite},
};

/// Number of priority entries in the register layout.
///
/// Source IDs are `1..=SOURCE_COUNT - 1`; source 0 is reserved by the PLIC
/// specification.
pub const SOURCE_COUNT: usize = 1024;
/// Number of context register blocks.
pub const CONTEXT_COUNT: usize = 15872;
/// Size of the full register file described by [`PLICRegs`].
pub const REGISTERS_SIZE: usize = 0x400_0000;

const U32_BITS: usize = u32::BITS as usize;
const PRIORITY_BASE: usize = 0x000000;
const PENDING_BASE: usize = 0x001000;
const ENABLE_BASE: usize = 0x002000;
const ENABLE_CONTEXT_STRIDE: usize = (SOURCE_COUNT / U32_BITS) * 4;
const CONTEXT_BASE: usize = 0x200000;
const CONTEXT_STRIDE: usize = 0x1000;
const CONTEXT_THRESHOLD_OFFSET: usize = 0;
const CONTEXT_CLAIM_COMPLETE_OFFSET: usize = 4;

register_structs! {
    ContextLocal {
        /// Priority Threshold
        /// - The base address of Priority Thresholds register block is located at 4K alignment starts from offset 0x200000.
        (0x0000 => priority_threshold: ReadWrite<u32>),
        /// Interrupt Claim/complete Process
        /// - The Interrupt Claim Process register is context based and is located at (4K alignment + 4) starts from offset 0x200000.
        (0x0004 => interrupt_claim_complete: ReadWrite<u32>),
        (0x0008 => _reserved_0),
        (0x1000 => @END),
    }
}

register_structs! {
    /// PLIC registers
    pub PLICRegs {
        /// Interrupt Source Priority #0 to #1023
        (0x000000 => interrupt_priority: [ReadWrite<u32>; SOURCE_COUNT]),
        /// Interrupt Pending Bit of Interrupt Source #0 to #N
        /// 0x001000: Interrupt Source #0 to #31 Pending Bits
        /// ...
        /// 0x00107C: Interrupt Source #992 to #1023 Pending Bits
        (0x001000 => interrupt_pending: [ReadOnly<u32>; SOURCE_COUNT / U32_BITS]),
        (0x001080 => _reserved_0),
        /// Interrupt Enable Bit of Interrupt Source #0 to #1023 for 15872 contexts
        (0x002000 => interrupt_enable: [[ReadWrite<u32>; SOURCE_COUNT / U32_BITS]; CONTEXT_COUNT]),
        (0x1F2000 => _reserved_1),
        /// 4096 * 15872 = 65011712(0x3e000 00) bytes
        /// Priority Threshold for 15872 contexts
        /// - The base address of Priority Thresholds register block is located at 4K alignment starts from offset 0x200000.
        /// Interrupt Claim Process for 15872 contexts
        /// - The Interrupt Claim Process register is context based and is located at (4K alignment + 4) starts from offset 0x200000.
        /// - The Interrupt Completion registers are context based and located at the same address with Interrupt Claim Process register, which is at (4K alignment + 4) starts from offset 0x200000.
        (0x200000 => contexts: [ContextLocal; CONTEXT_COUNT]),
        (0x4000000 => @END),
    }
}

const _: () = assert!(core::mem::size_of::<PLICRegs>() == REGISTERS_SIZE);

/// Failure to access a PLIC register through a validated mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlicError {
    /// Source 0 or a source ID outside the register layout.
    InvalidSource,
    /// Context ordinal outside the register layout.
    InvalidContext,
    /// The mapped window does not cover the requested register.
    MmioTooSmall,
}

/// Platform-Level Interrupt Controller.
pub struct Plic {
    base: NonNull<u8>,
    size: usize,
}

unsafe impl Send for Plic {}
unsafe impl Sync for Plic {}

/// Lock-free PLIC operations used by interrupt entry code.
#[derive(Clone, Copy)]
pub struct PlicIrqHandler {
    base: NonNull<u8>,
    size: usize,
}

unsafe impl Send for PlicIrqHandler {}
unsafe impl Sync for PlicIrqHandler {}

/// Returns the mapping length required to access every register this driver
/// may touch for `source_count` implemented sources and the highest bound
/// context.
///
/// Firmware may declare a smaller `reg` window than [`REGISTERS_SIZE`] when
/// the implementation does not populate the full fixed layout. Callers must
/// validate the actual mapping against this value before accessing registers.
pub fn required_mapping_size(
    source_count: usize,
    max_context: Option<usize>,
) -> Result<usize, PlicError> {
    if source_count == 0 || source_count >= SOURCE_COUNT {
        return Err(PlicError::InvalidSource);
    }

    // Priority entries 0..=source_count are addressable.
    let mut required = PRIORITY_BASE + (source_count + 1) * core::mem::size_of::<u32>();
    if let Some(context) = max_context {
        if context >= CONTEXT_COUNT {
            return Err(PlicError::InvalidContext);
        }
        let enable_end = ENABLE_BASE + (context + 1) * ENABLE_CONTEXT_STRIDE;
        let context_end = CONTEXT_BASE
            + context * CONTEXT_STRIDE
            + CONTEXT_CLAIM_COMPLETE_OFFSET
            + core::mem::size_of::<u32>();
        required = required.max(enable_end).max(context_end);
    }
    Ok(required)
}

impl Plic {
    /// Create a new instance of the PLIC from the base address of its mapping.
    ///
    /// # Safety
    ///
    /// `base` must be a unique valid pointer to PLIC memory-mapped registers
    /// and the mapping must remain alive for `size` bytes at least as long as
    /// this value or any handler derived from it.
    #[inline]
    pub const unsafe fn new(base: NonNull<u8>, size: usize) -> Self {
        Self { base, size }
    }

    /// Returns the mapped register-window length.
    pub const fn mapped_size(&self) -> usize {
        self.size
    }

    /// Returns a lock-free handler for per-context interrupt entry operations.
    pub const fn irq_handler(&self) -> PlicIrqHandler {
        PlicIrqHandler {
            base: self.base,
            size: self.size,
        }
    }

    /// Validates that the mapped window covers every register used for the
    /// declared source count and bound context.
    pub fn check_mapping(
        &self,
        source_count: usize,
        max_context: Option<usize>,
    ) -> Result<(), PlicError> {
        let required = required_mapping_size(source_count, max_context)?;
        if self.size < required {
            return Err(PlicError::MmioTooSmall);
        }
        Ok(())
    }

    /// Initialize the PLIC by context, setting the priority threshold to 0.
    pub fn init_by_context(&mut self, ctx: usize) -> Result<(), PlicError> {
        self.irq_handler().init_by_context(ctx)
    }

    /// Reset the PLIC context to a kernel-owned baseline.
    ///
    /// Firmware or a previous boot stage may leave interrupt source enable bits
    /// set. Clear them before enabling supervisor external interrupts so stale
    /// device IRQs cannot fire before their OS handlers are registered.
    pub fn reset_context(&mut self, ctx: usize) -> Result<(), PlicError> {
        self.irq_handler().reset_context(ctx)
    }

    /// Disable all interrupt sources by clearing their priorities.
    pub fn disable_all_sources(&mut self, sources: usize) -> Result<(), PlicError> {
        self.irq_handler().disable_all_sources(sources)
    }

    /// Disable every interrupt source in the given context.
    pub fn disable_context_sources(&mut self, ctx: usize) -> Result<(), PlicError> {
        self.irq_handler().disable_context_sources(ctx)
    }

    /// Sets priority for interrupt `source` to `value`.
    ///
    /// Write `0` to priority `value` effectively disables this interrupt `source`, for the priority
    /// value 0 is reserved for "never interrupt" by the PLIC specification.
    ///
    /// The lowest active priority is priority `1`. The maximum priority depends on PLIC implementation
    /// and can be detected with [`Plic::probe_priority_bits`].
    ///
    /// See §4.
    #[inline]
    pub fn set_priority(&mut self, source: NonZeroU32, value: u32) -> Result<(), PlicError> {
        self.irq_handler().set_priority(source, value)
    }

    /// Gets priority for interrupt `source`.
    ///
    /// See §4.
    #[inline]
    pub fn get_priority(&self, source: NonZeroU32) -> Result<u32, PlicError> {
        self.irq_handler().get_priority(source)
    }

    /// Probe maximum level of priority for interrupt `source`.
    #[inline]
    pub fn probe_priority_bits(&mut self, source: NonZeroU32) -> Result<u32, PlicError> {
        self.irq_handler().probe_priority_bits(source)
    }

    /// Check if interrupt `source` is pending.
    ///
    /// See §5.
    #[inline]
    pub fn is_pending(&self, source: NonZeroU32) -> Result<bool, PlicError> {
        self.irq_handler().is_pending(source)
    }

    /// Enable interrupt `source` in `context`.
    ///
    /// See §6.
    #[inline]
    pub fn enable(&mut self, source: NonZeroU32, ctx: usize) -> Result<(), PlicError> {
        self.irq_handler().enable(source, ctx)
    }

    /// Disable interrupt `source` in `context`.
    ///
    /// See §6.
    #[inline]
    pub fn disable(&mut self, source: NonZeroU32, ctx: usize) -> Result<(), PlicError> {
        self.irq_handler().disable(source, ctx)
    }

    /// Check if interrupt `source` is enabled in `context`.
    ///
    /// See §6.
    #[inline]
    pub fn is_enabled(&self, source: NonZeroU32, ctx: usize) -> Result<bool, PlicError> {
        self.irq_handler().is_enabled(source, ctx)
    }

    /// Get interrupt threshold in `context`.
    ///
    /// See §7.
    #[inline]
    pub fn get_threshold(&self, ctx: usize) -> Result<u32, PlicError> {
        self.irq_handler().get_threshold(ctx)
    }

    /// Set interrupt threshold for `context` to `value`.
    ///
    /// See §7.
    #[inline]
    pub fn set_threshold(&mut self, ctx: usize, value: u32) -> Result<(), PlicError> {
        self.irq_handler().set_threshold(ctx, value)
    }

    /// Probe maximum supported threshold value the `context` supports.
    #[inline]
    pub fn probe_threshold_bits(&mut self, ctx: usize) -> Result<u32, PlicError> {
        self.irq_handler().probe_threshold_bits(ctx)
    }

    /// Claim an interrupt in `context`, returning its source.
    ///
    /// It is always legal for a hart to perform a claim even if `EIP` is not set.
    /// A hart could set threshold to maximum to disable interrupt notification, but it does not mean
    /// interrupt source has stopped to send interrupt signals. In this case, hart would instead
    /// poll for active interrupt by periodically calling the `claim` function.
    ///
    /// See §8.
    #[inline]
    pub fn claim(&mut self, ctx: usize) -> Result<Option<NonZeroU32>, PlicError> {
        self.irq_handler().claim(ctx)
    }

    /// Mark that interrupt identified by `source` is completed in `context`.
    ///
    /// See §9.
    #[inline]
    pub fn complete(&mut self, ctx: usize, source: NonZeroU32) -> Result<(), PlicError> {
        self.irq_handler().complete(ctx, source)
    }
}

impl PlicIrqHandler {
    fn priority_offset(source: NonZeroU32) -> Result<usize, PlicError> {
        let source = source.get() as usize;
        if source == 0 || source >= SOURCE_COUNT {
            return Err(PlicError::InvalidSource);
        }
        Ok(PRIORITY_BASE + source * core::mem::size_of::<u32>())
    }

    fn pending_offset(source: NonZeroU32) -> Result<usize, PlicError> {
        let source = source.get() as usize;
        if source == 0 || source >= SOURCE_COUNT {
            return Err(PlicError::InvalidSource);
        }
        Ok(PENDING_BASE + (source / U32_BITS) * core::mem::size_of::<u32>())
    }

    fn enable_offset(context: usize, source: NonZeroU32) -> Result<usize, PlicError> {
        let source = source.get() as usize;
        if source == 0 || source >= SOURCE_COUNT {
            return Err(PlicError::InvalidSource);
        }
        if context >= CONTEXT_COUNT {
            return Err(PlicError::InvalidContext);
        }
        Ok(ENABLE_BASE
            + context * ENABLE_CONTEXT_STRIDE
            + (source / U32_BITS) * core::mem::size_of::<u32>())
    }

    fn context_offset(context: usize) -> Result<usize, PlicError> {
        if context >= CONTEXT_COUNT {
            return Err(PlicError::InvalidContext);
        }
        Ok(CONTEXT_BASE + context * CONTEXT_STRIDE)
    }

    fn read_u32(&self, offset: usize) -> Result<u32, PlicError> {
        let end = offset
            .checked_add(core::mem::size_of::<u32>())
            .ok_or(PlicError::MmioTooSmall)?;
        if end > self.size {
            return Err(PlicError::MmioTooSmall);
        }
        // SAFETY: the checked range lies inside the mapping described by
        // `base`/`size`; the register is volatile MMIO.
        Ok(unsafe { (self.base.as_ptr().add(offset) as *const u32).read_volatile() })
    }

    fn write_u32(&self, offset: usize, value: u32) -> Result<(), PlicError> {
        let end = offset
            .checked_add(core::mem::size_of::<u32>())
            .ok_or(PlicError::MmioTooSmall)?;
        if end > self.size {
            return Err(PlicError::MmioTooSmall);
        }
        // SAFETY: the checked range lies inside the mapping described by
        // `base`/`size`; the register is volatile MMIO.
        unsafe { (self.base.as_ptr().add(offset) as *mut u32).write_volatile(value) };
        Ok(())
    }

    fn read_modify_write_u32(&self, offset: usize, mask: u32, value: u32) -> Result<(), PlicError> {
        let current = self.read_u32(offset)?;
        self.write_u32(offset, (current & !mask) | (value & mask))
    }

    /// Initialize the PLIC by context, setting the priority threshold to 0.
    pub fn init_by_context(&self, ctx: usize) -> Result<(), PlicError> {
        let offset = Self::context_offset(ctx)? + CONTEXT_THRESHOLD_OFFSET;
        self.write_u32(offset, 0)
    }

    /// Reset the PLIC context to a kernel-owned baseline.
    pub fn reset_context(&self, ctx: usize) -> Result<(), PlicError> {
        self.disable_context_sources(ctx)?;
        self.init_by_context(ctx)
    }

    /// Disable all interrupt sources by clearing their priorities.
    pub fn disable_all_sources(&self, sources: usize) -> Result<(), PlicError> {
        if sources >= SOURCE_COUNT {
            return Err(PlicError::InvalidSource);
        }
        for source in 1..=sources {
            let source = NonZeroU32::new(source as u32).expect("source starts at one");
            self.set_priority(source, 0)?;
        }
        Ok(())
    }

    /// Disable every interrupt source in the given context.
    pub fn disable_context_sources(&self, ctx: usize) -> Result<(), PlicError> {
        Self::context_offset(ctx)?;
        let row = ENABLE_BASE + ctx * ENABLE_CONTEXT_STRIDE;
        for word in 0..(SOURCE_COUNT / U32_BITS) {
            self.write_u32(row + word * core::mem::size_of::<u32>(), 0)?;
        }
        Ok(())
    }

    /// Sets priority for interrupt `source` to `value`.
    #[inline]
    pub fn set_priority(&self, source: NonZeroU32, value: u32) -> Result<(), PlicError> {
        let offset = Self::priority_offset(source)?;
        self.write_u32(offset, value)
    }

    /// Gets priority for interrupt `source`.
    #[inline]
    pub fn get_priority(&self, source: NonZeroU32) -> Result<u32, PlicError> {
        let offset = Self::priority_offset(source)?;
        self.read_u32(offset)
    }

    /// Probe maximum level of priority for interrupt `source`.
    #[inline]
    pub fn probe_priority_bits(&self, source: NonZeroU32) -> Result<u32, PlicError> {
        let offset = Self::priority_offset(source)?;
        self.write_u32(offset, !0)?;
        self.read_u32(offset)
    }

    /// Check if interrupt `source` is pending.
    #[inline]
    pub fn is_pending(&self, source: NonZeroU32) -> Result<bool, PlicError> {
        let offset = Self::pending_offset(source)?;
        let field = 1u32 << (source.get() % U32_BITS as u32);
        Ok(self.read_u32(offset)? & field != 0)
    }

    /// Enable interrupt `source` in `context`.
    #[inline]
    pub fn enable(&self, source: NonZeroU32, ctx: usize) -> Result<(), PlicError> {
        let offset = Self::enable_offset(ctx, source)?;
        let field = 1u32 << (source.get() % U32_BITS as u32);
        self.read_modify_write_u32(offset, field, field)
    }

    /// Disable interrupt `source` in `context`.
    #[inline]
    pub fn disable(&self, source: NonZeroU32, ctx: usize) -> Result<(), PlicError> {
        let offset = Self::enable_offset(ctx, source)?;
        let field = 1u32 << (source.get() % U32_BITS as u32);
        self.read_modify_write_u32(offset, field, 0)
    }

    /// Check if interrupt `source` is enabled in `context`.
    #[inline]
    pub fn is_enabled(&self, source: NonZeroU32, ctx: usize) -> Result<bool, PlicError> {
        let offset = Self::enable_offset(ctx, source)?;
        let field = 1u32 << (source.get() % U32_BITS as u32);
        Ok(self.read_u32(offset)? & field != 0)
    }

    /// Get interrupt threshold in `context`.
    #[inline]
    pub fn get_threshold(&self, ctx: usize) -> Result<u32, PlicError> {
        let offset = Self::context_offset(ctx)? + CONTEXT_THRESHOLD_OFFSET;
        self.read_u32(offset)
    }

    /// Set interrupt threshold for `context` to `value`.
    #[inline]
    pub fn set_threshold(&self, ctx: usize, value: u32) -> Result<(), PlicError> {
        let offset = Self::context_offset(ctx)? + CONTEXT_THRESHOLD_OFFSET;
        self.write_u32(offset, value)
    }

    /// Probe maximum supported threshold value the `context` supports.
    #[inline]
    pub fn probe_threshold_bits(&self, ctx: usize) -> Result<u32, PlicError> {
        let offset = Self::context_offset(ctx)? + CONTEXT_THRESHOLD_OFFSET;
        self.write_u32(offset, !0)?;
        self.read_u32(offset)
    }

    /// Claim an interrupt in `context`, returning its source.
    #[inline]
    pub fn claim(&self, ctx: usize) -> Result<Option<NonZeroU32>, PlicError> {
        let offset = Self::context_offset(ctx)? + CONTEXT_CLAIM_COMPLETE_OFFSET;
        Ok(NonZeroU32::new(self.read_u32(offset)?))
    }

    /// Mark that interrupt identified by `source` is completed in `context`.
    #[inline]
    pub fn complete(&self, ctx: usize, source: NonZeroU32) -> Result<(), PlicError> {
        if source.get() as usize >= SOURCE_COUNT {
            return Err(PlicError::InvalidSource);
        }
        let offset = Self::context_offset(ctx)? + CONTEXT_CLAIM_COMPLETE_OFFSET;
        self.write_u32(offset, source.get())
    }
}
