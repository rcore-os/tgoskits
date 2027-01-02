//! Cross-platform stdout/stderr tee for QEMU success contracts and scoped console observers.
//!
//! The target's output is forwarded unchanged.  This module does not retain
//! blocks, write diagnostic logs, or resolve symbols on the host.

use std::io;

#[cfg(unix)]
mod platform {
    use std::{
        fs::File,
        io::{self, Read, Write},
        os::unix::io::FromRawFd,
        thread::JoinHandle,
    };

    use super::OutputChunkCallback;

    struct PipeEnds {
        read_fd: i32,
        write_fd: i32,
    }

    impl PipeEnds {
        fn new() -> io::Result<Self> {
            let mut fds = [0i32; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                read_fd: fds[0],
                write_fd: fds[1],
            })
        }

        fn into_read_fd(mut self) -> i32 {
            self.write_fd = -1;
            let fd = self.read_fd;
            self.read_fd = -1;
            fd
        }
    }

    impl Drop for PipeEnds {
        fn drop(&mut self) {
            for fd in [self.read_fd, self.write_fd] {
                if fd >= 0 {
                    unsafe { libc::close(fd) };
                }
            }
        }
    }

    struct InstallRollback {
        saved_stdout: i32,
        saved_stderr: i32,
        tee_out: i32,
        redirected: bool,
    }

    impl InstallRollback {
        fn new() -> io::Result<Self> {
            let saved_stdout = unsafe { libc::dup(libc::STDOUT_FILENO) };
            let saved_stderr = unsafe { libc::dup(libc::STDERR_FILENO) };
            if saved_stdout < 0 || saved_stderr < 0 {
                let error = io::Error::last_os_error();
                if saved_stdout >= 0 {
                    unsafe { libc::close(saved_stdout) };
                }
                if saved_stderr >= 0 {
                    unsafe { libc::close(saved_stderr) };
                }
                return Err(error);
            }
            let tee_out = unsafe { libc::dup(saved_stdout) };
            if tee_out < 0 {
                let error = io::Error::last_os_error();
                unsafe {
                    libc::close(saved_stdout);
                    libc::close(saved_stderr);
                }
                return Err(error);
            }
            Ok(Self {
                saved_stdout,
                saved_stderr,
                tee_out,
                redirected: false,
            })
        }

        fn take_tee_out(&mut self) -> i32 {
            let fd = self.tee_out;
            self.tee_out = -1;
            fd
        }

        fn into_guard(mut self) -> (i32, i32) {
            self.redirected = false;
            let values = (self.saved_stdout, self.saved_stderr);
            std::mem::forget(self);
            values
        }
    }

    impl Drop for InstallRollback {
        fn drop(&mut self) {
            if self.redirected {
                unsafe {
                    libc::dup2(self.saved_stdout, libc::STDOUT_FILENO);
                    libc::dup2(self.saved_stderr, libc::STDERR_FILENO);
                }
            }
            for fd in [self.saved_stdout, self.saved_stderr, self.tee_out] {
                if fd >= 0 {
                    unsafe { libc::close(fd) };
                }
            }
        }
    }

    pub(super) struct PlatformGuard {
        saved_stdout: i32,
        saved_stderr: i32,
        reader: Option<JoinHandle<io::Result<()>>>,
    }

    pub(super) fn install(mut on_chunk: Option<OutputChunkCallback>) -> io::Result<PlatformGuard> {
        let mut rollback = InstallRollback::new()?;
        let mut pipe = PipeEnds::new()?;
        if unsafe { libc::dup2(pipe.write_fd, libc::STDOUT_FILENO) } < 0
            || unsafe { libc::dup2(pipe.write_fd, libc::STDERR_FILENO) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        unsafe { libc::close(pipe.write_fd) };
        pipe.write_fd = -1;
        rollback.redirected = true;

        let pipe_read = pipe.into_read_fd();
        let tee_out = rollback.take_tee_out();
        let reader = std::thread::spawn(move || {
            let mut pipe = unsafe { File::from_raw_fd(pipe_read) };
            let mut terminal = unsafe { File::from_raw_fd(tee_out) };
            let mut buffer = [0u8; 8192];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        let chunk = &buffer[..count];
                        if let Some(callback) = on_chunk.as_mut() {
                            callback(chunk);
                        }
                        terminal.write_all(chunk)?;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            terminal.flush()
        });
        let (saved_stdout, saved_stderr) = rollback.into_guard();
        Ok(PlatformGuard {
            saved_stdout,
            saved_stderr,
            reader: Some(reader),
        })
    }

    impl Drop for PlatformGuard {
        fn drop(&mut self) {
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            unsafe {
                libc::dup2(self.saved_stdout, libc::STDOUT_FILENO);
                libc::dup2(self.saved_stderr, libc::STDERR_FILENO);
                libc::close(self.saved_stdout);
                libc::close(self.saved_stderr);
            }
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::{
        fs::File,
        io::{self, Read, Write},
        os::windows::io::{BorrowedHandle, FromRawHandle, OwnedHandle},
        thread::JoinHandle,
    };

    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle},
            Pipes::CreatePipe,
        },
    };

    use super::OutputChunkCallback;

    pub(super) struct PlatformGuard {
        orig_stdout: HANDLE,
        orig_stderr: HANDLE,
        pipe_write: Option<OwnedHandle>,
        reader: Option<JoinHandle<io::Result<()>>>,
    }

    pub(super) fn install(mut on_chunk: Option<OutputChunkCallback>) -> io::Result<PlatformGuard> {
        let mut read_handle = INVALID_HANDLE_VALUE;
        let mut write_handle = INVALID_HANDLE_VALUE;
        // SAFETY: Both output pointers are valid and writable; null attributes
        // request the default non-inheritable handles.
        if unsafe { CreatePipe(&mut read_handle, &mut write_handle, std::ptr::null_mut(), 0) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Successful CreatePipe transferred two distinct, valid handles
        // to us. These owners close them on every return path.
        let mut pipe = unsafe { File::from_raw_handle(read_handle) };
        let pipe_write = unsafe { OwnedHandle::from_raw_handle(write_handle) };
        // SAFETY: GetStdHandle takes only the documented standard handle IDs.
        let orig_stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        let orig_stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
        if [orig_stdout, orig_stderr]
            .iter()
            .any(|handle| handle.is_null() || *handle == INVALID_HANDLE_VALUE)
        {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "standard output handles are unavailable",
            ));
        }
        // SAFETY: The process owns this validated standard handle. Duplicate it
        // before redirecting stdout so the reader never closes the original.
        let mut terminal =
            File::from(unsafe { BorrowedHandle::borrow_raw(orig_stdout) }.try_clone_to_owned()?);
        let mut guard = PlatformGuard {
            orig_stdout,
            orig_stderr,
            pipe_write: Some(pipe_write),
            reader: None,
        };
        // SAFETY: The guard owns the live pipe writer and restores both process
        // handles if either redirection fails.
        if unsafe { SetStdHandle(STD_OUTPUT_HANDLE, write_handle) } == 0
            || unsafe { SetStdHandle(STD_ERROR_HANDLE, write_handle) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        guard.reader = Some(std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        let chunk = &buffer[..count];
                        if let Some(callback) = on_chunk.as_mut() {
                            callback(chunk);
                        }
                        terminal.write_all(chunk)?;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            terminal.flush()
        }));
        Ok(guard)
    }

    impl Drop for PlatformGuard {
        fn drop(&mut self) {
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            // SAFETY: These are borrowed process handles, never owned or closed
            // by the reader. Restore them before closing the pipe writer.
            unsafe {
                SetStdHandle(STD_OUTPUT_HANDLE, self.orig_stdout);
                SetStdHandle(STD_ERROR_HANDLE, self.orig_stderr);
            }
            drop(self.pipe_write.take());
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
        }
    }
}

pub(crate) type OutputChunkCallback = Box<dyn FnMut(&[u8]) + Send + 'static>;

pub(crate) struct QemuOutputCaptureGuard {
    #[allow(dead_code)]
    inner: platform::PlatformGuard,
}

impl QemuOutputCaptureGuard {
    pub(crate) fn install(
        success_output: Option<crate::support::qemu_success::QemuSuccessOutput>,
    ) -> io::Result<Self> {
        let on_chunk = success_output.map(|output| {
            Box::new(move |chunk: &[u8]| output.append(chunk)) as OutputChunkCallback
        });
        Ok(Self {
            inner: platform::install(on_chunk)?,
        })
    }

    pub(crate) fn install_with_callback<F>(mut on_chunk: F) -> io::Result<Self>
    where
        F: FnMut(&[u8]) + Send + 'static,
    {
        Ok(Self {
            inner: platform::install(Some(Box::new(move |chunk| on_chunk(chunk))))?,
        })
    }
}
