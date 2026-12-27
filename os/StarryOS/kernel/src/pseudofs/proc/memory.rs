//! Per-task memory views, mappings and direct /proc/<pid>/mem access.

use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::{fmt::Write, mem::size_of};

use ax_memory_addr::{MemoryAddr, VirtAddr};
use ax_runtime::hal::paging::MappingFlags;
use axfs_ng_vfs::{DeviceId, VfsError, VfsResult};
use kernel_elf_parser::{AuxEntry, AuxType};
use zerocopy::IntoBytes;

use super::directory::{require_proc_task, upgrade_proc_task};
use crate::{
    mm::{MappingFileInfo, ProcessMemStats},
    pseudofs::DirectRwFsFileOps,
    task::{
        PidNumber, PidView, ProcessData, TaskStat, UserTaskRef, WeakUserTaskRef, current_user_task,
    },
};

pub(super) fn render_thread_maps(task: &WeakUserTaskRef) -> VfsResult<String> {
    let mut output = String::new();

    let task = match upgrade_proc_task(task) {
        Ok(Some(task)) => task,
        Ok(None) => return Ok(output),
        Err(error) => return Err(error),
    };

    let aspace = task
        .as_thread()
        .proc_data
        .pin_aspace()
        .map_err(VfsError::from)?;
    let mm = aspace.lock();

    for area in mm.vma_inspection_records().map_err(VfsError::from)? {
        let start = area.start();
        let end = area.end();
        let bi = area.file_info().clone();
        let MappingFileInfo {
            path,
            offset: file_offset,
            inode,
            dev,
            shared: is_shared,
        } = bi;

        let flag_end = if is_shared { 's' } else { 'p' };
        let flags = area.reported_flags();
        let perms = {
            let r = if flags.contains(MappingFlags::READ) {
                'r'
            } else {
                '-'
            };
            let w = if flags.contains(MappingFlags::WRITE) {
                'w'
            } else {
                '-'
            };
            let x = if flags.contains(MappingFlags::EXECUTE) {
                'x'
            } else {
                '-'
            };
            format!("{}{}{}{}", r, w, x, flag_end)
        };
        const ADDR_HEX_WIDTH: usize = core::mem::size_of::<usize>() * 2;
        const MAPS_COL_WIDTH: usize = 25 + core::mem::size_of::<usize>() * 6 - 1;
        let mut writer = SeqWriter::new(&mut output);

        let dev = dev.map(DeviceId).map(|dev| (dev.major(), dev.minor()));

        write!(
            &mut writer,
            "{:0width$x}-{:0width$x} {} {:08x} {:02x}:{:02x} {}",
            start.as_usize(),
            end.as_usize(),
            perms,
            file_offset.unwrap_or(0),
            dev.map(|(major, _)| major).unwrap_or(0),
            dev.map(|(_, minor)| minor).unwrap_or(0),
            inode.unwrap_or(0),
            width = ADDR_HEX_WIDTH,
        )
        .map_err(|_| VfsError::InvalidInput)?;
        writer.pad_to(MAPS_COL_WIDTH)?;
        if !path.is_empty() {
            writer.write_str(&path)?;
        }
        writer.newline()?;
    }

    Ok(output)
}

/// Render `/proc/[pid]/statm` (process memory in pages).
///
/// Fields (Linux order): `size resident shared text lib data dirty`.
/// psutil's `Process.memory_info()` parses the first 7 ints and computes
/// `memory_percent` from them; the file MUST exist and be parseable, or
/// psutil raises an *uncaught* `FileNotFoundError` (only NoSuchProcess /
/// AccessDenied / ZombieProcess / NotImplementedError are swallowed by
/// `Process.as_dict()`), crashing any `process_iter` (glances / top-likes).
///
/// `size` (VSS) is summed exactly from the mapped areas. `resident` (RSS) comes
/// from incremental address-space counters. `shared` is resident file + shmem
/// pages (Linux `MM_FILEPAGES + MM_SHMEMPAGES`), not VSS or mapcount. `lib`/
/// `dirty` are 0 (Linux also reports 0 for `lib`/`dirty` since 2.6); `text` and
/// `data` are derived from the areas' executable / writable flags.
pub(super) fn render_thread_statm(task: &WeakUserTaskRef) -> VfsResult<String> {
    let Some(task) = upgrade_proc_task(task)? else {
        return Ok("0 0 0 0 0 0 0\n".into());
    };
    let proc_data = &task.as_thread().proc_data;
    let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
    let mm = aspace.lock();
    Ok(ProcessMemStats::collect(&mm)
        .map_err(VfsError::from)?
        .format_statm())
}

pub(super) fn render_thread_stat(task: &WeakUserTaskRef, view: &PidView) -> VfsResult<Vec<u8>> {
    let task = require_proc_task(task)?;
    let proc_data = &task.as_thread().proc_data;
    let mut stat = TaskStat::from_thread(&task)?;
    let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
    let mm = aspace.lock();
    let mem = ProcessMemStats::collect(&mm).map_err(VfsError::from)?;
    stat.vsize = mem.vsize_bytes();
    stat.rss = mem.rss_pages();
    stat.start_code = mem.start_code;
    stat.end_code = mem.end_code;
    stat.start_stack = mem.start_stack;
    let (start_data, end_data) = mm.executable_data_bounds();
    stat.start_data = start_data as u64;
    stat.end_data = end_data as u64;
    stat.start_brk = mm.heap_start() as u64;
    let thread = task.as_thread();
    stat.pid = view
        .visible_number(&thread.pid_identity())
        .ok_or(VfsError::NotFound)?
        .get();
    stat.ppid = proc_data
        .proc
        .parent()
        .and_then(|parent| view.visible_number(&parent.identity()))
        .map_or(0, PidNumber::get);
    let group = proc_data.proc.group();
    stat.pgrp = view
        .visible_number(&group.identity())
        .ok_or(VfsError::NotFound)?
        .get();
    stat.session = view
        .visible_number(&group.session().identity())
        .ok_or(VfsError::NotFound)?
        .get();
    Ok(format!("{stat}").into_bytes())
}

pub(super) fn render_thread_auxv(task: &UserTaskRef) -> Vec<u8> {
    let mut entries = task.as_thread().proc_data.auxv().to_vec();
    entries.push(AuxEntry::new(AuxType::NULL, 0));
    let mut bytes = Vec::with_capacity(entries.len() * size_of::<AuxEntry>());
    for entry in entries {
        bytes.extend_from_slice(entry.as_bytes());
    }
    bytes
}

pub(super) struct ProcMemFile {
    pub(super) task: WeakUserTaskRef,
}

impl ProcMemFile {
    fn check_access(target_task: &crate::task::UserTaskRef) -> VfsResult<()> {
        let current_task = current_user_task();
        let current_proc = &current_task.as_thread().proc_data;
        let target_thread = target_task.as_thread();
        let proc_data = &target_thread.proc_data;
        if Arc::ptr_eq(current_proc, proc_data) {
            return Ok(());
        }

        let target_identity = target_thread.pid_identity();
        let is_tracer = proc_data
            .is_thread_ptraced_by(&target_identity, &current_proc.identity())
            && proc_data
                .ptrace_stop_signo_for(target_thread.tid())
                .is_some();
        if is_tracer {
            Ok(())
        } else {
            Err(VfsError::PermissionDenied)
        }
    }

    fn populate_remote_range(
        proc_data: &ProcessData,
        addr: usize,
        len: usize,
        flags: MappingFlags,
    ) -> VfsResult<()> {
        if len == 0 {
            return Ok(());
        }
        let start = VirtAddr::from_usize(addr);
        let end = VirtAddr::from_usize(addr.checked_add(len).ok_or(VfsError::BadAddress)?);
        let page_start = start.align_down_4k();
        let page_end = end.align_up_4k();
        let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
        let mut aspace = aspace.lock();
        Ok(aspace.populate_area(page_start, page_end - page_start, flags)?)
    }
}

impl DirectRwFsFileOps for ProcMemFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let task = require_proc_task(&self.task)?;
        Self::check_access(&task)?;
        let proc_data = &task.as_thread().proc_data;
        if buf.is_empty() {
            return Ok(0);
        }
        let addr = usize::try_from(offset).map_err(|_| VfsError::BadAddress)?;
        Self::populate_remote_range(proc_data, addr, buf.len(), MappingFlags::READ)?;
        let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
        let aspace = aspace.lock();
        aspace.read(VirtAddr::from_usize(addr), buf)?;
        Ok(buf.len())
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        let task = require_proc_task(&self.task)?;
        Self::check_access(&task)?;
        let proc_data = &task.as_thread().proc_data;
        if buf.is_empty() {
            return Ok(0);
        }
        let addr = usize::try_from(offset).map_err(|_| VfsError::BadAddress)?;
        Self::populate_remote_range(proc_data, addr, buf.len(), MappingFlags::WRITE)?;
        let aspace = proc_data.pin_aspace().map_err(VfsError::from)?;
        let mut aspace = aspace.lock();
        aspace.write(VirtAddr::from_usize(addr), buf)?;
        drop(aspace);
        ax_cpu::cache::flush_icache_all();
        Ok(buf.len())
    }
}
struct SeqWriter<W: core::fmt::Write> {
    inner: W,
    col: usize,
}

impl<W: core::fmt::Write> SeqWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, col: 0 }
    }
}

impl<W: core::fmt::Write> SeqWriter<W> {
    fn write_str(&mut self, s: &str) -> VfsResult<()> {
        self.col += s.len();
        self.inner.write_str(s).map_err(|_| VfsError::Io)?;
        Ok(())
    }

    #[allow(unused)]
    fn write_char(&mut self, c: char) -> VfsResult<()> {
        self.col += c.len_utf8();
        self.inner.write_char(c).map_err(|_| VfsError::Io)?;
        Ok(())
    }

    fn pad_to(&mut self, target: usize) -> VfsResult<()> {
        if self.col < target {
            let pad = target - self.col;
            for _ in 0..pad {
                self.inner.write_char(' ').map_err(|_| VfsError::Io)?;
            }
            self.col = target;
        }
        Ok(())
    }

    fn newline(&mut self) -> VfsResult<()> {
        self.inner.write_char('\n').map_err(|_| VfsError::Io)?;
        self.col = 0;
        Ok(())
    }
}

impl<W: core::fmt::Write> core::fmt::Write for SeqWriter<W> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.write_str(s).map_err(|_| core::fmt::Error)
    }
}
