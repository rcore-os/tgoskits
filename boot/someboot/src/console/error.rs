use page_table_generic::PagingError;

/// Diagnostics may be captured in the boot mapping and read after it is gone.
/// Keep this record and its payloads free of pointers into either mapping.
#[derive(Debug, thiserror::Error)]
pub(super) enum BootConsoleFailure {
    #[error("EARLY_UART_INIT_FAILED reason={0}")]
    Initialize(EarlyUartInitError),
    #[error("{0}")]
    Mapping(UartMappingFailure<EarlyUartMappingError>),
    #[error("EARLY_UART_RELOCATION_FAILED phase=rebind phys={phys:#x} reason={reason}")]
    Rebind {
        phys: usize,
        reason: EarlyUartRebindError,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("EARLY_UART_RELOCATION_FAILED phase=mapping phys={phys:#x} reason={error}")]
pub(super) struct UartMappingFailure<E> {
    pub(super) phys: usize,
    pub(super) error: E,
}

impl From<UartMappingFailure<PagingError>> for BootConsoleFailure {
    fn from(failure: UartMappingFailure<PagingError>) -> Self {
        Self::Mapping(UartMappingFailure {
            phys: failure.phys,
            error: failure.error.into(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum EarlyUartInitError {
    #[error("unsupported earlycon I/O mode")]
    UnsupportedIoMode,
    #[error("earlycon requires a base address")]
    MissingBaseAddress,
    #[cfg(target_arch = "x86_64")]
    #[error("invalid earlycon I/O port")]
    InvalidIoPort,
    #[error("unsupported earlycon UART or I/O mode")]
    UnsupportedUartOrIoMode,
    #[error("Invalid io_type for ns16550 earlycon")]
    Ns16550IoMode,
    #[error("Invalid ns16550 MMIO register layout")]
    InvalidNs16550Layout,
    #[cfg(any(not(any(target_arch = "riscv32", target_arch = "riscv64")), test))]
    #[error("DTB stdout path does not resolve to a supported UART window")]
    InvalidDtbStdout,
    #[cfg(all(
        target_has_atomic = "64",
        not(any(target_arch = "riscv32", target_arch = "riscv64"))
    ))]
    #[error("invalid ACPI SPCR table length or address")]
    InvalidSpcrTable,
    #[cfg(all(
        target_has_atomic = "64",
        not(any(target_arch = "riscv32", target_arch = "riscv64"))
    ))]
    #[error("truncated ACPI SPCR address")]
    TruncatedSpcrAddress,
    #[cfg(all(
        target_has_atomic = "64",
        not(any(target_arch = "riscv32", target_arch = "riscv64"))
    ))]
    #[error("invalid ACPI SPCR register address")]
    InvalidSpcrRegister,
    #[cfg(all(
        target_has_atomic = "64",
        not(any(target_arch = "riscv32", target_arch = "riscv64"))
    ))]
    #[error("truncated ACPI SPCR clock")]
    TruncatedSpcrClock,
    #[cfg(all(
        target_has_atomic = "64",
        not(any(target_arch = "riscv32", target_arch = "riscv64"))
    ))]
    #[error("unsupported ACPI SPCR MMIO access size")]
    UnsupportedSpcrAccessSize,
    #[cfg(all(
        target_has_atomic = "64",
        not(any(target_arch = "riscv32", target_arch = "riscv64"))
    ))]
    #[error("invalid ACPI SPCR UART layout")]
    InvalidSpcrUartLayout,
    #[cfg(all(target_arch = "x86_64", target_has_atomic = "64"))]
    #[error("invalid ACPI SPCR I/O port range")]
    InvalidSpcrIoPort,
    #[cfg(all(
        target_has_atomic = "64",
        not(any(target_arch = "riscv32", target_arch = "riscv64"))
    ))]
    #[error("unsupported ACPI SPCR UART or register access")]
    UnsupportedSpcrUart,
    #[cfg(all(
        target_has_atomic = "64",
        not(any(target_arch = "riscv32", target_arch = "riscv64"))
    ))]
    #[error("invalid ACPI SPCR MMIO address")]
    InvalidSpcrMmioAddress,
    #[error("invalid boot MMIO page range")]
    InvalidMmioPageRange,
    #[error("UART overlaps the kernel image mapping")]
    KernelImageConflict,
    #[cfg(target_arch = "x86_64")]
    #[error("UART shares pages with the AP trampoline")]
    ApTrampolineConflict,
    #[error("UART shares pages with boot data")]
    BootDataConflict,
    #[error("UART pages cannot be separated from ACPI tables")]
    AcpiTableConflict,
    #[error("UART shares pages with EFI memory")]
    FirmwareMemoryConflict,
    #[error("UART overlaps RAM described by the device tree")]
    RamConflict,
    #[error("UART pages conflict with the boot memory map")]
    MemoryMapConflict,
    #[error("invalid PL011 MMIO register window")]
    InvalidPl011Window,
    #[error("invalid NS16550 MMIO register window")]
    InvalidNs16550Window,
    #[error("PL011 earlycon did not become idle")]
    Pl011Busy,
    #[error("invalid UART address")]
    InvalidUartAddress,
    #[error("boot console is unavailable")]
    ConsoleUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(super) enum EarlyUartRebindError {
    #[error("invalid final UART address")]
    InvalidFinalAddress,
    #[error("invalid NS16550 window")]
    Ns16550Window,
    #[error("invalid PL011 window")]
    Pl011Window,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum EarlyUartMappingError {
    #[error("Memory allocation failed")]
    NoMemory,
    #[error("Address alignment error")]
    Alignment,
    #[error(
        "Mapping conflict: virtual address {vaddr:#x} already mapped to physical address \
         {existing_paddr:#x}"
    )]
    Conflict { vaddr: usize, existing_paddr: usize },
    #[error("Address overflow detected")]
    AddressOverflow,
    #[error("Invalid mapping size")]
    InvalidSize,
    #[error("Page table hierarchy error")]
    Hierarchy,
    #[error("Invalid address range")]
    InvalidRange,
    #[error("Address not mapped")]
    NotMapped,
    #[error("Huge split deposit is stale for virtual address {vaddr:#x}")]
    StaleHugeSplit { vaddr: usize },
    #[error("Page-table map deposit is stale for virtual address {vaddr:#x}")]
    StaleMapDeposit { vaddr: usize },
    #[error("Break-before-make requires a confirmed translation domain")]
    BreakBeforeMakeDomainUnavailable,
    #[error("Break-before-make translation shootdown failed")]
    BreakBeforeMakeShootdownFailed,
    #[error("Restored huge-split table requires remote TLB confirmation")]
    UnconfirmedHugeSplitRetirement,
}

impl From<PagingError> for EarlyUartMappingError {
    fn from(error: PagingError) -> Self {
        match error {
            PagingError::NoMemory => Self::NoMemory,
            PagingError::AlignmentError { .. } => Self::Alignment,
            PagingError::MappingConflict {
                vaddr,
                existing_paddr,
            } => Self::Conflict {
                vaddr: vaddr.as_usize(),
                existing_paddr: existing_paddr.as_usize(),
            },
            PagingError::AddressOverflow { .. } => Self::AddressOverflow,
            PagingError::InvalidSize { .. } => Self::InvalidSize,
            PagingError::HierarchyError { .. } => Self::Hierarchy,
            PagingError::InvalidRange { .. } => Self::InvalidRange,
            PagingError::NotMapped => Self::NotMapped,
            PagingError::StaleHugeSplit { vaddr } => Self::StaleHugeSplit {
                vaddr: vaddr.as_usize(),
            },
            PagingError::StaleMapDeposit { vaddr } => Self::StaleMapDeposit {
                vaddr: vaddr.as_usize(),
            },
            PagingError::BreakBeforeMakeDomainUnavailable => Self::BreakBeforeMakeDomainUnavailable,
            PagingError::BreakBeforeMakeShootdownFailed => Self::BreakBeforeMakeShootdownFailed,
            PagingError::UnconfirmedHugeSplitRetirement => Self::UnconfirmedHugeSplitRetirement,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_diagnostics_format_saved_error_categories() {
        let initialization = BootConsoleFailure::Initialize(EarlyUartInitError::UnsupportedIoMode);
        assert_eq!(
            format!("{initialization}"),
            "EARLY_UART_INIT_FAILED reason=unsupported earlycon I/O mode",
        );

        let cases = [
            (
                PagingError::alignment_error("boot detail"),
                "Address alignment error",
            ),
            (
                PagingError::address_overflow("boot detail"),
                "Address overflow detected",
            ),
            (
                PagingError::invalid_size("boot detail"),
                "Invalid mapping size",
            ),
            (
                PagingError::hierarchy_error("boot detail"),
                "Page table hierarchy error",
            ),
            (
                PagingError::invalid_range("boot detail"),
                "Invalid address range",
            ),
            (
                PagingError::mapping_conflict(0x1000.into(), 0x2000.into()),
                "Mapping conflict: virtual address 0x1000 already mapped to physical address \
                 0x2000",
            ),
        ];
        for (error, message) in cases {
            let live = UartMappingFailure {
                phys: 0x9000000,
                error,
            };
            let failure = BootConsoleFailure::from(live);
            assert_eq!(
                format!("{failure}"),
                format!(
                    "EARLY_UART_RELOCATION_FAILED phase=mapping phys=0x9000000 reason={message}"
                ),
            );
        }
    }
}
