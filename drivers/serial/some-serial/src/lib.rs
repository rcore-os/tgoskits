#![no_std]

//! # Some Serial - 嵌入式串口驱动集合
//!
//! 本库提供统一的串口驱动接口，支持多种硬件平台：
//! - ARM PL011 UART
//! - NS16550/16450 UART（IO Port、MMIO 和 DesignWare APB 版本）
//!
//! ## 特性
//!
//! - 🏗️ 统一抽象接口 - 驱动层只提供 UART 寄存器语义，运行期队列由 OS runtime 提供
//! - 🛡️ 无标准库设计 (`no_std`) - 适用于裸机和嵌入式系统
//! - 📦 模块化架构 - 每个驱动独立模块，按需选择
//! - 🔒 类型安全 - 使用 Rust 类型系统确保内存安全
//! - ⚡ 高性能 - 零拷贝数据传输，直接硬件访问
//!
//! ## 支持的驱动
//!
//! ### ARM PL011 UART
//! - 广泛用于 ARM Cortex-A、Cortex-M、Cortex-R 系列
//! - 支持 FIFO、中断、回环等完整功能
//!
//! ### NS16550/16450 UART
//! - 经典 PC 串口控制器，广泛兼容
//! - 支持 IO Port（x86_64）、MMIO（通用）和 DesignWare APB 访问方式
//! - 支持 16 字节 FIFO 缓冲
//!
//! ## 快速开始
//!
//! ```rust,no_run
//! use core::ptr::NonNull;
//!
//! use some_serial::{Config, PollingUart as _, UartPort as _, ns16550::Ns16550, pl011::Pl011};
//!
//! // 选择合适的驱动
//! #[cfg(target_arch = "aarch64")]
//! let mut uart = Pl011::new(NonNull::new(0x9000000 as *mut u8).unwrap(), 24_000_000);
//!
//! #[cfg(not(target_arch = "aarch64"))]
//! let mut uart = Ns16550::new_mmio(NonNull::new(0x9000000 as *mut u8).unwrap(), 1_843_200, 1);
//!
//! // 配置串口
//! let config = Config::new()
//!     .baudrate(115200)
//!     .data_bits(some_serial::DataBits::Eight)
//!     .stop_bits(some_serial::StopBits::One)
//!     .parity(some_serial::Parity::None);
//!
//! uart.startup(&config).unwrap();
//!
//! while !uart.poll_status().tx_ready() {
//!     core::hint::spin_loop();
//! }
//! uart.write_byte(b'h');
//! ```

#[cfg(test)]
extern crate std;

#[cfg(target_arch = "x86_64")]
pub mod debugcon;
pub mod esp32;
pub mod ns16550;
pub mod pl011;

use bitflags::bitflags;

/// Allocation-free polling interface used by early consoles.
pub trait PollingUart {
    /// Samples the UART status registers without blocking.
    fn poll_status(&mut self) -> PollingEvent;

    /// Writes one byte to the transmit register without checking readiness.
    fn write_byte(&mut self, byte: u8);

    /// Consumes one receive byte or line error indicated by `status`.
    ///
    /// Returns `None` when the status carries neither received data nor a
    /// latched receive error.
    fn read_byte(&mut self, status: PollingEvent) -> Option<Result<u8, TransferError>>;
}

bitflags! {
    /// Snapshot of polling UART readiness and receive error conditions.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PollingEvent: u32 {
        /// At least one received byte is available.
        const RX_READY = 0x01;
        /// The transmitter can accept at least one byte.
        const TX_READY = 0x02;
        /// A framing, parity, break, or overrun receive error is pending.
        const RX_ERROR = 0x04;
        /// A transmit-side error is pending.
        const TX_ERROR = 0x08;
        /// The receive FIFO overran before the next byte was read.
        const OVERRUN = 0x10;
        /// A modem-status change is pending.
        const MODEM_STATUS = 0x20;
    }
}

impl PollingEvent {
    /// Returns true when received data is available.
    pub const fn rx_ready(self) -> bool {
        self.contains(Self::RX_READY)
    }

    /// Returns true when the transmitter can accept data.
    pub const fn tx_ready(self) -> bool {
        self.contains(Self::TX_READY)
    }

    /// Returns true when a receive error or FIFO overrun is pending.
    pub const fn rx_error(self) -> bool {
        self.intersects(Self::RX_ERROR.union(Self::OVERRUN))
    }
}

/// Backwards-compatible alias for [`PollingEvent`].
pub type SerialEvent = PollingEvent;

/// Direction of a UART polling check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialDirection {
    /// Receive path (`RBR`/RX FIFO).
    Input,
    /// Transmit path (`THR`/TX FIFO).
    Output,
}

/// Byte-level UART transfer failures.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferError {
    /// The receive FIFO overran, carrying the byte read from the data register.
    #[error("data overrun by `{0:#x}`")]
    Overrun(#[doc = "Byte read from the receive register when overrun was detected."] u8),
    /// The received frame failed parity checking.
    #[error("parity error")]
    Parity,
    /// The received frame had an invalid stop bit.
    #[error("framing error")]
    Framing,
    /// The receive line was held in the break condition.
    #[error("break condition")]
    Break,
    /// The serial endpoint is closed.
    #[error("serial closed")]
    Closed,
}

/// Transfer failure together with the number of bytes already transferred.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
#[error("transfer error after transferring {bytes_transferred} bytes: {kind}")]
pub struct TransBytesError {
    /// Number of bytes placed in the caller's buffer before the operation stopped.
    pub bytes_transferred: usize,
    /// Underlying byte-level failure.
    #[source]
    pub kind: TransferError,
}

// Runtime capability types are re-exported for concrete driver consumers.
pub use rdif_serial::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transferred_byte_error_preserves_transfer_source() {
        let error = TransBytesError {
            bytes_transferred: 7,
            kind: TransferError::Framing,
        };

        assert!(core::error::Error::source(&error).is_some());
    }
}
