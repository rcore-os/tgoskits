use core::cmp::Ord;

#[cfg(feature = "verus")]
use vstd::prelude::*;

/// A trait for memory address types.
///
/// Memory address types here include both physical and virtual addresses, as
/// well as any other similar types like guest physical addresses in a
/// hypervisor.
///
/// This trait is automatically implemented for any type that is `Copy`,
/// `From<usize>`, `Into<usize>`, and `Ord`, providing a set of utility methods
/// for address alignment and arithmetic.
#[cfg_attr(feature = "verus", verus_verify)]
pub trait MemoryAddr:
    // The address type should be trivially copyable. This implies `Clone`.
    Copy
    // The address type should be convertible to and from `usize`.
    + From<usize>
    + Into<usize>
    // The address type should be comparable.
    + Ord
{
    // No required methods for now. Following are some utility methods.

    //
    // This section contains utility methods for address alignment.
    //

    /// Aligns the address downwards to the given alignment.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
                crate::verification::into_usize_obeys::<U>(),
                crate::verification::is_power_of_two(crate::verification::addr_usize(align)),
            ensures
                #[verifier::proof_note("addr_alignment_matches_numeric_view")]
                crate::verification::addr_align_down_matches(
                    self,
                    crate::verification::addr_usize(align),
                    ret,
                ),
        )
    )]
    fn align_down<U>(self, align: U) -> Self
    where
        U: Into<usize>,
    {
        let addr: usize = self.into();
        let align_value: usize = align.into();
        #[cfg(verus_only)]
        proof! {
            assert(addr as int == crate::verification::addr_to_usize(self));
            assert(align_value == crate::verification::addr_usize(align));
        }
        let result = crate::align_down(addr, align_value);
        let converted = Self::from(result);
        #[cfg(verus_only)]
        proof! {
            assert(converted == crate::verification::usize_to_addr::<Self>(result));
            assert(crate::verification::addr_to_usize(converted) == result as int);
            assert(result as int == crate::verification::align_down_value(addr, align_value));
        }
        converted
    }

    /// Aligns the address upwards to the given alignment.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
                crate::verification::into_usize_obeys::<U>(),
                crate::verification::is_power_of_two(crate::verification::addr_usize(align)),
                crate::verification::align_up_value(
                    crate::verification::addr_usize(self),
                    crate::verification::addr_usize(align),
                ) <= usize::MAX as int,
            ensures
                #[verifier::proof_note("addr_alignment_matches_numeric_view")]
                crate::verification::addr_align_up_matches(
                    self,
                    crate::verification::addr_usize(align),
                    ret,
                ),
        )
    )]
    fn align_up<U>(self, align: U) -> Self
    where
        U: Into<usize>,
    {
        let addr: usize = self.into();
        let align_value: usize = align.into();
        #[cfg(verus_only)]
        proof! {
            assert(addr as int == crate::verification::addr_to_usize(self));
            assert(align_value == crate::verification::addr_usize(align));
            assert(addr == crate::verification::addr_usize(self));
        }
        let result = crate::align_up(addr, align_value);
        let converted = Self::from(result);
        #[cfg(verus_only)]
        proof! {
            assert(converted == crate::verification::usize_to_addr::<Self>(result));
            assert(crate::verification::addr_to_usize(converted) == result as int);
            assert(result as int == crate::verification::align_up_value(addr, align_value));
        }
        converted
    }

    /// Returns the offset of the address within the given alignment.
    #[inline]
    #[must_use = "this function has no side effects, so it can be removed if the return value is not used"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
                crate::verification::into_usize_obeys::<U>(),
                crate::verification::is_power_of_two(crate::verification::addr_usize(align)),
            ensures
                #[verifier::proof_note("addr_alignment_matches_numeric_view")]
                crate::verification::addr_align_offset_matches(
                    self,
                    crate::verification::addr_usize(align),
                    ret,
                ),
        )
    )]
    fn align_offset<U>(self, align: U) -> usize
    where
        U: Into<usize>,
    {
        let addr: usize = self.into();
        let align_value: usize = align.into();
        #[cfg(verus_only)]
        proof! {
            assert(addr as int == crate::verification::addr_to_usize(self));
            assert(align_value == crate::verification::addr_usize(align));
        }
        let result = crate::align_offset(addr, align_value);
        #[cfg(verus_only)]
        proof! {
            assert(result as int == crate::verification::alignment_offset(addr, align_value));
        }
        result
    }

    /// Checks whether the address has the demanded alignment.
    #[inline]
    #[must_use = "this function has no side effects, so it can be removed if the return value is not used"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
                crate::verification::into_usize_obeys::<U>(),
                crate::verification::is_power_of_two(crate::verification::addr_usize(align)),
            ensures
                #[verifier::proof_note("addr_alignment_matches_numeric_view")]
                crate::verification::addr_is_aligned_matches(
                    self,
                    crate::verification::addr_usize(align),
                    ret,
                ),
        )
    )]
    fn is_aligned<U>(self, align: U) -> bool
    where
        U: Into<usize>,
    {
        let addr: usize = self.into();
        let align_value: usize = align.into();
        #[cfg(verus_only)]
        proof! {
            assert(addr as int == crate::verification::addr_to_usize(self));
            assert(align_value == crate::verification::addr_usize(align));
        }
        let result = crate::is_aligned(addr, align_value);
        #[cfg(verus_only)]
        proof! {
            assert(result == (crate::verification::alignment_offset(addr, align_value) == 0));
        }
        result
    }

    /// Aligns the address downwards to 4096 (bytes).
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
            ensures
                #[verifier::proof_note("addr_alignment_matches_numeric_view")]
                crate::verification::addr_align_down_matches(
                    self,
                    crate::PAGE_SIZE_4K,
                    ret,
                ),
        )
    )]
    fn align_down_4k(self) -> Self {
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_is_power_of_two_4k();
        }
        let addr: usize = self.into();
        let result = crate::align_down(addr, crate::PAGE_SIZE_4K);
        let converted = Self::from(result);
        #[cfg(verus_only)]
        proof! {
            assert(converted == crate::verification::usize_to_addr::<Self>(result));
            assert(crate::verification::addr_to_usize(converted) == result as int);
            assert(result as int == crate::verification::align_down_value(addr, crate::PAGE_SIZE_4K));
        }
        converted
    }

    /// Aligns the address upwards to 4096 (bytes).
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
                crate::verification::align_up_value(
                    crate::verification::addr_usize(self),
                    crate::PAGE_SIZE_4K,
                ) <= usize::MAX as int,
            ensures
                #[verifier::proof_note("addr_alignment_matches_numeric_view")]
                crate::verification::addr_align_up_matches(
                    self,
                    crate::PAGE_SIZE_4K,
                    ret,
                ),
        )
    )]
    fn align_up_4k(self) -> Self {
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_is_power_of_two_4k();
        }
        let addr: usize = self.into();
        let result = crate::align_up(addr, crate::PAGE_SIZE_4K);
        let converted = Self::from(result);
        #[cfg(verus_only)]
        proof! {
            assert(converted == crate::verification::usize_to_addr::<Self>(result));
            assert(crate::verification::addr_to_usize(converted) == result as int);
            assert(result as int == crate::verification::align_up_value(addr, crate::PAGE_SIZE_4K));
        }
        converted
    }

    /// Returns the offset of the address within a 4K-sized page.
    #[inline]
    #[must_use = "this function has no side effects, so it can be removed if the return value is not used"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
            ensures
                #[verifier::proof_note("addr_alignment_matches_numeric_view")]
                crate::verification::addr_align_offset_matches(
                    self,
                    crate::PAGE_SIZE_4K,
                    ret,
                ),
        )
    )]
    fn align_offset_4k(self) -> usize {
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_is_power_of_two_4k();
        }
        let addr: usize = self.into();
        let result = crate::align_offset(addr, crate::PAGE_SIZE_4K);
        #[cfg(verus_only)]
        proof! {
            assert(result as int == crate::verification::alignment_offset(addr, crate::PAGE_SIZE_4K));
        }
        result
    }

    /// Checks whether the address is 4K-aligned.
    #[inline]
    #[must_use = "this function has no side effects, so it can be removed if the return value is not used"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
            ensures
                #[verifier::proof_note("addr_alignment_matches_numeric_view")]
                crate::verification::addr_is_aligned_matches(
                    self,
                    crate::PAGE_SIZE_4K,
                    ret,
                ),
        )
    )]
    fn is_aligned_4k(self) -> bool {
        #[cfg(verus_only)]
        proof! {
            crate::verification::lemma_is_power_of_two_4k();
        }
        let addr: usize = self.into();
        let result = crate::is_aligned(addr, crate::PAGE_SIZE_4K);
        #[cfg(verus_only)]
        proof! {
            assert(result == (crate::verification::alignment_offset(addr, crate::PAGE_SIZE_4K) == 0));
        }
        result
    }

    //
    // This section contains utility methods for address arithmetic.
    //

    /// Adds a given offset to the address to get a new address.
    /// 
    /// # Panics
    /// 
    /// Panics if the result overflows.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
                crate::verification::addr_to_usize(self) + offset as int >= 0,
                crate::verification::addr_to_usize(self) + offset as int <= usize::MAX as int,
            ensures
                crate::verification::addr_to_usize(ret)
                    == crate::verification::addr_to_usize(self) + offset as int,
        )
    )]
    fn offset(self, offset: isize) -> Self {
        // todo: use `strict_add_signed` when it's stable.
        let value: usize = self.into();
        #[cfg(verus_only)]
        proof! {
            assert(value as int == crate::verification::addr_to_usize(self));
            assert(value as int + offset as int >= 0);
            assert(value as int + offset as int <= usize::MAX as int);
            assert(usize::checked_add_signed(value, offset) is Some);
        }
        let sum = usize::checked_add_signed(value, offset).expect("overflow in `MemoryAddr::offset`");
        let converted = Self::from(sum);
        #[cfg(verus_only)]
        proof! {
            assert(converted == crate::verification::usize_to_addr::<Self>(sum));
            assert(crate::verification::addr_to_usize(converted) == sum as int);
        }
        converted
    }

    /// Adds a given offset to the address to get a new address.
    /// 
    /// Unlike `offset`, this method always wraps around on overflow.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    fn wrapping_offset(self, offset: isize) -> Self {
        Self::from(usize::wrapping_add_signed(self.into(), offset))
    }

    /// Gets the distance between two addresses.
    /// 
    /// # Panics
    /// 
    /// Panics if the result is not representable by `isize`.
    #[inline]
    #[must_use = "this function has no side effects, so it can be removed if the return value is not used"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
                isize::MIN as int
                    <= crate::verification::addr_to_usize(self)
                        - crate::verification::addr_to_usize(base),
                crate::verification::addr_to_usize(self)
                    - crate::verification::addr_to_usize(base) <= isize::MAX as int,
            ensures
                ret as int == crate::verification::addr_to_usize(self)
                    - crate::verification::addr_to_usize(base),
        )
    )]
    fn offset_from(self, base: Self) -> isize {
        let left: usize = self.into();
        let right: usize = base.into();
        #[cfg(verus_only)]
        proof! {
            assert(left as int == crate::verification::addr_to_usize(self));
            assert(right as int == crate::verification::addr_to_usize(base));
            if left >= right {
                assert(left - right <= isize::MAX as usize);
            } else {
                assert(right - left <= (isize::MAX as usize) + 1);
            }
        }
        if left >= right {
            let diff = left - right;
            #[cfg(verus_only)]
            proof! {
                assert(diff as int <= isize::MAX as int);
                assert(isize::MIN as int <= diff as int);
            }
            let result = isize::try_from(diff)
                .expect("overflow in `MemoryAddr::offset_from`");
            #[cfg(verus_only)]
            proof! {
                assert(result as int == diff as int);
                assert(left as int - right as int == diff as int);
            }
            result
        } else {
            let diff = right - left;
            let reduced = diff - 1;
            #[cfg(verus_only)]
            proof! {
                assert(1 <= diff as int);
                assert(diff as int <= (isize::MAX as int) + 1);
                assert(reduced as int == diff as int - 1);
                assert(0 <= reduced as int);
                assert(reduced as int <= isize::MAX as int);
            }
            let positive = isize::try_from(reduced)
                .expect("overflow in `MemoryAddr::offset_from`");
            #[cfg(verus_only)]
            proof! {
                assert(positive as int == diff as int - 1);
                assert(0 <= positive as int && positive as int <= isize::MAX as int);
            }
            let result = -positive - 1;
            #[cfg(verus_only)]
            proof! {
                assert(result as int == -(diff as int));
                assert(left as int - right as int == -(diff as int));
            }
            result
        }
    }

    /// Adds a given **unsigned** offset to the address to get a new address.
    /// 
    /// This method is similar to `offset`, but it takes an unsigned offset.
    /// 
    /// # Panics
    /// 
    /// Panics if the result overflows.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
                crate::verification::addr_to_usize(self) + rhs as int <= usize::MAX as int,
            ensures
                crate::verification::addr_to_usize(ret)
                    == crate::verification::addr_to_usize(self) + rhs as int,
        )
    )]
    fn add(self, rhs: usize) -> Self {
        let value: usize = self.into();
        #[cfg(verus_only)]
        proof! {
            assert(value as int == crate::verification::addr_to_usize(self));
            assert(value as int + rhs as int <= usize::MAX as int);
            assert(usize::checked_add(value, rhs) is Some);
        }
        let sum = usize::checked_add(value, rhs).expect("overflow in `MemoryAddr::add`");
        let converted = Self::from(sum);
        #[cfg(verus_only)]
        proof! {
            assert(converted == crate::verification::usize_to_addr::<Self>(sum));
            assert(crate::verification::addr_to_usize(converted) == sum as int);
        }
        converted
    }

    /// Adds a given **unsigned** offset to the address to get a new address.
    /// 
    /// Unlike `add`, this method always wraps around on overflow.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    fn wrapping_add(self, rhs: usize) -> Self {
        Self::from(usize::wrapping_add(self.into(), rhs))
    }

    /// Adds a given **unsigned** offset to the address to get a new address.
    /// 
    /// Unlike `add`, this method returns a tuple of the new address and a boolean indicating
    /// whether the addition has overflowed.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    fn overflowing_add(self, rhs: usize) -> (Self, bool) {
        let value: usize = self.into();
        if let Some(result) = value.checked_add(rhs) {
            (Self::from(result), false)
        } else {
            (Self::from(value.wrapping_add(rhs)), true)
        }
    }

    /// Adds a given **unsigned** offset to the address to get a new address.
    /// 
    /// Unlike `add`, this method returns `None` on overflow.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
            ensures
                #[verifier::proof_note("addr_arithmetic_matches_numeric_view")]
                crate::verification::checked_add_matches(self, rhs, ret),
        )
    )]
    fn checked_add(self, rhs: usize) -> Option<Self> {
        let value: usize = self.into();
        #[cfg(verus_only)]
        proof! {
            assert(value as int == crate::verification::addr_to_usize(self));
        }
        if let Some(sum) = usize::checked_add(value, rhs) {
            let converted = Self::from(sum);
            #[cfg(verus_only)]
            proof! {
                assert(converted == crate::verification::usize_to_addr::<Self>(sum));
                assert(crate::verification::addr_to_usize(converted) == sum as int);
            }
            Some(converted)
        } else {
            None
        }
    }

    /// Subtracts a given **unsigned** offset from the address to get a new address.
    /// 
    /// This method is similar to `offset(-rhs)`, but it takes an unsigned offset. 
    /// 
    /// # Panics
    /// 
    /// Panics if the result overflows.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
                crate::verification::addr_to_usize(self) >= rhs as int,
            ensures
                crate::verification::addr_to_usize(ret)
                    == crate::verification::addr_to_usize(self) - rhs as int,
        )
    )]
    fn sub(self, rhs: usize) -> Self {
        let value: usize = self.into();
        #[cfg(verus_only)]
        proof! {
            assert(value as int == crate::verification::addr_to_usize(self));
            assert(value as int >= rhs as int);
            assert(usize::checked_sub(value, rhs) is Some);
        }
        let difference = usize::checked_sub(value, rhs).expect("overflow in `MemoryAddr::sub`");
        let converted = Self::from(difference);
        #[cfg(verus_only)]
        proof! {
            assert(converted == crate::verification::usize_to_addr::<Self>(difference));
            assert(crate::verification::addr_to_usize(converted) == difference as int);
        }
        converted
    }

    /// Subtracts a given **unsigned** offset from the address to get a new address.
    /// 
    /// Unlike `sub`, this method always wraps around on overflowed.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    fn wrapping_sub(self, rhs: usize) -> Self {
        Self::from(usize::wrapping_sub(self.into(), rhs))
    }

    /// Subtracts a given **unsigned** offset from the address to get a new address.
    /// 
    /// Unlike `sub`, this method returns a tuple of the new address and a boolean indicating
    /// whether the subtraction has overflowed.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    fn overflowing_sub(self, rhs: usize) -> (Self, bool) {
        let value: usize = self.into();
        if let Some(result) = value.checked_sub(rhs) {
            (Self::from(result), false)
        } else {
            (Self::from(value.wrapping_sub(rhs)), true)
        }
    }

    /// Subtracts a given **unsigned** offset from the address to get a new address.
    /// 
    /// Unlike `sub`, this method returns `None` on overflow.
    #[inline]
    #[must_use = "this returns a new address, without modifying the original"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
            ensures
                #[verifier::proof_note("addr_arithmetic_matches_numeric_view")]
                crate::verification::checked_sub_matches(self, rhs, ret),
        )
    )]
    fn checked_sub(self, rhs: usize) -> Option<Self> {
        let value: usize = self.into();
        #[cfg(verus_only)]
        proof! {
            assert(value as int == crate::verification::addr_to_usize(self));
        }
        if let Some(difference) = usize::checked_sub(value, rhs) {
            let converted = Self::from(difference);
            #[cfg(verus_only)]
            proof! {
                assert(converted == crate::verification::usize_to_addr::<Self>(difference));
                assert(crate::verification::addr_to_usize(converted) == difference as int);
            }
            Some(converted)
        } else {
            None
        }
    }

    /// Subtracts another address from the address to get the offset between them.
    /// 
    /// # Panics
    /// 
    /// Panics if the result overflows.
    #[inline]
    #[must_use = "this function has no side effects, so it can be removed if the return value is not used"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
                crate::verification::addr_to_usize(self) >= crate::verification::addr_to_usize(rhs),
            ensures
                #[verifier::proof_note("addr_arithmetic_matches_numeric_view")]
                crate::verification::sub_addr_matches(self, rhs, ret),
        )
    )]
    fn sub_addr(self, rhs: Self) -> usize {
        let left: usize = self.into();
        let right: usize = rhs.into();
        #[cfg(verus_only)]
        proof! {
            assert(left as int == crate::verification::addr_to_usize(self));
            assert(right as int == crate::verification::addr_to_usize(rhs));
            assert(left >= right);
            assert(usize::checked_sub(left, right) is Some);
        }
        usize::checked_sub(left, right).expect("overflow in `MemoryAddr::sub_addr`")
    }

    /// Subtracts another address from the address to get the offset between them.
    /// 
    /// Unlike `sub_addr`, this method always wraps around on overflow.
    #[inline]
    #[must_use = "this function has no side effects, so it can be removed if the return value is not used"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
            ensures
                #[verifier::proof_note("addr_arithmetic_matches_numeric_view")]
                crate::verification::wrapping_sub_addr_matches(self, rhs, ret),
        )
    )]
    fn wrapping_sub_addr(self, rhs: Self) -> usize {
        let left: usize = self.into();
        let right: usize = rhs.into();
        #[cfg(verus_only)]
        proof! {
            assert(left as int == crate::verification::addr_to_usize(self));
            assert(right as int == crate::verification::addr_to_usize(rhs));
        }
        usize::wrapping_sub(left, right)
    }

    /// Subtracts another address from the address to get the offset between them.
    /// 
    /// Unlike `sub_addr`, this method returns a tuple of the offset and a boolean indicating
    /// whether the subtraction has overflowed.
    #[inline]
    #[must_use = "this function has no side effects, so it can be removed if the return value is not used"]
    fn overflowing_sub_addr(self, rhs: Self) -> (usize, bool) {
        let left: usize = self.into();
        let right: usize = rhs.into();
        if let Some(result) = left.checked_sub(right) {
            (result, false)
        } else {
            (left.wrapping_sub(right), true)
        }
    }

    /// Subtracts another address from the address to get the offset between them.
    /// 
    /// Unlike `sub_addr`, this method returns `None` on overflow.
    #[inline]
    #[must_use = "this function has no side effects, so it can be removed if the return value is not used"]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_laws::<Self>(),
            ensures
                #[verifier::proof_note("addr_arithmetic_matches_numeric_view")]
                crate::verification::checked_sub_addr_matches(self, rhs, ret),
        )
    )]
    fn checked_sub_addr(self, rhs: Self) -> Option<usize> {
        let left: usize = self.into();
        let right: usize = rhs.into();
        #[cfg(verus_only)]
        proof! {
            assert(left as int == crate::verification::addr_to_usize(self));
            assert(right as int == crate::verification::addr_to_usize(rhs));
        }
        usize::checked_sub(left, right)
    }
}

/// Implement the `MemoryAddr` trait for any type that is `Copy`, `From<usize>`,
/// `Into<usize>`, and `Ord`.
impl<T> MemoryAddr for T where T: Copy + From<usize> + Into<usize> + Ord {}

/// Creates a new address type by wrapping an `usize`.
///
/// For each `$vis type $name;`, this macro generates the following items:
/// - Definition of the new address type `$name`, which contains a single
///   private unnamed field of type `usize`.
/// - Default implementations (i.e. derived implementations) for the following
///   traits:
///   - `Copy`, `Clone`,
///   - `Default`,
///   - `Ord`, `PartialOrd`, `Eq`, and `PartialEq`.
/// - Implementations for the following traits:
///   - `From<usize>`, `Into<usize>` (by implementing `From<$name> for usize`),
///   - `Add<usize>`, `AddAssign<usize>`, `Sub<usize>`, `SubAssign<usize>`, and
///   - `Sub<$name>`.
/// - Two `const` methods to convert between the address type and `usize`:
///   - `from_usize`, which converts an `usize` to the address type, and
///   - `as_usize`, which converts the address type to an `usize`.
///
/// # Example
///
/// ```
/// use ax_memory_addr::{MemoryAddr, def_usize_addr};
///
/// def_usize_addr! {
///     /// A example address type.
///     #[derive(Debug)]
///     pub type ExampleAddr;
/// }
///
/// # fn main() {
/// const EXAMPLE: ExampleAddr = ExampleAddr::from_usize(0x1234);
/// const EXAMPLE_USIZE: usize = EXAMPLE.as_usize();
/// assert_eq!(EXAMPLE_USIZE, 0x1234);
/// assert_eq!(
///     EXAMPLE.align_down(0x10usize),
///     ExampleAddr::from_usize(0x1230)
/// );
/// assert_eq!(EXAMPLE.align_up_4k(), ExampleAddr::from_usize(0x2000));
/// # }
/// ```
#[macro_export]
macro_rules! def_usize_addr {
    (
        $(#[$meta:meta])*
        $vis:vis type $name:ident;

        $($tt:tt)*
    ) => {
        #[repr(transparent)]
        #[derive(Copy, Clone, Default, Ord, PartialOrd, Eq, PartialEq)]
        $(#[$meta])*
        #[cfg_attr(all(feature = "verus", verus_only), verus_verify)]
        pub struct $name(pub usize);

        #[cfg_attr(all(feature = "verus", verus_only), verus_verify)]
        impl $name {
            #[doc = concat!("Converts an `usize` to an [`", stringify!($name), "`].")]
            #[inline]
            #[cfg_attr(
                feature = "verus",
                verus_spec(ret => ensures
                    #[verifier::proof_note("addr_wrapper_conversion_matches_view")]
                    match ret {
                        result => result
                            == <$name as vstd::std_specs::convert::FromSpec<usize>>::from_spec(addr),
                    }
                )
            )]
            pub const fn from_usize(addr: usize) -> Self {
                Self(addr)
            }

            #[doc = concat!("Converts an [`", stringify!($name), "`] to an `usize`.")]
            #[inline]
            #[cfg_attr(
                feature = "verus",
                verus_spec(ret => ensures
                    #[verifier::proof_note("addr_wrapper_conversion_matches_view")]
                    match ret {
                        result => result
                            == <usize as vstd::std_specs::convert::FromSpec<$name>>::from_spec(self),
                    }
                )
            )]
            pub const fn as_usize(self) -> usize {
                self.0
            }
        }

        #[cfg_attr(all(feature = "verus", verus_only), verus_verify)]
        impl From<usize> for $name {
            #[inline]
            #[cfg_attr(
                feature = "verus",
                verus_spec(ret => ensures
                    #[verifier::proof_note("addr_wrapper_conversion_matches_view")]
                    match ret {
                        result => result
                            == <$name as vstd::std_specs::convert::FromSpec<usize>>::from_spec(addr),
                    }
                )
            )]
            fn from(addr: usize) -> Self {
                Self(addr)
            }
        }

        #[cfg_attr(all(feature = "verus", verus_only), verus_verify)]
        impl From<$name> for usize {
            #[inline]
            #[cfg_attr(
                feature = "verus",
                verus_spec(ret => ensures
                    #[verifier::proof_note("addr_wrapper_conversion_matches_view")]
                    match ret {
                        result => result
                            == <usize as vstd::std_specs::convert::FromSpec<$name>>::from_spec(addr),
                    }
                )
            )]
            fn from(addr: $name) -> usize {
                addr.0
            }
        }

        impl core::ops::Add<usize> for $name {
            type Output = Self;
            #[inline]
            fn add(self, rhs: usize) -> Self {
                Self(self.0 + rhs)
            }
        }

        impl core::ops::AddAssign<usize> for $name {
            #[inline]
            fn add_assign(&mut self, rhs: usize) {
                self.0 += rhs;
            }
        }

        impl core::ops::Sub<usize> for $name {
            type Output = Self;
            #[inline]
            fn sub(self, rhs: usize) -> Self {
                Self(self.0 - rhs)
            }
        }

        impl core::ops::SubAssign<usize> for $name {
            #[inline]
            fn sub_assign(&mut self, rhs: usize) {
                self.0 -= rhs;
            }
        }

        impl core::ops::Sub<$name> for $name {
            type Output = usize;
            #[inline]
            fn sub(self, rhs: $name) -> usize {
                self.0 - rhs.0
            }
        }

        $crate::def_usize_addr!($($tt)*);
    };
    () => {};
}

/// Creates implementations for the [`Debug`](core::fmt::Debug),
/// [`LowerHex`](core::fmt::LowerHex), and [`UpperHex`](core::fmt::UpperHex)
/// traits for the given address types defined by the [`def_usize_addr`].
///
/// For each `$name = $format;`, this macro generates the following items:
/// - An implementation of [`core::fmt::Debug`] for the address type `$name`,
///   which formats the address with `format_args!($format,
///   format_args!("{:#x}", self.0))`,
/// - An implementation of [`core::fmt::LowerHex`] for the address type `$name`,
///   which formats the address in the same way as [`core::fmt::Debug`],
/// - An implementation of [`core::fmt::UpperHex`] for the address type `$name`,
///   which formats the address with `format_args!($format,
///   format_args!("{:#X}", self.0))`.
///
/// # Example
///
/// ```
/// use ax_memory_addr::{PhysAddr, VirtAddr, def_usize_addr, def_usize_addr_formatter};
///
/// def_usize_addr! {
///     /// An example address type.
///     pub type ExampleAddr;
/// }
///
/// def_usize_addr_formatter! {
///     ExampleAddr = "EA:{}";
/// }
///
/// # fn main() {
/// assert_eq!(format!("{:?}", PhysAddr::from(0x1abc)), "PA:0x1abc");
/// assert_eq!(format!("{:x}", VirtAddr::from(0x1abc)), "VA:0x1abc");
/// assert_eq!(format!("{:X}", ExampleAddr::from(0x1abc)), "EA:0x1ABC");
/// # }
/// ```
#[macro_export]
macro_rules! def_usize_addr_formatter {
    (
        $name:ident = $format:literal;

        $($tt:tt)*
    ) => {
        impl core::fmt::Debug for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
                f.write_fmt(format_args!($format, format_args!("{:#x}", self.0)))
            }
        }

        impl core::fmt::LowerHex for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
                f.write_fmt(format_args!($format, format_args!("{:#x}", self.0)))
            }
        }

        impl core::fmt::UpperHex for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
                f.write_fmt(format_args!($format, format_args!("{:#X}", self.0)))
            }
        }

        $crate::def_usize_addr_formatter!($($tt)*);
    };
    () => {};
}

def_usize_addr! {
    /// A physical memory address.
    pub type PhysAddr;

    /// A virtual memory address.
    pub type VirtAddr;
}

def_usize_addr_formatter! {
    PhysAddr = "PA:{}";
    VirtAddr = "VA:{}";
}

impl VirtAddr {
    /// Creates a new virtual address from a raw pointer.
    #[inline]
    pub fn from_ptr_of<T>(ptr: *const T) -> Self {
        Self(ptr as usize)
    }

    /// Creates a new virtual address from a mutable raw pointer.
    #[inline]
    pub fn from_mut_ptr_of<T>(ptr: *mut T) -> Self {
        Self(ptr as usize)
    }

    /// Converts the virtual address to a raw pointer.
    #[inline]
    pub const fn as_ptr(self) -> *const u8 {
        self.0 as *const u8
    }

    /// Converts the virtual address to a raw pointer of a specific type.
    #[inline]
    pub const fn as_ptr_of<T>(self) -> *const T {
        self.0 as *const T
    }

    /// Converts the virtual address to a mutable raw pointer.
    #[inline]
    pub const fn as_mut_ptr(self) -> *mut u8 {
        self.0 as *mut u8
    }

    /// Converts the virtual address to a mutable raw pointer of a specific
    /// type.
    #[inline]
    pub const fn as_mut_ptr_of<T>(self) -> *mut T {
        self.0 as *mut T
    }
}

/// Alias for [`PhysAddr::from_usize`].
#[macro_export]
macro_rules! pa {
    ($addr:expr) => {
        $crate::PhysAddr::from_usize($addr)
    };
}

/// Alias for [`VirtAddr::from_usize`].
#[macro_export]
macro_rules! va {
    ($addr:expr) => {
        $crate::VirtAddr::from_usize($addr)
    };
}

#[cfg(test)]
mod test {

    use super::*;

    def_usize_addr! {
        /// An example address type.
        pub type ExampleAddr;
        /// Another example address type.
        pub type AnotherAddr;
    }

    def_usize_addr_formatter! {
        ExampleAddr = "EA:{}";
        AnotherAddr = "AA:{}";
    }

    #[test]
    pub fn test_alignment() {
        let alignment = 0x1000usize;
        let base = alignment * 2;
        let offset = 0x123usize;
        let addr = ExampleAddr::from_usize(base + offset);

        assert_eq!(addr.align_down(alignment), ExampleAddr::from_usize(base));
        assert_eq!(
            addr.align_up(alignment),
            ExampleAddr::from_usize(base + alignment)
        );
        assert_eq!(addr.align_offset(alignment), offset);
        assert!(!addr.is_aligned(alignment));
        assert!(ExampleAddr::from_usize(base).is_aligned(alignment));
        assert_eq!(
            ExampleAddr::from_usize(base).align_up(alignment),
            ExampleAddr::from_usize(base)
        );
    }

    #[test]
    pub fn test_addr_wrapping_arithmetic() {
        let base = usize::MAX - 0x100usize;
        let offset = 0x200usize;
        let with_offset = base.wrapping_add(offset);

        let addr = ExampleAddr::from_usize(base);
        let offset_addr = ExampleAddr::from_usize(with_offset);

        assert_eq!(addr.wrapping_offset(offset as isize), offset_addr);
        assert_eq!(offset_addr.wrapping_offset(-(offset as isize)), addr);
        assert_eq!(addr.wrapping_add(offset), offset_addr);
        assert_eq!(offset_addr.wrapping_sub(offset), addr);
        assert_eq!(offset_addr.wrapping_sub_addr(addr), offset);
    }

    #[test]
    pub fn test_addr_checked_arithmetic() {
        let low_addr = ExampleAddr::from_usize(0x100usize);
        let high_addr = ExampleAddr::from_usize(usize::MAX - 0x100usize);
        let small_offset = 0x50usize;
        let large_offset = 0x200usize;

        assert_eq!(
            low_addr.checked_sub(small_offset),
            Some(low_addr.wrapping_sub(small_offset))
        );
        assert_eq!(low_addr.checked_sub(large_offset), None);
        assert_eq!(
            high_addr.checked_add(small_offset),
            Some(high_addr.wrapping_add(small_offset))
        );
        assert_eq!(high_addr.checked_add(large_offset), None);

        assert_eq!(
            high_addr.checked_sub_addr(low_addr),
            Some(usize::MAX - 0x200usize)
        );
        assert_eq!(low_addr.checked_sub_addr(high_addr), None);
    }

    #[test]
    pub fn test_addr_overflowing_arithmetic() {
        let low_addr = ExampleAddr::from_usize(0x100usize);
        let high_addr = ExampleAddr::from_usize(usize::MAX - 0x100usize);
        let small_offset = 0x50usize;
        let large_offset = 0x200usize;

        assert_eq!(
            low_addr.overflowing_sub(small_offset),
            (low_addr.wrapping_sub(small_offset), false)
        );
        assert_eq!(
            low_addr.overflowing_sub(large_offset),
            (low_addr.wrapping_sub(large_offset), true)
        );
        assert_eq!(
            high_addr.overflowing_add(small_offset),
            (high_addr.wrapping_add(small_offset), false)
        );
        assert_eq!(
            high_addr.overflowing_add(large_offset),
            (high_addr.wrapping_add(large_offset), true)
        );
        assert_eq!(
            high_addr.overflowing_sub_addr(low_addr),
            (high_addr.wrapping_sub_addr(low_addr), false)
        );
        assert_eq!(
            low_addr.overflowing_sub_addr(high_addr),
            (low_addr.wrapping_sub_addr(high_addr), true)
        );
    }

    #[test]
    #[should_panic]
    pub fn test_addr_offset_overflow() {
        let addr = ExampleAddr::from_usize(usize::MAX);
        let _ = addr.offset(1);
    }

    #[test]
    #[should_panic]
    pub fn test_addr_offset_from_overflow() {
        let addr = ExampleAddr::from_usize(usize::MAX);
        let _ = addr.offset_from(ExampleAddr::from_usize(0));
    }

    #[test]
    #[should_panic]
    pub fn test_addr_offset_from_underflow() {
        let addr = ExampleAddr::from_usize(0);
        let _ = addr.offset_from(ExampleAddr::from_usize(usize::MAX));
    }

    #[test]
    #[should_panic]
    pub fn test_addr_add_overflow() {
        let addr = ExampleAddr::from_usize(usize::MAX);
        let _ = addr.add(1);
    }

    #[test]
    #[should_panic]
    pub fn test_addr_sub_underflow() {
        let addr = ExampleAddr::from_usize(0);
        let _ = addr.sub(1);
    }

    #[test]
    #[should_panic]
    pub fn test_addr_sub_addr_overflow() {
        let addr = ExampleAddr::from_usize(0);
        let _ = addr.sub_addr(ExampleAddr::from_usize(1));
    }
}
