use alloc::sync::Arc;
use core::{any::Any, ffi::c_int, ops::Deref};

use axpoll::Readiness;
use flatten_objects::FlattenObjects;
use scope_local::scope_local;

use crate::{
    PosixError, PosixResult, ctypes,
    imp::stdio::{stdin, stdout},
    sync::Mutex,
};

pub const AX_FILE_LIMIT: usize = 1024;

// The allocation, not an fd slot, owns the file and its final-release signal.
// Type erasure and downcasting only change the view of this same Arc.
pub(super) struct OpenFile<T> {
    value: T,
    #[cfg(feature = "epoll")]
    close: axpoll::Source,
}

pub(super) trait ErasedFile: Any + Send + Sync {
    fn file(&self) -> &dyn FileLike;

    #[cfg(feature = "epoll")]
    fn close_source(&self) -> &axpoll::Source;
}

impl<T: FileLike> ErasedFile for OpenFile<T> {
    fn file(&self) -> &dyn FileLike {
        &self.value
    }

    #[cfg(feature = "epoll")]
    fn close_source(&self) -> &axpoll::Source {
        &self.close
    }
}

impl Readiness for dyn ErasedFile {
    fn poll_ready(&self, q: &mut axpoll::Query<'_>) -> axpoll::IoEvents {
        self.file().poll_ready(q)
    }
}

impl Deref for dyn ErasedFile {
    type Target = dyn FileLike;

    fn deref(&self) -> &Self::Target {
        self.file()
    }
}

impl<T> Deref for OpenFile<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

#[cfg(feature = "epoll")]
impl<T> Drop for OpenFile<T> {
    fn drop(&mut self) {
        self.close.notify_all(axpoll::IoEvents::HUP);
    }
}

pub(crate) struct FileDescriptor {
    file: Arc<dyn ErasedFile>,
    close_on_exec: bool,
    boot_console: bool,
}

#[allow(dead_code)]
pub trait FileLike: Any + Readiness + Send + Sync {
    fn read(&self, buf: &mut [u8]) -> PosixResult<usize>;
    fn write(&self, buf: &[u8]) -> PosixResult<usize>;
    fn stat(&self) -> PosixResult<ctypes::stat>;
    fn set_nonblocking(&self, nonblocking: bool) -> PosixResult;
}

scope_local! {
    pub(crate) static FD_TABLE: Arc<Mutex<FlattenObjects<FileDescriptor, AX_FILE_LIMIT>>> = Arc::new(Mutex::new({
        let mut fd_table = flatten_objects::FlattenObjects::new();
        fd_table
            .add_at(0, FileDescriptor::console(stdin()))
            .unwrap_or_else(|_| panic!()); // stdin
        fd_table
            .add_at(1, FileDescriptor::console(stdout()))
            .unwrap_or_else(|_| panic!()); // stdout
        fd_table
            .add_at(2, FileDescriptor::console(stdout()))
            .unwrap_or_else(|_| panic!()); // stderr
        fd_table
    }));
}

impl FileDescriptor {
    fn console(file: impl FileLike) -> Self {
        let mut entry = Self::new(file, false);
        entry.boot_console = true;
        entry
    }

    fn new(inner: impl FileLike, close_on_exec: bool) -> Self {
        Self {
            file: Arc::new(OpenFile {
                value: inner,
                #[cfg(feature = "epoll")]
                close: axpoll::Source::new(),
            }),
            close_on_exec,
            boot_console: false,
        }
    }
}

#[cfg(any(feature = "net", feature = "fs", feature = "epoll"))]
impl<T: FileLike> OpenFile<T> {
    pub(super) fn lookup(fd: c_int, mismatch: PosixError) -> PosixResult<Arc<Self>> {
        let file: Arc<dyn Any + Send + Sync> = get_file_like(fd)?;
        file.downcast::<Self>().map_err(|_| mismatch)
    }
}

pub(super) fn get_file_like(fd: c_int) -> PosixResult<Arc<dyn ErasedFile>> {
    current_fd_table()
        .lock()
        .get(fd as usize)
        .map(|entry| Arc::clone(&entry.file))
        .ok_or(PosixError::EBADF)
}

fn current_fd_table() -> Arc<Mutex<FlattenObjects<FileDescriptor, AX_FILE_LIMIT>>> {
    FD_TABLE.clone_current()
}

#[cfg(any(
    feature = "fs",
    feature = "net",
    feature = "epoll",
    feature = "eventfd"
))]
pub fn add_file_like(f: impl FileLike) -> PosixResult<c_int> {
    let entry = FileDescriptor::new(f, false);
    let result = current_fd_table().lock().add(entry);
    Ok(result.map_err(|_| PosixError::EMFILE)? as c_int)
}

/// Installs both endpoints with their descriptor flags under one table lock.
#[cfg(feature = "pipe")]
pub(super) fn add_file_like_pair(
    read_end: impl FileLike,
    write_end: impl FileLike,
    close_on_exec: bool,
) -> PosixResult<[c_int; 2]> {
    let read_end = FileDescriptor::new(read_end, close_on_exec);
    let write_end = FileDescriptor::new(write_end, close_on_exec);
    let table = current_fd_table();
    let mut table = table.lock();
    let read_fd = match table.add(read_end) {
        Ok(fd) => fd,
        Err(entry) => {
            drop(table);
            drop(entry);
            return Err(PosixError::EMFILE);
        }
    };
    match table.add(write_end) {
        Ok(write_fd) => Ok([read_fd as c_int, write_fd as c_int]),
        Err(write_entry) => {
            let read_entry = table.remove(read_fd).expect("new pipe endpoint must exist");
            drop(table);
            drop(read_entry);
            drop(write_entry);
            Err(PosixError::EMFILE)
        }
    }
}

/// Close a file by `fd`.
pub fn sys_close(fd: c_int) -> c_int {
    debug!("sys_close <= {fd}");
    syscall_body!(sys_close, {
        let table = current_fd_table();
        let mut table = table.lock();
        // Preserve the startup console policy only for the original slots.
        if table
            .get(fd as usize)
            .is_some_and(|entry| entry.boot_console)
        {
            return Ok(0);
        }
        let removed = table.remove(fd as usize).ok_or(PosixError::EBADF)?;
        drop(table);
        drop(removed);
        Ok(0)
    })
}

/// Duplicate a file descriptor.
pub fn sys_dup(old_fd: c_int) -> c_int {
    debug!("sys_dup <= {old_fd}");
    syscall_body!(sys_dup, dup_fd(old_fd, 0, false))
}

fn dup_fd(old_fd: c_int, minimum: usize, close_on_exec: bool) -> PosixResult<c_int> {
    let table = current_fd_table();
    let mut table = table.lock();
    let entry = table.get(old_fd as usize).ok_or(PosixError::EBADF)?;
    if minimum >= AX_FILE_LIMIT {
        return Err(PosixError::EINVAL);
    }
    let fd = (minimum..AX_FILE_LIMIT)
        .find(|fd| table.get(*fd).is_none())
        .ok_or(PosixError::EMFILE)?;
    let copy = entry.duplicate(close_on_exec);
    table
        .add_at(fd, copy)
        .unwrap_or_else(|_| panic!("vacant fd must remain free under the table lock"));
    Ok(fd as c_int)
}

/// Atomically replace `new_fd`, releasing the displaced file after unlock.
pub fn sys_dup2(old_fd: c_int, new_fd: c_int) -> c_int {
    debug!("sys_dup2 <= old_fd: {old_fd}, new_fd: {new_fd}");
    syscall_body!(sys_dup2, {
        let table = current_fd_table();
        let mut table = table.lock();
        let source = table.get(old_fd as usize).ok_or(PosixError::EBADF)?;
        if old_fd == new_fd {
            return Ok(old_fd);
        }
        if new_fd as usize >= AX_FILE_LIMIT {
            return Err(PosixError::EBADF);
        }
        let replacement = source.duplicate(false);
        let result = table.add_or_replace_at(new_fd as usize, replacement);
        drop(table);
        match result {
            Ok(_) => {}
            Err(Some(displaced)) => drop(displaced),
            Err(None) => return Err(PosixError::EBADF),
        }
        Ok(new_fd)
    })
}

impl FileDescriptor {
    fn duplicate(&self, close_on_exec: bool) -> Self {
        Self {
            file: self.file.clone(),
            close_on_exec,
            boot_console: false,
        }
    }
}

/// Manipulate file descriptor.
///
/// Descriptor flags belong to each fd, independently of the shared file.
pub fn sys_fcntl(fd: c_int, cmd: c_int, arg: usize) -> c_int {
    debug!("sys_fcntl <= fd: {fd} cmd: {cmd} arg: {arg}");
    syscall_body!(sys_fcntl, {
        #[allow(unreachable_patterns)]
        match cmd as u32 {
            ctypes::F_GETFD => {
                let table = current_fd_table();
                let table = table.lock();
                let entry = table.get(fd as usize).ok_or(PosixError::EBADF)?;
                Ok(if entry.close_on_exec {
                    ctypes::FD_CLOEXEC as c_int
                } else {
                    0
                })
            }
            ctypes::F_SETFD => {
                let table = current_fd_table();
                let mut table = table.lock();
                let entry = table.get_mut(fd as usize).ok_or(PosixError::EBADF)?;
                entry.close_on_exec = arg & ctypes::FD_CLOEXEC as usize != 0;
                Ok(0)
            }
            ctypes::F_DUPFD => dup_fd(fd, arg, false),
            ctypes::F_DUPFD_CLOEXEC => dup_fd(fd, arg, true),
            ctypes::F_SETFL => {
                get_file_like(fd)?.set_nonblocking(arg & (ctypes::O_NONBLOCK as usize) > 0)?;
                Ok(0)
            }
            _ => {
                warn!("unsupported fcntl parameters: cmd {cmd}");
                Ok(0)
            }
        }
    })
}
