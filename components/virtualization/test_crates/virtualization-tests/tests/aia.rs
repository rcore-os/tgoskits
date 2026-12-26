//! Controller contracts independent of host CSR and MMIO access.
use riscv_vaplic::Aplic;

fn messages(domain: &mut Aplic) -> Vec<(usize, u32)> {
    let mut messages = Vec::new();
    domain
        .deliver::<()>(|msi| {
            messages.push((msi.hart, msi.identity.get()));
            Ok(())
        })
        .unwrap();
    messages
}

#[test]
fn level_msi_requires_reassertion_or_explicit_resampling() {
    let mut domain = Aplic::new(35, 2, 63).unwrap();
    domain.write(4 * 35, 6);
    domain.write(0x308c, (1 << 18) | 12);
    domain.set_input(35, true);
    domain.write(0x1e04, 8);
    assert_eq!(domain.read(0x1e04), Some(8));
    assert_eq!(domain.read(0x1f04), Some(0));
    assert!(messages(&mut domain).is_empty());
    assert_eq!(domain.read(0x1c04), Some(8));
    domain.write(0, 0x104);
    assert_eq!(messages(&mut domain), [(1, 12)]);
    assert_eq!(domain.read(0x1d04), Some(8));
    assert_eq!(domain.read(0x1c04), Some(0));
    domain.set_input(35, true);
    assert!(messages(&mut domain).is_empty());
    domain.write(0x1cdc, 35);
    assert_eq!(messages(&mut domain), [(1, 12)]);
    domain.set_input(35, false);
    domain.write(0x1cdc, 35);
    assert!(messages(&mut domain).is_empty());
    domain.set_input(35, true);
    assert_eq!(messages(&mut domain), [(1, 12)]);
    domain.write(0x1fdc, 35);
    domain.write(0x1cdc, 35);
    domain.set_input(35, false);
    domain.write(0x1edc, 35);
    assert!(messages(&mut domain).is_empty());
    domain.write(0x1f04, 8);
    assert_eq!(domain.read(0x1e04), Some(0));
}

#[test]
fn unaddressable_and_rejected_messages_never_escape_the_domain() {
    let mut domain = Aplic::new(1023, 2, 63).unwrap();
    domain.write(0, 0x104);
    domain.write(4, 4);
    domain.write(0xffc, 1);
    domain.write(0x1e00, 2);
    domain.write(0x1e7c, 1 << 31);
    domain.set_input(1, true);
    domain.set_input(1, false);
    domain.write(0x2004, 1023u32.to_be());
    for invalid in [0, 64, (2 << 18) | 12] {
        domain.write(0x3004, invalid);
        assert!(messages(&mut domain).is_empty());
    }
    domain.write(0x3004, 7);
    domain.write(0x3ffc, 8);
    domain.write(0x3000, (1 << 18) | 9);
    domain.write(0x3000, 10);
    assert_eq!(
        domain.deliver(|msi| match msi.identity.get() {
            7 => Ok(()),
            8 => Err("busy"),
            _ => panic!("GENMSI overtook an earlier message"),
        }),
        Err("busy")
    );
    assert_eq!(domain.read(0x1c7c), Some(1 << 31));
    assert_eq!(messages(&mut domain), [(0, 8), (1, 9)]);
    assert!(messages(&mut domain).is_empty());
    domain.write(4, 0);
    domain.write(0x1cdc, 1);
    assert_eq!(domain.read(0x3004), Some(0));
    assert_eq!(domain.read(0x1e00), Some(0));
    assert!(!domain.write(1, u32::MAX));
    assert!(!domain.set_input(0, true));
}

#[test]
fn leaf_delegation_disables_and_resets_a_live_source() {
    let mut domain = Aplic::new(1, 1, 63).unwrap();
    domain.write(4, 6);
    domain.write(0x3004, 12);
    domain.write(0x1edc, 1);
    domain.set_input(1, true);
    assert_eq!(domain.read(0x1c00), Some(2));

    // The domain has no children. D overrides the low source mode bits.
    domain.write(4, (1 << 10) | 6);
    for offset in [4, 0x1c00, 0x1d00, 0x1e00, 0x3004] {
        assert_eq!(domain.read(offset), Some(0), "register {offset:#x}");
    }
    domain.write(0, 0x104);
    assert!(messages(&mut domain).is_empty());
    domain.write(4, 6);
    assert_eq!(domain.read(0x1d00), Some(2));
}

#[test]
fn guest_files_follow_probed_lines_and_never_alias_neighboring_harts() {
    use riscv_vaplic::{GuestFiles, ImsicIdentity};

    // Only files 2 and 5 are both present and inside the firmware range.
    let pool = GuestFiles::new(3, 0x40000, 0x46000, 6, 0b1110_0101, 63).unwrap();
    assert!(pool.acquire(127).is_none());
    let first = pool.acquire(63).unwrap();
    assert_eq!(first.index_on(3), Some(2));
    assert_eq!(first.index_on(0), None);
    assert_eq!(first.page(), 0x42000);
    assert!(!first.accepts(ImsicIdentity::new(64).unwrap()));
    let second = pool.acquire(63).unwrap();
    assert_eq!(second.page(), 0x45000);
    assert!(pool.acquire(63).is_none());
    // SAFETY: no hardware, mappings or producers were attached to this lease.
    unsafe { second.release() };
    assert_eq!(pool.acquire(63).unwrap().page(), 0x45000);
    assert!(pool.acquire(63).is_none());
}
