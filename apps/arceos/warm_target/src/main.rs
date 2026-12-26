#![no_std]
#![no_main]

extern crate ax_std as std;

#[unsafe(no_mangle)]
fn main() {
    let record = someboot::kexec::record().expect("expected a hot entry");
    assert_eq!(record.cmdline().unwrap(), "warm=arceos");
    assert!(record.reclaim_len > 0);
    let pc = ax_hal::mem::virt_to_phys((main as *const () as usize).into());
    assert!(
        record
            .image
            .contains(someboot::boot_resources::PhysicalRange::new(
                pc.as_usize() as u64,
                1,
            ))
    );
    let args = ax_hal::boot::bootargs().unwrap();
    assert_eq!(args, "warm=arceos");
    std::println!("WARM_TARGET_OK ranges={}", record.reclaim_len);
    std::println!("HOST_CMDLINE: {args}");
    std::println!("Hello, world!");
    std::process::exit(0);
}
