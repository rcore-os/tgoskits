use core::mem;

/// Finish every independent revocation and retain exclusive ownership if
/// any published object might still be accessible to firmware.
pub(super) fn finish<G, E>(
    guard: G,
    revocations: impl IntoIterator<Item = Result<(), E>>,
) -> Result<(), E> {
    let mut failure = None;
    for result in revocations {
        if let Err(error) = result {
            failure.get_or_insert(error);
        }
    }
    if let Some(error) = failure {
        mem::forget(guard);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::cell::Cell;

    use super::finish;

    struct Lease<'a>(&'a Cell<bool>);

    impl<'a> Lease<'a> {
        fn acquire(held: &'a Cell<bool>) -> Option<Self> {
            (!held.replace(true)).then(|| Self(held))
        }
    }

    impl Drop for Lease<'_> {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }

    #[test]
    fn grants_another_lease_only_after_all_installed_interfaces_are_revoked() {
        // A transaction may have installed only a prefix before failing.
        // Return or cancellation uses the same rollback decision.
        for installed in 0..=5 {
            for failure in 0..=installed {
                let held = Cell::new(false);
                let lease = Lease::acquire(&held).unwrap();
                let visited = Cell::new(0);
                let revocations = (0..installed).map(|step| {
                    visited.set(visited.get() + 1);
                    assert!(Lease::acquire(&held).is_none());
                    if step == failure { Err(step) } else { Ok(()) }
                });
                let result = finish(lease, revocations);
                assert_eq!(visited.get(), installed);
                if failure < installed {
                    assert_eq!(result, Err(failure));
                    assert!(Lease::acquire(&held).is_none());
                } else {
                    assert_eq!(result, Ok(()));
                    assert!(Lease::acquire(&held).is_some());
                }
            }
        }
    }
}
