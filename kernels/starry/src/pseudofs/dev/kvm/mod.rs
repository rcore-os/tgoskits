//! Experimental, administrator-only KVM ABI for one Intel vCPU per VM.
//! The VM owns all slots. CPU descriptors retain the VM, and each shared
//! mapping holds its own reference to the run pages independently of both fds.

mod area;
mod irq;
mod model;
mod run;
mod slots;

use alloc::{borrow::Cow, boxed::Box, sync::Arc};

use ax_memory_addr::PhysAddrRange;
use axfs_ng_vfs::{NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable, SharedRegistrationSink};
use kvm_uapi as abi;

use self::{
    area::{RUN_SIZE, RunArea},
    slots::{SLOTS, Slots},
};
use crate::{
    Errno, StarryError, StarryResult,
    device::DeviceDriver,
    file::{File as KernelFile, FileLike, Kstat, StatfsIdentity, add_file_like},
    mm::{AddressSpaceId, OffsetMode, SharedMapping, VmMutPtr, VmPtr},
    signal::SignalSet,
    sync::Mutex,
    task::UserTaskRef,
    virt::{
        CpuSet,
        x86::{self, Machine, Vcpu},
    },
};

pub(super) struct Kvm(Arc<CpuSet>);

fn extension(cap: usize) -> usize {
    let Ok(number) = u32::try_from(cap) else {
        return 0;
    };
    match number {
        abi::KVM_CAP_USER_MEMORY
        | abi::KVM_CAP_DESTROY_MEMORY_REGION_WORKS
        | abi::KVM_CAP_JOIN_MEMORY_REGIONS_WORKS
        | abi::KVM_CAP_READONLY_MEM
        | abi::KVM_CAP_SET_TSS_ADDR
        | abi::KVM_CAP_EXT_CPUID
        | abi::KVM_CAP_MP_STATE
        | abi::KVM_CAP_NR_VCPUS
        | abi::KVM_CAP_MAX_VCPUS
        | abi::KVM_CAP_MAX_VCPU_ID
        | abi::KVM_CAP_CHECK_EXTENSION_VM
        | abi::KVM_CAP_IMMEDIATE_EXIT => 1,
        abi::KVM_CAP_NR_MEMSLOTS => SLOTS,
        abi::KVM_CAP_IRQ_ROUTING => irq::LINES,
        abi::KVM_CAP_SYNC_REGS => abi::KVM_SYNC_X86_REGS as usize,
        _ => 0,
    }
}

fn unsupported_cap(task: &UserTaskRef, arg: usize) -> StarryResult<usize> {
    // Both VM and vCPU fds copy the argument before rejecting the capability.
    let _ = (arg as *const abi::KvmEnableCap).vm_read(task)?;
    Err(Errno::EINVAL.into())
}

fn owner(current: &UserTaskRef) -> StarryResult<AddressSpaceId> {
    Ok(current.as_thread().proc_data.pin_aspace()?.id())
}

impl Kvm {
    pub(super) fn probe() -> Option<Self> {
        x86::available().then(|| Self(Arc::new(CpuSet::new())))
    }

    fn system_ioctl(
        cpus: &Arc<CpuSet>,
        task: &UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> StarryResult<usize> {
        match cmd {
            abi::KVM_GET_SUPPORTED_CPUID => model::write_cpuid(task, arg, &x86::supported()),
            abi::KVM_GET_MSR_INDEX_LIST => model::msr_list(task, arg),
            abi::KVM_GET_API_VERSION if arg == 0 => Ok(abi::KVM_API_VERSION as usize),
            abi::KVM_GET_VCPU_MMAP_SIZE if arg == 0 => Ok(RUN_SIZE),
            abi::KVM_CHECK_EXTENSION => Ok(extension(arg)),
            abi::KVM_CREATE_VM if arg == 0 => {
                let thread = task.as_thread();
                // Check the caller's initial-namespace authority even on an inherited fd.
                if !thread.cred().has_cap_sys_admin() {
                    return Err(Errno::EPERM.into());
                }
                let pin = thread.proc_data.pin_aspace()?;
                let vm = Arc::new(Vm {
                    owner: pin.id(),
                    machine: Machine::new(&pin, cpus.clone())?,
                    slots: Mutex::new(Slots::default()),
                    interrupts: Mutex::new(irq::Interrupts::default()),
                    created: Mutex::new(false),
                });
                Ok(add_file_like(Arc::new(Descriptor::Vm(vm)), true)? as usize)
            }
            abi::KVM_GET_API_VERSION | abi::KVM_GET_VCPU_MMAP_SIZE | abi::KVM_CREATE_VM => {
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
            Descriptor::System(
                Box::new(KernelFile::open_device(file, flags)?),
                self.0.clone(),
            ),
        )))
    }
    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}

struct Vm {
    owner: AddressSpaceId,
    machine: Machine,
    slots: Mutex<Slots>,
    interrupts: Mutex<irq::Interrupts>,
    created: Mutex<bool>,
}

enum Descriptor {
    System(Box<KernelFile>, Arc<CpuSet>),
    Vm(Arc<Vm>),
    Cpu {
        vm: Arc<Vm>,
        cpu: Box<Mutex<Cpu>>,
        run: Arc<RunArea>,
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
            abi::KVM_CHECK_EXTENSION => Ok(extension(arg)),
            abi::KVM_SET_GSI_ROUTING => {
                let routes = irq::Interrupts::routes(task, arg)?;
                self.interrupts.lock().replace(routes);
                Ok(0)
            }
            abi::KVM_IRQ_LINE => {
                let line = (arg as *const abi::KvmIrqLevel).vm_read(task)?;
                let irq = self.interrupts.lock().line(line)?;
                if let Some(vector) = irq {
                    self.machine.queue(vector)?;
                }
                Ok(0)
            }
            abi::KVM_SET_TSS_ADDR => {
                self.slots.lock().reserve_tss(arg)?;
                Ok(0)
            }
            abi::KVM_SET_USER_MEMORY_REGION => {
                let region = (arg as *const abi::KvmUserspaceMemoryRegion).vm_read(task)?;
                let pin = task.as_thread().proc_data.pin_aspace()?;
                self.slots.lock().update(&self.machine, &pin, region)?;
                Ok(0)
            }
            abi::KVM_CREATE_VCPU => {
                if arg != 0 {
                    return Err(StarryError::InvalidInput);
                }
                let mut created = self.created.lock();
                if *created {
                    return Err(Errno::EEXIST.into());
                }
                let pages = RunArea::new()?;
                let cpu = Cpu {
                    vcpu: self.machine.create_vcpu()?,
                    pending: None,
                    signal_mask: None,
                };
                let fd = add_file_like(
                    Arc::new(Descriptor::Cpu {
                        vm: self.clone(),
                        cpu: Box::new(Mutex::new(cpu)),
                        run: Arc::new(pages),
                    }),
                    true,
                )?;
                *created = true;
                Ok(fd as usize)
            }
            abi::KVM_ENABLE_CAP => unsupported_cap(task, arg),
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
            Self::System(file, _) => return file.path(),
            Self::Vm(_) => "anon_inode:kvm-vm",
            Self::Cpu { .. } => "anon_inode:kvm-vcpu:0",
        }
        .into()
    }
    fn open_flags(&self) -> u32 {
        match self {
            Self::System(file, _) => file.open_flags(),
            _ => linux_raw_sys::general::O_RDWR,
        }
    }
    fn stat(&self) -> StarryResult<Kstat> {
        match self {
            Self::System(file, _) => file.stat(),
            _ => Ok(Kstat::default()),
        }
    }
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        match self {
            Self::System(file, _) => file.statfs_identity(),
            _ => None,
        }
    }
    fn supports_epoll(&self) -> bool {
        false
    }
    fn validate_write_access(&self) -> StarryResult {
        match self {
            Self::System(file, _) => file.validate_write_access(),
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
            PhysAddrRange::from_start_size(run.base(), RUN_SIZE),
            Some(run.clone()),
            OffsetMode::Bytes,
            false,
        )))
    }

    fn ioctl(&self, task: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        let (vm, cpu, run) = match self {
            Self::System(_, cpus) => return Kvm::system_ioctl(cpus, task, cmd, arg),
            Self::Vm(vm) => return vm.ioctl(task, cmd, arg),
            Self::Cpu { vm, cpu, run } => (vm, cpu, run),
        };
        vm.check_owner(task)?;
        if (cmd >> 8) as u8 != abi::KVMIO {
            return Err(Errno::EINVAL.into());
        }
        if cmd == abi::KVM_INTERRUPT {
            let vector = (arg as *const abi::KvmInterrupt).vm_read(task)?.irq;
            vm.machine
                .queue(u8::try_from(vector).map_err(|_| Errno::EINVAL)?)?;
            return Ok(0);
        }
        let mut cpu = cpu.try_lock().ok_or(Errno::EBUSY)?;
        match cmd {
            abi::KVM_SET_REGS => {
                cpu.vcpu.state().regs = (arg as *const abi::KvmRegs).vm_read(task)?
            }
            abi::KVM_GET_REGS => {
                (arg as *mut abi::KvmRegs).vm_write(task, cpu.vcpu.state().regs)?
            }
            abi::KVM_SET_SREGS => cpu
                .vcpu
                .set_sregs((arg as *const abi::KvmSregs).vm_read(task)?)?,
            abi::KVM_GET_SREGS => {
                (arg as *mut abi::KvmSregs).vm_write(task, cpu.vcpu.state().sregs)?
            }
            abi::KVM_SET_SIGNAL_MASK => {
                cpu.signal_mask = read_signal_mask(task, arg)?;
            }
            abi::KVM_RUN => {
                if arg != 0 {
                    return Err(StarryError::InvalidInput);
                }
                let pin = task.as_thread().proc_data.pin_aspace()?;
                // KVM restores the caller's mask before signal delivery, even
                // on EINTR. Unlike pselect, it does not defer restoration.
                let signals = task.as_thread().signal();
                let saved = cpu.signal_mask.map(|mask| signals.set_blocked(mask));
                let result = cpu.run(task, &pin, vm, run);
                if let Some(mask) = saved {
                    signals.set_blocked(mask);
                }
                result?;
            }
            _ => return model::ioctl(&mut cpu.vcpu.state().model, task, cmd, arg),
        }
        Ok(0)
    }
}

struct Cpu {
    vcpu: Vcpu,
    pending: Option<run::Pending>,
    signal_mask: Option<SignalSet>,
}

fn read_signal_mask(task: &UserTaskRef, arg: usize) -> StarryResult<Option<SignalSet>> {
    if arg == 0 {
        return Ok(None);
    }
    let header = arg as *const abi::KvmSignalMaskHeader;
    if header.vm_read(task)?.len as usize != size_of::<SignalSet>() {
        return Err(Errno::EINVAL.into());
    }
    // The sigset starts four bytes after the header address, without
    // padding for the alignment of the native word.
    let bits = header.wrapping_add(1).cast::<[u8; 8]>().vm_read(task)?;
    Ok(Some(
        linux_raw_sys::general::kernel_sigset_t {
            sig: [u64::from_ne_bytes(bits)],
        }
        .into(),
    ))
}
