//! AArch64 interrupt and scheduling runtime checks.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use axvm::{GuestMemoryPort, GuestPhysAddr, RtPriority, SchedulePolicy, VmStatus};

use crate::support::{self, Fixture};

const SAMPLES: u32 = 300;
const VECTOR: u32 = 48;

#[axtest::tests]
mod tests {
    #[test]
    fn targeted_interrupts_and_host_policy_survive_reset() -> axtest::AxTestResult {
        super::support::case(super::run())
    }
}

fn run() -> Result<()> {
    let resource: toml::Value =
        toml::from_str(&std::fs::read_to_string("/tests/vcpu-runtime.toml")?)?;
    let entry = resource
        .get("entry")
        .and_then(toml::Value::as_integer)
        .context("test resources have no guest entry")?;
    let entry = usize::try_from(entry)?;
    let mailbox = resource
        .get("mailbox")
        .and_then(toml::Value::as_integer)
        .context("test resources have no mailbox address")?;
    let mailbox = usize::try_from(mailbox)?;
    ensure!(
        (0x4000_0000..=0x4800_0000 - 20).contains(&mailbox) && mailbox.is_multiple_of(4),
        "mailbox is outside aligned guest RAM"
    );
    let fifo = SchedulePolicy::fifo(RtPriority::new(80).context("valid FIFO priority")?);
    // Both policies, CPU_ON, reset, injection and teardown share one host boot.
    for policy in [SchedulePolicy::default(), fifo] {
        support::with_vm("/guest/builtin/configs/vm-2.toml", policy, |fixture| {
            ensure!(
                fixture.vm.snapshot().description.bsp_entry.as_usize() == entry,
                "guest entry disagrees with the prepared ELF"
            );
            exercise(fixture, GuestPhysAddr::from(mailbox), policy)
        })?;
    }
    Ok(())
}

fn read_mailbox(memory: &GuestMemoryPort, address: GuestPhysAddr) -> Result<[u32; 5]> {
    let mut bytes = [0; 20];
    memory.read_bytes(address, &mut bytes)?;
    Ok(core::array::from_fn(|index| {
        u32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap())
    }))
}

fn sample_running_guest(
    fixture: &mut Fixture,
    memory: &GuestMemoryPort,
    address: GuestPhysAddr,
) -> Result<[u32; 5]> {
    fixture.flush_console()?;
    ensure!(
        fixture.vm.snapshot().state == VmStatus::Running,
        "guest stopped before acknowledgement"
    );
    read_mailbox(memory, address)
}

fn wait_mailbox(
    fixture: &mut Fixture,
    memory: &GuestMemoryPort,
    address: GuestPhysAddr,
    deadline: Instant,
    mut ready: impl FnMut(&[u32; 5]) -> bool,
) -> Result<[u32; 5]> {
    loop {
        let state = sample_running_guest(fixture, memory, address)?;
        if ready(&state) {
            return Ok(state);
        }
        ensure!(Instant::now() < deadline, "mailbox timed out: {state:?}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn exercise(fixture: &mut Fixture, address: GuestPhysAddr, policy: SchedulePolicy) -> Result<()> {
    let old_run = fixture.vm.start()?.wait()?;
    let old_memory = fixture.vm.guest_memory(old_run)?;
    let old_interrupt = fixture.vm.interrupt_port(old_run, 1, VECTOR)?;
    wait_ready(fixture)?;
    wait_mailbox(
        fixture,
        &old_memory,
        address,
        Instant::now() + Duration::from_secs(30),
        |state| state[0] == 1 && state[1] == 1 && state[3] != 0,
    )?;
    fixture.check_policy(policy, 2)?;

    let run = fixture
        .vm
        .reset()?
        .wait()
        .context("reset into a fresh run")?;
    ensure!(run != old_run, "reset reused the previous run");
    ensure!(
        old_memory.read_bytes(address, &mut [0; 4]).is_err(),
        "retired memory port stayed open"
    );
    ensure!(
        old_interrupt.pulse().is_err(),
        "retired interrupt port stayed open"
    );
    let memory = fixture.vm.guest_memory(run)?;
    let interrupt = fixture.vm.interrupt_port(run, 1, VECTOR)?;
    // RAM can retain the preceding run's mailbox until guest startup clears
    // BSS. The new serial backend proves this run reached main before polling.
    wait_ready(fixture)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    // The guest increments parks0 *before* CPU_SUSPEND. Bracket the
    // mailbox sample with the same run-bound host wait on CPU0.
    let vm = fixture.vm.clone();
    let wait_epoch = || vm.wait_epoch_for_test(run, 0)?.context("missing vCPU0");
    let (initial, epoch) = loop {
        let epoch = wait_epoch()?;
        let state = sample_running_guest(fixture, &memory, address)?;
        ensure!(state[2] == 0, "guest received an unrequested interrupt");
        if state[0] == 1
            && state[1] == 1
            && state[3] != 0
            && epoch % 2 == 1
            && wait_epoch()? == epoch
        {
            break (state, epoch);
        }
        ensure!(
            Instant::now() < deadline,
            "vCPU0 did not suspend: {state:?}, epoch={epoch}"
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    fixture.check_policy(policy, 2)?;
    ensure!(
        wait_epoch()? == epoch,
        "vCPU0 left suspend before injection"
    );
    for count in 1..=SAMPLES {
        // Pending bits coalesce edges: keep exactly one unacknowledged pulse.
        interrupt.pulse()?;
        let state = wait_mailbox(fixture, &memory, address, deadline, |state| {
            state[2] >= count
        })?;
        ensure!(state[2] == count, "duplicate interrupt: {state:?}");
        ensure!(
            state[3] == initial[3] && wait_epoch()? == epoch,
            "non-target vCPU left suspend: {state:?}"
        );
    }
    println!("VIRQ_INJECT_COMPLETE vm=2 vcpu=1 vector=48 samples=300 errors=0");
    println!("E1_COUNTERS idle_vcpu_returns=0 acknowledgements=300 policy={policy:?}");
    finish_guest(fixture, &memory, address)?;
    fixture.check_policy(policy, 0)?;
    ensure!(
        interrupt.pulse().is_err(),
        "stopped run retained its interrupt port"
    );
    fixture.stop()
}

fn finish_guest(
    fixture: &mut Fixture,
    memory: &GuestMemoryPort,
    address: GuestPhysAddr,
) -> Result<()> {
    // Printing can return before the virtual UART worker consumes the last
    // FIFO batch. Do not authorize PSCI poweroff until the host has it.
    const COMPLETE: &str = "SOFTWARE VIRQ COMPLETE streams=1 samples_each=300 total=300";
    let complete_lines = |output: &str| {
        output
            .split_inclusive('\n')
            .filter(|line| {
                line.strip_suffix('\n')
                    .is_some_and(|text| text.trim_end_matches('\r') == COMPLETE)
            })
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    memory.write_bytes(address + 16, &1u32.to_le_bytes())?;
    wait_mailbox(fixture, memory, address, deadline, |state| state[1] == 2)?;
    fixture.wait(
        deadline.saturating_duration_since(Instant::now()),
        |snapshot, output| snapshot.state == VmStatus::Running && complete_lines(output) == 1,
    )?;
    memory.write_bytes(address + 16, &2u32.to_le_bytes())?;
    fixture.wait(
        deadline.saturating_duration_since(Instant::now()),
        |snapshot, _| snapshot.state == VmStatus::Stopped,
    )?;
    fixture.validate_console(|output| {
        ensure!(
            complete_lines(output) == 1,
            "expected one complete guest result line"
        );
        Ok(())
    })
}

fn wait_ready(fixture: &mut Fixture) -> Result<()> {
    // CPU_ON may enter before the owner publishes its participant snapshot.
    fixture.wait(Duration::from_secs(30), |snapshot, output| {
        snapshot.cpu.running_vcpu_count == 2
            && output.contains("SOFTWARE VIRQ READY suspend vector=48 samples=300")
    })
}
