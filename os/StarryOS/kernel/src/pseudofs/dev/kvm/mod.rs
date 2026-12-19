//! Experimental, administrator-only KVM ABI for one Intel vCPU per VM.
//! The VM owns all slots. CPU descriptors retain the VM, and each shared
//! mapping holds its own reference to the run pages independently of both fds.

mod abi;
mod irq;
mod memory;
mod model;
mod vmx;

use alloc::{borrow::Cow, boxed::Box, sync::Arc};

use ax_alloc::GlobalPage;
use ax_hal::mem::virt_to_phys;
use ax_memory_addr::PhysAddrRange;
use axfs_ng_vfs::{NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable, SharedRegistrationSink};

use self::{
    abi::{Regs, Sregs},
    memory::{Memory, PAGE, SLOTS},
    vmx::{IntelCpu, Stop},
};
use crate::{
    Errno, StarryError, StarryResult,
    device::DeviceDriver,
    file::{File as KernelFile, FileLike, Kstat, StatfsIdentity, add_file_like},
    mm::{AddressSpaceId, OffsetMode, SharedMapping, VmMutPtr, VmPtr},
    sync::Mutex,
    task::UserTaskRef,
};

const RUN_SIZE: usize = 2 * PAGE;

pub(super) struct Kvm;

pub(super) use vmx::available;

fn extension(cap: usize) -> usize {
    match cap {
        3 | 21 | 30 | 81 => 1, // user slots, delete, join, read-only
        4 | 7 | 14 => 1,       // TSS address, CPUID2, MP state
        9 | 66 | 128 => 1,     // recommended vCPUs, maximum vCPUs and ID limit
        105 | 136 => 1,        // VM-scoped queries, immediate exit
        10 => SLOTS,
        25 => irq::LINES, // maximum routing table size
        _ => 0,
    }
}

fn owner(current: &UserTaskRef) -> StarryResult<AddressSpaceId> {
    Ok(current.as_thread().proc_data.pin_aspace()?.id())
}

impl Kvm {
    fn system_ioctl(task: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        match cmd {
            abi::GET_SUPPORTED_CPUID => model::write_cpuid(task, arg, &model::supported()),
            abi::GET_MSR_INDEX_LIST => model::msr_list(task, arg),
            abi::GET_API_VERSION if arg == 0 => Ok(12),
            abi::GET_VCPU_MMAP_SIZE if arg == 0 => Ok(RUN_SIZE),
            abi::CHECK_EXTENSION => Ok(extension(arg)),
            abi::CREATE_VM if arg == 0 => {
                let thread = task.as_thread();
                if !thread.cred().has_cap_sys_admin()
                    || !thread.proc_data.namespace_snapshot().in_initial_user_ns()
                {
                    return Err(Errno::EPERM.into());
                }
                let vm = Arc::new(Vm {
                    owner: owner(task)?,
                    interrupts: Mutex::new(irq::Interrupts::default()),
                    state: Mutex::new(State {
                        memory: Memory::new()?,
                        created: false,
                    }),
                });
                Ok(add_file_like(Arc::new(Descriptor::Vm(vm)), true)? as usize)
            }
            abi::GET_API_VERSION | abi::GET_VCPU_MMAP_SIZE | abi::CREATE_VM => {
                Err(StarryError::InvalidInput)
            }
            _ => Err(StarryError::NotATty),
        }
    }
}

impl DeviceDriver for Kvm {
    fn read_at(&self, _: &mut [u8], _: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }
    fn write_at(&self, _: &[u8], _: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }
    fn open_file(
        &self,
        _: &UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> StarryResult<crate::device::DeviceOpenAction> {
        // Use the per-open syscall path: the VFS error domain cannot
        // represent E2BIG for the size probes used by KVM clients.
        Ok(crate::device::DeviceOpenAction::Session(Arc::new(
            Descriptor::System(Box::new(KernelFile::open_device(file, flags)?)),
        )))
    }
    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}

struct Vm {
    owner: AddressSpaceId,
    interrupts: Mutex<irq::Interrupts>,
    state: Mutex<State>,
}

struct State {
    memory: Memory,
    created: bool,
}

enum Descriptor {
    System(Box<KernelFile>),
    Vm(Arc<Vm>),
    Cpu {
        vm: Arc<Vm>,
        cpu: Box<Mutex<Cpu>>,
        run: Arc<GlobalPage>,
    },
}

impl Vm {
    fn check_owner(&self, task: &UserTaskRef) -> StarryResult {
        if self.owner != owner(task)? {
            return Err(Errno::EIO.into());
        }
        Ok(())
    }

    fn ioctl(self: &Arc<Self>, task: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        self.check_owner(task)?;
        match cmd {
            abi::CHECK_EXTENSION => Ok(extension(arg)),
            abi::SET_GSI_ROUTING => {
                let routes = irq::Interrupts::routes(task, arg)?;
                self.interrupts.lock().replace(routes);
                Ok(0)
            }
            abi::IRQ_LINE => {
                let line = (arg as *const [u32; 2]).vm_read(task)?;
                self.interrupts.lock().line(line)?;
                Ok(0)
            }
            abi::SET_TSS_ADDR => {
                self.state.lock().memory.reserve_tss(arg)?;
                Ok(0)
            }
            abi::SET_USER_MEMORY_REGION => {
                let region = (arg as *const abi::Region).vm_read(task)?;
                self.state.lock().memory.update(region)?;
                Ok(0)
            }
            abi::CREATE_VCPU => {
                if arg != 0 {
                    return Err(StarryError::InvalidInput);
                }
                let mut state = self.state.lock();
                if state.created {
                    return Err(Errno::EEXIST.into());
                }
                let mut pages = GlobalPage::alloc_contiguous(RUN_SIZE / PAGE, PAGE)?;
                pages.zero();
                let cpu = Cpu {
                    intel: IntelCpu::new()?,
                    pending_input: None,
                };
                let fd = add_file_like(
                    Arc::new(Descriptor::Cpu {
                        vm: self.clone(),
                        cpu: Box::new(Mutex::new(cpu)),
                        run: Arc::new(pages),
                    }),
                    true,
                )?;
                state.created = true;
                Ok(fd as usize)
            }
            _ => Err(StarryError::NotATty),
        }
    }
}

impl Pollable for Descriptor {
    fn poll(&self) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }
    unsafe fn register_shared(&self, _: &mut dyn SharedRegistrationSink, _: IoEvents) {}
}

impl FileLike for Descriptor {
    fn path(&self) -> Cow<'_, str> {
        match self {
            Self::System(file) => return file.path(),
            Self::Vm(_) => "anon_inode:kvm-vm",
            Self::Cpu { .. } => "anon_inode:kvm-vcpu:0",
        }
        .into()
    }
    fn open_flags(&self) -> u32 {
        match self {
            Self::System(file) => file.open_flags(),
            _ => linux_raw_sys::general::O_RDWR,
        }
    }
    fn stat(&self) -> StarryResult<Kstat> {
        match self {
            Self::System(file) => file.stat(),
            _ => Ok(Kstat::default()),
        }
    }
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        match self {
            Self::System(file) => file.statfs_identity(),
            _ => None,
        }
    }
    fn supports_epoll(&self) -> bool {
        false
    }
    fn validate_write_access(&self) -> StarryResult {
        match self {
            Self::System(file) => file.validate_write_access(),
            _ => Err(StarryError::InvalidInput),
        }
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> StarryResult<Option<SharedMapping>> {
        let Self::Cpu { run, .. } = self else {
            return Err(StarryError::NoSuchDevice);
        };
        if offset != 0 || length == 0 || length > RUN_SIZE as u64 {
            return Err(StarryError::InvalidInput);
        }
        Ok(Some(SharedMapping::linear(
            PhysAddrRange::from_start_size(run.start_paddr(virt_to_phys), RUN_SIZE),
            Some(run.clone()),
            OffsetMode::Bytes,
            false,
        )))
    }

    fn ioctl(&self, task: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        let (vm, cpu, run) = match self {
            Self::System(_) => return Kvm::system_ioctl(task, cmd, arg),
            Self::Vm(vm) => return vm.ioctl(task, cmd, arg),
            Self::Cpu { vm, cpu, run } => (vm, cpu, run),
        };
        vm.check_owner(task)?;
        if cmd == abi::INTERRUPT {
            let vector = (arg as *const u32).vm_read(task)?;
            vm.interrupts
                .lock()
                .queue(u8::try_from(vector).map_err(|_| Errno::EINVAL)?)?;
            return Ok(0);
        }
        let mut cpu = cpu.try_lock().ok_or(Errno::EBUSY)?;
        match cmd {
            abi::SET_REGS => cpu.intel.regs = (arg as *const Regs).vm_read(task)?,
            abi::GET_REGS => (arg as *mut Regs).vm_write(task, cpu.intel.regs)?,
            abi::SET_SREGS => cpu.intel.set_sregs((arg as *const Sregs).vm_read(task)?)?,
            abi::GET_SREGS => (arg as *mut Sregs).vm_write(task, cpu.intel.sregs()?)?,
            abi::RUN => {
                if arg != 0 {
                    return Err(StarryError::InvalidInput);
                }
                let mut state = vm.state.lock();
                let result = cpu.run(task, &mut state.memory, &vm.interrupts, RunArea(run));
                state.memory.flush(task)?;
                result?;
            }
            _ => return cpu.intel.model.ioctl(task, cmd, arg),
        }
        Ok(0)
    }
}

// kvm_run is shared with userspace. Never borrow the contents or trust
// offsets, sizes or exit reasons read back from the mapping.
struct RunArea<'a>(&'a GlobalPage);

impl RunArea<'_> {
    fn put<const N: usize>(&self, offset: usize, bytes: [u8; N]) {
        assert!(offset <= RUN_SIZE - N);
        for (index, byte) in bytes.into_iter().enumerate() {
            // SAFETY: the descriptor owns both pages for this entire call.
            // Only bytes are written, without forming aliased references.
            unsafe {
                self.0
                    .as_ptr()
                    .cast_mut()
                    .add(offset + index)
                    .write_volatile(byte)
            };
        }
    }

    fn byte(&self, offset: usize) -> u8 {
        assert!(offset < RUN_SIZE);
        // SAFETY: offset is bounded and the run pages are retained and
        // initialized. The value may change concurrently and is untrusted.
        unsafe { self.0.as_ptr().add(offset).read_volatile() }
    }

    fn exit(&self, reason: u32) {
        self.put(8, reason.to_ne_bytes());
    }
}

struct Cpu {
    intel: IntelCpu,
    pending_input: Option<u8>,
}

impl Cpu {
    fn run(
        &mut self,
        task: &UserTaskRef,
        memory: &mut Memory,
        interrupts: &Mutex<irq::Interrupts>,
        run: RunArea<'_>,
    ) -> StarryResult {
        if let Some(size) = self.pending_input.take() {
            let mut bytes = self.intel.regs.rax.to_le_bytes();
            if size == 4 {
                bytes.fill(0);
            }
            for (i, byte) in bytes.iter_mut().take(size as usize).enumerate() {
                *byte = run.byte(PAGE + i);
            }
            self.intel.regs.rax = u64::from_le_bytes(bytes);
        }
        if run.byte(1) != 0 {
            return Err(Errno::EINTR.into());
        }
        if self.intel.model.halted {
            if interrupts.lock().pending.is_none() {
                run.exit(5);
                return Ok(());
            }
            self.intel.model.halted = false;
        }
        loop {
            if task.interrupted() || task.as_thread().pending_exit() {
                return Err(Errno::EINTR.into());
            }
            let pending = interrupts.lock().pending;
            let stop = self.intel.enter(memory.root(), pending, run.byte(0) != 0)?;
            if self.intel.delivered {
                interrupts.lock().pending = None;
            }
            match stop {
                Stop::Window => run.exit(7),
                Stop::Fault { address, write } => {
                    memory
                        .fault(task, address, write)
                        .inspect_err(|e| warn!("EPT {address:x} write={write}: {e:?}"))?;
                    continue;
                }
                Stop::Interrupt => continue,
                Stop::Cpuid => {
                    let r = &mut self.intel.regs;
                    let [a, b, c, d] = self.intel.model.cpuid(r.rax as u32, r.rcx as u32);
                    r.rax = a.into();
                    r.rbx = b.into();
                    r.rcx = c.into();
                    r.rdx = d.into();
                    continue;
                }
                Stop::Halt => run.exit(5),
                Stop::Shutdown => run.exit(8),
                Stop::Unsupported(reason) => {
                    run.put(32, u64::from(reason).to_ne_bytes());
                    run.exit(0);
                }
                Stop::Io(io) => {
                    run.put(32, [u8::from(!io.is_in), io.access_size]);
                    run.put(34, io.port.to_ne_bytes());
                    run.put(36, 1u32.to_ne_bytes());
                    run.put(40, (PAGE as u64).to_ne_bytes());
                    if io.is_in {
                        self.pending_input = Some(io.access_size);
                    } else {
                        run.put(PAGE, self.intel.regs.rax.to_le_bytes());
                    }
                    run.exit(2);
                }
            }
            run.put(
                12,
                [u8::from(
                    self.intel.ready && interrupts.lock().pending.is_none(),
                )],
            );
            run.put(13, [((self.intel.regs.rflags >> 9) & 1) as u8]);
            run.put(24, self.intel.sregs.apic_base.to_ne_bytes());
            return Ok(());
        }
    }
}
