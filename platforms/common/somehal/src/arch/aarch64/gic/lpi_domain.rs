//! All translation services below one GIC share its redistributor tables
//! and physical INTID space. Each ITS retains its own event numbers.

pub(crate) const LPI_INTID_BASE: u32 = 8192;
pub(crate) const LPI_ID_BITS: u8 = 16;
pub(crate) const LPI_LIMIT: u32 = 1 << LPI_ID_BITS;

pub(crate) struct LpiDomain<T> {
    tables: Option<T>,
    next: u32,
}

impl<T> LpiDomain<T> {
    pub(crate) const fn new() -> Self {
        Self {
            tables: None,
            next: LPI_INTID_BASE,
        }
    }

    pub(crate) fn initialize<E>(&mut self, create: impl FnOnce() -> Result<T, E>) -> Result<(), E> {
        if self.tables.is_none() {
            self.tables = Some(create()?);
        }
        Ok(())
    }

    pub(crate) fn tables(&self) -> Option<&T> {
        self.tables.as_ref()
    }

    pub(crate) fn reserve(&mut self, count: u16) -> Option<u32> {
        let first = self.next;
        let end = first.checked_add(u32::from(count))?;
        if self.tables.is_none() || count == 0 || end > LPI_LIMIT {
            return None;
        }
        self.next = end;
        Some(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_its_preserves_the_first_table_and_allocations() {
        let mut domain = LpiDomain::new();
        assert_eq!(domain.reserve(1), None);
        domain.initialize(|| Ok::<_, ()>(17)).unwrap();
        let first = domain.reserve(22).unwrap();
        domain.initialize(|| Ok::<_, ()>(23)).unwrap();
        assert_eq!(domain.tables(), Some(&17));
        assert_eq!(domain.reserve(22), Some(first + 22));
        assert_eq!(domain.reserve(u16::MAX), None);
        let remaining = LPI_LIMIT - first - 44;
        assert_eq!(domain.reserve(remaining as u16), Some(first + 44));
        assert_eq!(domain.reserve(1), None);
    }
}
