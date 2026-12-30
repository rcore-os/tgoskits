//! Real host claims, VS MMIO and run retirement in the shared QEMU boot.

use std::time::{Duration, Instant};

use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr};
use ax_mm::paging::MappingFlags;
use ax_plat::mem::virtual_address_space;
use ax_runtime::kernel_mapping::{map_kernel_pages, unmap_kernel_range};
use fdt_edit::Fdt;

use super::super::hardware_guest::{MAILBOX, Program};
use crate::{
    GuestMemoryPort, InterruptTriggerMode, StopReason, boot::fdt::core::try_get_host_fdt,
    host::task,
};

#[axtest::axtest]
fn physical_plic_eoi_and_stop_both_release_the_original_claim() {
    let alarm = Alarm::take();
    let mut plic = 0;
    let (_manager, vm) = Program::Plic.create(|config| {
        plic = config.plic_profile().unwrap().base;
        config
            .add_pass_through_irqs([crate::config::PassthroughInterrupt {
                source: alarm.source,
                host_controller: alarm.controller,
                trigger: InterruptTriggerMode::LevelTriggered,
                controller_trigger: None,
            }])
            .unwrap();
        assert!(
            config
                .pass_through_irqs()
                .iter()
                .any(|irq| irq.source == alarm.source)
        );
    });
    // Guest hart 8 runs on host CPU 0. Reuse the same VM so the second run
    // also checks release of the slot, active input and fixed worker waiter.
    for iteration in 1..=2 {
        let run = vm.start().unwrap().wait().unwrap();
        let memory = vm.guest_memory(run).unwrap();
        wait_phase(&memory, 1);
        publish(&memory, 16, plic);
        publish(&memory, 24, alarm.source as usize);
        publish(&memory, 8, 1);
        wait_phase(&memory, 2);

        alarm.raise();
        wait_phase(&memory, 3);
        // Exercise both a new assertion after EOI and one queued at the
        // physical gateway before the old claim is completed.
        if iteration == 1 {
            alarm.lower();
            publish(&memory, 8, 3);
            wait_phase(&memory, 4);
            alarm.raise();
        } else {
            alarm.lower();
            alarm.raise();
            publish(&memory, 8, 4);
        }
        // No second request can reach the PLIC until guest EOI completed
        // the first host claim. Leave the second one active across stop.
        wait_phase(&memory, 5);
        alarm.lower();
        publish(&memory, 8, 0);
        drop(memory);
        vm.stop(StopReason::Clean).unwrap().wait().unwrap();
        info!(
            "PLIC source {} run {iteration}: guest EOI, second claim and active stop passed",
            alarm.source
        );
    }
    vm.destroy().unwrap().wait().unwrap();
}

fn publish(memory: &GuestMemoryPort, offset: usize, value: usize) {
    memory
        .write_bytes((MAILBOX + offset).into(), &value.to_le_bytes())
        .unwrap();
}

fn wait_phase(memory: &GuestMemoryPort, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut bytes = [0; 8];
        memory.read_bytes(MAILBOX.into(), &mut bytes).unwrap();
        let actual = usize::from_le_bytes(bytes);
        if actual == expected {
            return;
        }
        assert_ne!(
            actual,
            usize::MAX,
            "guest received a wrong or duplicate claim"
        );
        assert!(
            Instant::now() < deadline,
            "PLIC mailbox {actual}, expected {expected}"
        );
        task::yield_now();
    }
}

// QEMU Goldfish RTC register offsets. The platform clock probe reads time
// once at boot. This kernel has no alarm driver and the fixture takes only
// an idle, reset alarm. It never modifies the clock or maps it to the guest.
#[repr(usize)]
enum Reg {
    AlarmLow       = 0x08,
    AlarmHigh      = 0x0c,
    Enabled        = 0x10,
    ClearAlarm     = 0x14,
    Status         = 0x18,
    ClearInterrupt = 0x1c,
}

struct Alarm {
    base: VirtAddr,
    controller: u32,
    source: u32,
}

impl Alarm {
    fn take() -> Self {
        let fdt = Fdt::from_bytes(try_get_host_fdt().unwrap()).unwrap();
        let id = fdt
            .iter_node_ids()
            .find(|&id| {
                fdt.node(id)
                    .unwrap()
                    .compatibles()
                    .any(|c| c == "google,goldfish-rtc")
            })
            .expect("QEMU virt Goldfish RTC");
        let rtc = fdt.view_typed(id).unwrap();
        let [interrupt] = rtc.interrupts().try_into().expect("one RTC interrupt");
        let [source] = interrupt.specifier[..] else {
            panic!("one PLIC source")
        };
        assert!(
            (1..32).contains(&source),
            "VS fixture enables the first source word"
        );
        let reg = rtc.regs().into_iter().next().unwrap();
        let address = usize::try_from(reg.address).unwrap();
        assert!(address.is_multiple_of(PAGE_SIZE_4K));
        assert_eq!(reg.size, Some(PAGE_SIZE_4K as u64));
        // A direct-map hole can already hold a kernel stack. Acquire a
        // private device alias and retire it before leaving the test.
        let hint = virtual_address_space().unwrap().kernel().start;
        let flags = MappingFlags::DEVICE | MappingFlags::READ | MappingFlags::WRITE;
        let base = map_kernel_pages(hint, &[address.into()], flags).unwrap();
        let alarm = Self {
            base,
            controller: interrupt.interrupt_parent.raw(),
            source,
        };
        assert_eq!(alarm.read(Reg::Enabled), 0);
        assert_eq!(alarm.read(Reg::Status), 0);
        assert_eq!(alarm.read(Reg::AlarmLow), 0);
        assert_eq!(alarm.read(Reg::AlarmHigh), 0);
        alarm
    }

    fn raise(&self) {
        // Writing the low half of a past deadline fires synchronously.
        self.write(Reg::Enabled, 1);
        self.write(Reg::AlarmHigh, 0);
        self.write(Reg::AlarmLow, 0);
    }

    fn lower(&self) {
        self.write(Reg::ClearInterrupt, 1);
        self.write(Reg::Enabled, 0);
        self.write(Reg::ClearAlarm, 1);
        assert_eq!(self.read(Reg::Status), 0);
        assert_eq!(self.read(Reg::Enabled), 0);
    }

    fn read(&self, register: Reg) -> u32 {
        // SAFETY: this fixture owns a live page-sized device mapping. Each offset
        // is word aligned and within this exclusively used alarm bank.
        unsafe {
            self.base
                .as_mut_ptr()
                .add(register as usize)
                .cast::<u32>()
                .read_volatile()
        }
    }

    fn write(&self, register: Reg, value: u32) {
        // SAFETY: the same checked mapping contains these aligned words,
        // and the single test task owns the otherwise idle alarm registers.
        unsafe {
            self.base
                .as_mut_ptr()
                .add(register as usize)
                .cast::<u32>()
                .write_volatile(value);
            core::arch::asm!("fence iorw, iorw", options(nostack));
        }
    }
}

impl Drop for Alarm {
    fn drop(&mut self) {
        unmap_kernel_range(self.base, PAGE_SIZE_4K).expect("unmap RTC alarm alias");
    }
}
