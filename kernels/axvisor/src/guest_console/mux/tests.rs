use super::*;

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn deferred_output_survives_stop_but_rejects_a_replaced_backend_generation() {
    let mux = GuestConsoleMux::new();
    let old = mux.core.create_serial_backend(1);
    let current = mux.core.create_serial_backend(1);
    assert!(
        !mux.core
            .format_output(1, old.generation, b"stale\n", &mut Vec::new())
    );
    assert!(
        mux.core
            .format_output(1, current.generation, b"current\n", &mut Vec::new())
    );
    mux.mark_stopped(1);
    assert!(
        mux.core
            .format_output(1, current.generation, b"stopped\n", &mut Vec::new())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn lifecycle_reconciliation_replays_output_accepted_before_stop() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(1);
    mux.set_running([1]);

    mux.set_vm_states([], [(1, backend.generation)], []);
    assert!(
        mux.core
            .format_output(1, backend.generation, b"trailing\n", &mut Vec::new())
    );

    mux.set_running([]);

    assert!(mux.core.format_output(
        1,
        backend.generation,
        b"accepted before stop\n",
        &mut Vec::new()
    ));
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn terminal_reconciliation_invalidates_a_backend_that_never_ran() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(1);

    mux.set_vm_states([], [], [(1, backend.generation)]);

    assert_eq!(
        mux.core
            .format_guest_output(1, backend.generation, b"late output\n"),
        None
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn stale_lifecycle_snapshot_does_not_invalidate_a_recreated_backend() {
    let mux = GuestConsoleMux::new();
    let old = mux.core.create_serial_backend(1);
    mux.set_running([1]);
    let current = mux.core.create_serial_backend(1);

    mux.set_vm_states([], [], [(1, old.generation)]);

    assert!(
        mux.core
            .format_output(1, current.generation, b"current\n", &mut Vec::new())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn stale_backend_removal_does_not_remove_a_recreated_backend() {
    let mux = GuestConsoleMux::new();
    mux.core.create_serial_backend(1);
    let stale = mux.backend_identity(1).unwrap();
    let current = mux.core.create_serial_backend(1);

    assert!(!mux.remove_if_backend(stale));
    assert!(
        mux.core
            .format_output(1, current.generation, b"current\n", &mut Vec::new())
    );

    let current_identity = mux.backend_identity(1).unwrap();
    assert!(mux.remove_if_backend(current_identity));
    assert!(
        !mux.core
            .format_output(1, current.generation, b"removed\n", &mut Vec::new())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn invalidated_backend_identity_still_removes_the_same_incarnation() {
    let mux = GuestConsoleMux::new();
    mux.core.create_serial_backend(1);
    let identity = mux.backend_identity(1).unwrap();

    mux.mark_stopped(1);

    assert!(mux.remove_if_backend(identity));
    assert!(!mux.core.lock_state().guests.contains_key(&1));
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn deferred_output_restores_pruned_startup_formatting_state() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(1);

    mux.set_vm_states([], [], []);

    assert!(
        mux.core
            .format_output(1, backend.generation, b"startup\n", &mut Vec::new())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn host_log_record_terminates_an_open_guest_line() {
    let mux = GuestConsoleMux::new();
    {
        let mut state = mux.core.lock_state();
        state.output.start_boot_multiplex();
        assert_eq!(state.output.format(1, false, b"guest> "), b"guest> ");
    }

    assert_eq!(
        mux.route_host_log(b"host record\n", 0, 0),
        Some(b"\nhost record\n".to_vec())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn foreground_guest_buffers_whole_host_records_and_replays_on_detach() {
    let mux = GuestConsoleMux::new();
    {
        let mut state = mux.core.lock_state();
        state.output.enter_interactive(1);
    }
    assert_eq!(mux.route_host_log(b"first\n", 0, 0), None);
    assert_eq!(mux.route_host_log(b"second\n", 0, 0), None);

    let mut state = mux.core.lock_state();
    state.output.buffer_all();
    let mut replay = Vec::new();
    append_host_log_replay(&mut state, &mut replay);
    assert_eq!(replay, b"first\nsecond\n");
}

fn route_shortcut(mux: &GuestConsoleMux, suffix: u8) -> ConsoleInputEvent {
    assert_eq!(
        mux.route_host_byte(CTRL_X).event,
        ConsoleInputEvent::Consumed
    );
    mux.route_host_byte(suffix).event
}

fn attach_boot_multiplexed(
    mux: &GuestConsoleMux,
    running: impl IntoIterator<Item = VMId>,
    vm_id: VMId,
) {
    mux.set_running(running);
    let _output_guard = mux.core.lock_output();
    let mut state = mux.core.lock_state();
    assert!(state.running.contains(&vm_id));
    state.attached = Some(vm_id);
    state.last_attached = Some(vm_id);
    state.shortcut_prefix_pending = false;
    state.output.start_boot_multiplex();
    state.output.request_preemption(vm_id);
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn guest_output_stays_buffered_until_explicit_console_activation() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(1);
    mux.set_running([1]);

    assert_eq!(
        mux.core
            .format_guest_output(1, backend.generation, b"guest boot\n"),
        Some(Vec::new())
    );
    assert!(mux.attach(1));
    assert_eq!(mux.activate(1), Some(b"guest boot\n".to_vec()));
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn stopped_guest_keeps_buffered_output_for_later_replay() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(1);
    mux.set_running([1]);

    assert_eq!(
        mux.core
            .format_guest_output(1, backend.generation, b"guest result\n"),
        Some(Vec::new())
    );
    assert!(!mux.mark_stopped(1));

    assert_eq!(
        mux.core.lock_state().output.select_foreground(1),
        b"guest result\n"
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn state_reconciliation_keeps_newly_stopped_guest_output() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(2);
    mux.set_running([2]);

    assert_eq!(
        mux.core
            .format_guest_output(2, backend.generation, b"completed\n"),
        Some(Vec::new())
    );
    assert_eq!(mux.set_running([]), None);

    assert_eq!(
        mux.core.lock_state().output.select_foreground(2),
        b"completed\n"
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn ctrl_x_h_detaches_the_foreground_guest() {
    let mux = GuestConsoleMux::new();
    mux.core.create_serial_backend(7);
    attach_boot_multiplexed(&mux, [7], 7);

    assert_eq!(mux.route_host_byte(0x18).event, ConsoleInputEvent::Consumed);
    assert_eq!(
        mux.route_host_byte(b'h').event,
        ConsoleInputEvent::Detached(7)
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn network_input_reaches_its_guest_without_changing_physical_foreground() {
    let mux = GuestConsoleMux::new();
    let backend_1 = mux.core.create_serial_backend(1);
    let backend_2 = mux.core.create_serial_backend(2);
    attach_boot_multiplexed(&mux, [1, 2], 1);

    assert_eq!(mux.route_network_input(2, b"uptime\r"), Some(false));
    assert_eq!(mux.attached_vm(), Some(1));

    let mut input = [0u8; 16];
    assert_eq!(backend_1.try_read(&mut input), 0);
    let read = backend_2.try_read(&mut input);
    assert_eq!(&input[..read], b"uptime\r");
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn network_input_rejects_stopped_and_stale_guest_backends() {
    let mux = GuestConsoleMux::new();
    mux.core.create_serial_backend(1);
    mux.set_running([1]);
    mux.mark_stopped(1);

    assert_eq!(mux.route_network_input(1, b"ignored"), None);
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn guest_input_overflow_is_reported_once_until_the_guest_drains_input() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(1);
    let mut state = mux.core.lock_state();
    state.attached = Some(1);

    assert!(!enqueue_guest_input(
        &mut state,
        1,
        &[b'x'; INPUT_QUEUE_CAPACITY]
    ));
    assert!(
        route_literal_input(&mut state, b"y", ConsoleInputEvent::ShellByte(b'y'))
            .input_overflow
            .is_some()
    );
    assert!(
        route_literal_input(&mut state, b"z", ConsoleInputEvent::ShellByte(b'z'))
            .input_overflow
            .is_none()
    );
    drop(state);

    assert_eq!(backend.try_read(&mut [0]), 1);
    let mut state = mux.core.lock_state();
    assert!(!enqueue_guest_input(&mut state, 1, b"w"));
    assert!(enqueue_guest_input(&mut state, 1, b"q"));
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn console_shortcuts_detach_and_cycle_running_guests() {
    let mux = GuestConsoleMux::new();
    for vm_id in [2, 7, 10] {
        mux.core.create_serial_backend(vm_id);
    }
    attach_boot_multiplexed(&mux, [10, 2, 7], 2);

    assert_eq!(route_shortcut(&mux, b']'), ConsoleInputEvent::Attached(7));
    assert_eq!(route_shortcut(&mux, b']'), ConsoleInputEvent::Attached(10));
    assert_eq!(route_shortcut(&mux, b'['), ConsoleInputEvent::Attached(7));
    assert_eq!(route_shortcut(&mux, b'h'), ConsoleInputEvent::Detached(7));
    assert_eq!(mux.attached_vm(), None);
    assert_eq!(route_shortcut(&mux, b']'), ConsoleInputEvent::Attached(10));
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn non_shortcut_ctrl_x_sequences_reach_the_current_console() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(7);
    attach_boot_multiplexed(&mux, [7], 7);

    assert_eq!(route_shortcut(&mux, b'z'), ConsoleInputEvent::Consumed);
    let mut input = [0u8; 2];
    assert_eq!(backend.try_read(&mut input), 2);
    assert_eq!(input, [CTRL_X, b'z']);

    assert_eq!(route_shortcut(&mux, b'h'), ConsoleInputEvent::Detached(7));
    assert_eq!(
        route_shortcut(&mux, b'z'),
        ConsoleInputEvent::ShellSequence(CTRL_X, b'z')
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn doubled_ctrl_x_reaches_the_current_console_as_one_byte() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(7);
    attach_boot_multiplexed(&mux, [7], 7);

    assert_eq!(route_shortcut(&mux, CTRL_X), ConsoleInputEvent::Consumed);
    let mut input = [0u8; 2];
    assert_eq!(backend.try_read(&mut input), 1);
    assert_eq!(input[0], CTRL_X);
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn stopping_foreground_guest_returns_to_shell() {
    let mux = GuestConsoleMux::new();
    mux.core.create_serial_backend(3);
    attach_boot_multiplexed(&mux, [3], 3);

    assert_eq!(mux.set_running([]), Some(3));
    assert_eq!(mux.attached_vm(), None);
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn stopped_or_removed_guest_invalidates_its_serial_backend_generation() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(4);
    attach_boot_multiplexed(&mux, [4], 4);
    assert_eq!(mux.route_host_byte(b'x').event, ConsoleInputEvent::Consumed);

    assert!(mux.mark_stopped(4));

    let mut input = [0u8; 1];
    assert_eq!(backend.try_read(&mut input), 0);
    assert_eq!(
        mux.core
            .format_guest_output(4, backend.generation, b"late output"),
        None
    );

    let removed_backend = mux.core.create_serial_backend(3);
    mux.remove(3);
    assert_eq!(removed_backend.try_write(b"late output"), 0);
    assert!(!mux.core.lock_state().guests.contains_key(&3));
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn multiple_running_guests_receive_line_prefixes() {
    let mux = GuestConsoleMux::new();
    mux.core.lock_state().output.start_boot_multiplex();
    let backend_1 = mux.core.create_serial_backend(1);
    mux.set_running([1]);
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"boot\n"),
        Some(b"boot\n".to_vec())
    );

    let backend_2 = mux.core.create_serial_backend(2);
    mux.set_running([1, 2]);
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"ready\nprompt"),
        Some(b"[VM 1] ready\n".to_vec())
    );
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"other\n"),
        Some(b"[VM 2] other\n".to_vec())
    );
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"> \n"),
        Some(b"[VM 1] prompt> \n".to_vec())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn default_attachment_preempts_an_unterminated_background_fragment() {
    let mux = GuestConsoleMux::new();
    mux.core.lock_state().output.start_boot_multiplex();
    let backend_1 = mux.core.create_serial_backend(1);
    let backend_2 = mux.core.create_serial_backend(2);
    mux.set_running([1, 2]);
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"background"),
        Some(Vec::new())
    );

    attach_boot_multiplexed(&mux, [1, 2], 1);
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"ready\n"),
        Some(b"[VM 1] ready\n".to_vec())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn foreground_input_preempts_an_unterminated_background_fragment() {
    let mux = GuestConsoleMux::new();
    let backend_1 = mux.core.create_serial_backend(1);
    let backend_2 = mux.core.create_serial_backend(2);
    attach_boot_multiplexed(&mux, [1, 2], 1);
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"ready\n"),
        Some(b"[VM 1] ready\n".to_vec())
    );
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"~ # "),
        Some(Vec::new())
    );

    assert_eq!(mux.route_host_byte(b'x').event, ConsoleInputEvent::Consumed);
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"echo\n"),
        Some(b"echo\n".to_vec())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn foreground_command_result_preempts_after_its_echo_completed() {
    let mux = GuestConsoleMux::new();
    let backend_1 = mux.core.create_serial_backend(1);
    let backend_2 = mux.core.create_serial_backend(2);
    attach_boot_multiplexed(&mux, [1, 2], 1);
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"~ # "),
        Some(Vec::new())
    );

    assert_eq!(mux.route_host_byte(b'x').event, ConsoleInputEvent::Consumed);
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"x\n"),
        Some(b"x\n".to_vec())
    );
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"waiting"),
        Some(Vec::new())
    );

    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"RESULT\n"),
        Some(b"RESULT\n".to_vec())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn first_foreground_input_enters_interactive_exclusive_mode() {
    let mux = GuestConsoleMux::new();
    let backend_1 = mux.core.create_serial_backend(1);
    let backend_2 = mux.core.create_serial_backend(2);
    attach_boot_multiplexed(&mux, [1, 2], 1);
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"vm1 booted\n"),
        Some(b"[VM 1] vm1 booted\n".to_vec())
    );
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"vm2 booted\n"),
        Some(b"[VM 2] vm2 booted\n".to_vec())
    );
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"~ # "),
        Some(Vec::new())
    );

    let routed = mux.route_host_byte(b'x');
    assert_eq!(routed.event, ConsoleInputEvent::Consumed);
    assert_eq!(routed.host_output, b"~ # ");
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"background\n"),
        Some(Vec::new())
    );
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"result\n"),
        Some(b"result\n".to_vec())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn switching_guests_replays_background_log_before_direct_output() {
    let mux = GuestConsoleMux::new();
    let backend_1 = mux.core.create_serial_backend(1);
    let backend_2 = mux.core.create_serial_backend(2);
    attach_boot_multiplexed(&mux, [1, 2], 1);

    assert_eq!(mux.route_host_byte(b'x').event, ConsoleInputEvent::Consumed);
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"foreground\n"),
        Some(b"foreground\n".to_vec())
    );
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"background\n"),
        Some(Vec::new())
    );

    assert_eq!(
        mux.route_host_byte(CTRL_X).event,
        ConsoleInputEvent::Consumed
    );
    let switched = mux.route_host_byte(b']');
    assert_eq!(switched.event, ConsoleInputEvent::Attached(2));
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"before activation\n"),
        Some(Vec::new())
    );
    assert_eq!(
        mux.activate(2),
        Some(b"background\nbefore activation\n".to_vec())
    );
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"direct\n"),
        Some(b"direct\n".to_vec())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn detaching_buffers_all_guest_output() {
    let mux = GuestConsoleMux::new();
    let backend = mux.core.create_serial_backend(1);
    attach_boot_multiplexed(&mux, [1], 1);
    assert_eq!(mux.route_host_byte(b'x').event, ConsoleInputEvent::Consumed);
    assert_eq!(
        mux.core.format_guest_output(1, backend.generation, b"~ # "),
        Some(b"~ # ".to_vec())
    );

    assert_eq!(
        mux.route_host_byte(CTRL_X).event,
        ConsoleInputEvent::Consumed
    );
    let detached = mux.route_host_byte(b'h');
    assert_eq!(detached.event, ConsoleInputEvent::Detached(1));
    assert_eq!(detached.host_output, b"\n");
    assert_eq!(
        mux.core
            .format_guest_output(1, backend.generation, b"while detached\n"),
        Some(Vec::new())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn switching_guests_terminates_unfinished_foreground_output() {
    let mux = GuestConsoleMux::new();
    let backend_1 = mux.core.create_serial_backend(1);
    mux.core.create_serial_backend(2);
    attach_boot_multiplexed(&mux, [1, 2], 1);
    assert_eq!(mux.route_host_byte(b'x').event, ConsoleInputEvent::Consumed);
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"~ # "),
        Some(b"~ # ".to_vec())
    );

    assert_eq!(
        mux.route_host_byte(CTRL_X).event,
        ConsoleInputEvent::Consumed
    );
    let switched = mux.route_host_byte(b']');

    assert_eq!(switched.event, ConsoleInputEvent::Attached(2));
    assert_eq!(switched.host_output, b"\n");
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn guest_switch_preempts_an_unterminated_background_fragment() {
    let mux = GuestConsoleMux::new();
    let backend_1 = mux.core.create_serial_backend(1);
    let backend_2 = mux.core.create_serial_backend(2);
    attach_boot_multiplexed(&mux, [1, 2], 1);
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"ready\n"),
        Some(b"[VM 1] ready\n".to_vec())
    );
    assert_eq!(
        mux.core
            .format_guest_output(1, backend_1.generation, b"~ # "),
        Some(Vec::new())
    );

    assert_eq!(
        mux.route_host_byte(CTRL_X).event,
        ConsoleInputEvent::Consumed
    );
    let switched = mux.route_host_byte(b']');
    assert_eq!(switched.event, ConsoleInputEvent::Attached(2));
    assert_eq!(mux.activate(2), Some(Vec::new()));
    assert_eq!(
        mux.core
            .format_guest_output(2, backend_2.generation, b"ready\n"),
        Some(b"ready\n".to_vec())
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn replacement_backend_invalidates_the_previous_vm_generation() {
    let mux = GuestConsoleMux::new();
    let stale_backend = mux.core.create_serial_backend(8);
    let current_backend = mux.core.create_serial_backend(8);
    attach_boot_multiplexed(&mux, [8], 8);
    mux.route_host_byte(b'x');

    let mut input = [0u8; 1];
    assert_eq!(stale_backend.try_read(&mut input), 0);
    assert_eq!(current_backend.try_read(&mut input), 1);
    assert_eq!(input, [b'x']);
    assert_eq!(
        mux.core
            .format_guest_output(8, stale_backend.generation, b"stale"),
        None
    );
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn stale_backends_leave_output_arbitration_unchanged() {
    let mux = GuestConsoleMux::new();

    let stopped = mux.core.create_serial_backend(1);
    mux.set_running([1]);
    mux.mark_stopped(1);
    let stopped_snapshot = mux.core.lock_state().output.snapshot();
    assert_eq!(stopped.try_write(b"late stopped output"), 0);
    assert_eq!(mux.core.lock_state().output.snapshot(), stopped_snapshot);

    let removed = mux.core.create_serial_backend(2);
    mux.set_running([2]);
    mux.remove(2);
    let removed_snapshot = mux.core.lock_state().output.snapshot();
    assert_eq!(removed.try_write(b"late removed output"), 0);
    assert_eq!(mux.core.lock_state().output.snapshot(), removed_snapshot);

    let replaced = mux.core.create_serial_backend(3);
    mux.set_running([3]);
    let _current = mux.core.create_serial_backend(3);
    let replaced_snapshot = mux.core.lock_state().output.snapshot();
    assert_eq!(replaced.try_write(b"late replaced output"), 0);
    assert_eq!(mux.core.lock_state().output.snapshot(), replaced_snapshot);
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn live_output_follows_the_unwritten_replay_suffix() {
    let mux = &GUEST_CONSOLE_MUX;
    let id = 73;
    let backend = mux.core.create_serial_backend(id);
    mux.mark_running(id);
    let mut worker = SerialOutputWorker::default();
    let mut replay = Vec::new();
    for _ in 0..5 {
        let bytes = [b'r'; SERIAL_BATCH];
        assert_eq!(backend.try_write(&bytes), bytes.len());
        replay.extend_from_slice(&bytes);
        worker
            .service(
                || 0,
                |_, bytes| {
                    assert!(bytes.is_empty());
                    Ok(())
                },
            )
            .unwrap();
    }
    assert!(mux.attach(id));
    let queued = mux.activate(id).unwrap();
    assert_eq!(queued, replay);
    let mut output = queued[..512].to_vec();
    assert_eq!(backend.try_write(b"live"), 4);
    worker
        .service(
            || queued.len() - 512,
            |prior, bytes| {
                output.extend_from_slice(&queued[512..512 + prior]);
                output.extend_from_slice(bytes);
                Ok(())
            },
        )
        .unwrap();
    mux.remove(id);
    replay.extend_from_slice(b"live");
    assert!(output == replay, "live bytes overtook queued replay");
}
