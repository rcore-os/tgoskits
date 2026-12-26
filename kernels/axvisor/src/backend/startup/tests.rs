use super::StartupSelection;

fn parse(bootargs: &str) -> anyhow::Result<StartupSelection> {
    StartupSelection::parse(Some(bootargs), |id| [1, 2].contains(&id))
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn absent_selectors_leave_builtin_guests_unselected() {
    let selection = parse("root=/dev/vda axvisor.vm_starting=1").unwrap();
    assert!(selection.start().is_empty());
    assert!(selection.prepare().is_empty());
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn quoted_selectors_preserve_order_and_stop_at_the_guest_delimiter() {
    let selection = parse("root=/dev/vda axvisor.vm_start=\"2,1\" -- axvisor.vm_start=2").unwrap();
    assert_eq!(selection.start(), [2, 1]);
    assert!(selection.prepare().is_empty());
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn invalid_start_selectors_are_rejected() {
    for argument in [
        "axvisor.vm_start",
        "axvisor.vm_start=",
        "axvisor.vm_start=,1",
        "axvisor.vm_start=1,",
        "axvisor.vm_start=1,,2",
        "axvisor.vm_start=one",
        "axvisor.vm_start=+1",
        "axvisor.vm_start=1,1",
        "axvisor.vm_start=3",
        "axvisor.vm_start=184467440737095516160",
        "axvisor.vm_start=1 axvisor.vm_start=2",
    ] {
        assert!(parse(argument).is_err(), "{argument}");
    }
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn prepare_selector_defers_start_without_a_start_selector() {
    let selection =
        parse("root=/dev/vda axvisor.vm_prepare=\"2,1\" -- axvisor.vm_prepare=1").unwrap();
    assert!(selection.start().is_empty());
    assert_eq!(selection.prepare(), [2, 1]);
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn prepare_selector_coexists_with_the_start_selector() {
    let selection = parse("axvisor.vm_start=1 axvisor.vm_prepare=2").unwrap();
    assert_eq!(selection.start(), [1]);
    assert_eq!(selection.prepare(), [2]);
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn overlapping_start_and_prepare_selections_are_rejected() {
    let error = parse("axvisor.vm_start=1 axvisor.vm_prepare=1,2").unwrap_err();
    assert!(error.to_string().contains("both"), "{error}");
}

#[cfg_attr(axtest, axtest::axtest)]
#[cfg_attr(not(axtest), test)]
fn invalid_prepare_selectors_are_rejected() {
    for argument in [
        "axvisor.vm_prepare",
        "axvisor.vm_prepare=",
        "axvisor.vm_prepare=one",
        "axvisor.vm_prepare=1,1",
        "axvisor.vm_prepare=3",
        "axvisor.vm_prepare=1 axvisor.vm_prepare=2",
    ] {
        assert!(parse(argument).is_err(), "{argument}");
    }
}
