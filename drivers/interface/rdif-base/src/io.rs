use alloc::boxed::Box;
use core::{fmt::Display, future, task::Poll};

pub use async_trait::async_trait;

/// Asynchronous and blocking byte-stream reads from a device.
#[async_trait]
pub trait Read {
    /// Read data from the device.
    fn read(&mut self, buf: &mut [u8]) -> Result;

    /// Reads exactly `buf.len()` bytes, blocking and retrying interrupted
    /// operations until the buffer is filled or a non-interrupted error occurs.
    ///
    /// On error, [`Error::success_pos`] reports how many bytes were read before
    /// the failure.
    fn read_all_blocking(&mut self, buf: &mut [u8]) -> Result {
        let mut n = 0;
        while n < buf.len() {
            let tmp = &mut buf[n..];
            if let Err(mut e) = self.read(tmp) {
                n += e.success_pos;
                if matches!(e.kind, ErrorKind::Interrupted) {
                    continue;
                } else {
                    e.success_pos = n;
                    return Err(e);
                }
            } else {
                n += tmp.len();
            }
        }

        Ok(())
    }

    /// Asynchronously reads until `buf` is completely filled, retrying
    /// interrupted operations across polls.
    ///
    /// On error, [`Error::success_pos`] reports how many bytes were read before
    /// the failure.
    async fn read_all(&mut self, buf: &mut [u8]) -> Result {
        let mut n = 0;
        future::poll_fn(move |cx| {
            let tmp = &mut buf[n..];
            if let Err(mut e) = self.read(tmp) {
                n += e.success_pos;
                if !matches!(e.kind, ErrorKind::Interrupted) {
                    e.success_pos = n;
                    return Poll::Ready(Err(e));
                }
            } else {
                n += tmp.len();
            }
            if n == buf.len() {
                Poll::Ready(Ok(()))
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await
    }
}

/// Asynchronous and blocking byte-stream writes to a device.
#[async_trait]
pub trait Write {
    /// Write data to the device.
    fn write(&mut self, buf: &[u8]) -> Result;

    /// Writes all bytes in `buf`, blocking and retrying interrupted operations
    /// until every byte is written or a non-interrupted error occurs.
    ///
    /// On error, [`Error::success_pos`] reports how many bytes were written
    /// before the failure.
    fn write_all_blocking(&mut self, buf: &[u8]) -> Result {
        let mut n = 0;
        while n < buf.len() {
            let tmp = &buf[n..];
            if let Err(mut e) = self.write(tmp) {
                n += e.success_pos;
                if matches!(e.kind, ErrorKind::Interrupted) {
                    continue;
                } else {
                    e.success_pos = n;
                    return Err(e);
                }
            } else {
                n += tmp.len();
            }
        }
        Ok(())
    }

    /// Asynchronously writes all bytes in `buf`, retrying interrupted
    /// operations across polls.
    ///
    /// On error, [`Error::success_pos`] reports how many bytes were written
    /// before the failure.
    async fn write_all(&mut self, buf: &[u8]) -> Result {
        let mut n = 0;
        future::poll_fn(move |cx| {
            let tmp = &buf[n..];
            if let Err(mut e) = self.write(tmp) {
                n += e.success_pos;
                if !matches!(e.kind, ErrorKind::Interrupted) {
                    e.success_pos = n;
                    return Poll::Ready(Err(e));
                }
            } else {
                n += tmp.len();
            }
            if n == buf.len() {
                Poll::Ready(Ok(()))
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await
    }
}

/// Result type returned by RDIF stream I/O operations.
pub type Result<T = ()> = core::result::Result<T, Error>;

/// Io error
#[derive(Debug)]
pub struct Error {
    /// The kind of error
    pub kind: ErrorKind,
    /// The position of the valid data
    pub success_pos: usize,
}

impl Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "success pos {}, err:{}", self.success_pos, self.kind)
    }
}

impl core::error::Error for Error {}

/// Io error kind
#[derive(thiserror::Error, Debug)]
pub enum ErrorKind {
    /// A driver-specific error not represented by a more specific variant.
    #[error("Other error: {0}")]
    Other(#[doc = "The underlying source error."] Box<dyn core::error::Error>),
    /// The device is currently unavailable for I/O.
    #[error("Hardware not available")]
    NotAvailable,
    /// The peer closed the stream or the device rejected further writes.
    #[error("Broken pipe")]
    BrokenPipe,
    /// A required parameter was invalid.
    #[error("Invalid parameter: {name}")]
    InvalidParameter {
        /// Name of the invalid parameter, used for diagnostics.
        name: &'static str,
    },
    /// The input or device data was malformed or inconsistent.
    #[error("Invalid data")]
    InvalidData,
    /// The operation exceeded its allowed completion time.
    #[error("Timed out")]
    TimedOut,
    /// This operation was interrupted.
    ///
    /// Interrupted operations can typically be retried.
    #[error("Interrupted")]
    Interrupted,
    /// This operation is unsupported on this platform.
    ///
    /// This means that the operation can never succeed.
    #[error("Unsupported")]
    Unsupported,
    /// An operation could not be completed, because it failed
    /// to allocate enough memory.
    #[error("Out of memory")]
    OutOfMemory,
    /// An attempted write could not write any data.
    #[error("Write zero")]
    WriteZero,
}

#[cfg(test)]
mod test {

    use super::*;

    struct TRead;

    #[async_trait]
    impl Read for TRead {
        fn read(&mut self, buf: &mut [u8]) -> Result {
            const MAX: usize = 2;
            if !buf.is_empty() {
                buf[0] = 1;
            }
            if buf.len() > 1 {
                buf[1] = 1;
            }
            if buf.len() > MAX {
                return Err(Error {
                    kind: ErrorKind::Interrupted,
                    success_pos: MAX,
                });
            }
            Ok(())
        }
    }

    struct TWrite {
        data: [u8; 8],
        iter: usize,
    }

    impl TWrite {
        fn new() -> Self {
            Self {
                data: [0; 8],
                iter: 0,
            }
        }

        fn put(&mut self, data: u8) -> core::result::Result<(), ErrorKind> {
            if self.iter >= self.data.len() {
                return Err(ErrorKind::BrokenPipe);
            }
            self.data[self.iter] = data;
            self.iter += 1;
            Ok(())
        }
    }

    impl Write for TWrite {
        fn write(&mut self, buf: &[u8]) -> Result {
            const MAX: usize = 2;
            for (n, i) in (0..MAX.min(buf.len())).enumerate() {
                self.put(buf[i]).map_err(|e| Error {
                    kind: e,
                    success_pos: n,
                })?;
            }
            if buf.len() > MAX {
                return Err(Error {
                    kind: ErrorKind::Interrupted,
                    success_pos: MAX,
                });
            }

            Ok(())
        }
    }

    #[tokio::test]
    async fn test_async_r() {
        let mut buf = [0; 8];

        let buf = tokio::spawn(async move {
            let mut read = TRead;
            read.read_all(&mut buf).await.unwrap();
            buf
        })
        .await
        .unwrap();

        assert_eq!(buf, [1; 8]);
    }

    #[tokio::test]
    async fn test_async_w() {
        let buf = [1; 8];
        let mut w = TWrite::new();
        w.write_all(&buf).await.unwrap();

        assert_eq!(buf, w.data);
    }
}
