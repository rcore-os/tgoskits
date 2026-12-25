use core::ops::Range;

use crate::RangeOp;

/// 测试用的 Range 类型
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRange {
    /// Inclusive start of the half-open test interval.
    pub start: u64,
    /// Exclusive end of the half-open test interval.
    pub end: u64,
    /// Category used for merge compatibility.
    pub kind: RangeKind,
    /// Whether an incoming range may overwrite this one during `merge_add`.
    pub overwritable: bool,
}

impl Default for TestRange {
    fn default() -> Self {
        Self {
            start: 0,
            end: 0,
            kind: RangeKind::default(),
            overwritable: true,
        }
    }
}

/// Arbitrary range categories used to exercise same-kind merge behavior.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RangeKind {
    /// First test category and the default value.
    #[default]
    TypeA,
    /// Second test category.
    TypeB,
    /// Third test category.
    TypeC,
}

impl TestRange {
    /// Creates an overwritable test range over `[start, end)` with category
    /// `kind`.
    pub fn new(start: u64, end: u64, kind: RangeKind) -> Self {
        Self {
            start,
            end,
            kind,
            overwritable: true,
        }
    }

    /// Creates a test range over `[start, end)` with an explicit overwrite
    /// policy.
    pub fn new_with_overwritable(
        start: u64,
        end: u64,
        kind: RangeKind,
        overwritable: bool,
    ) -> Self {
        Self {
            start,
            end,
            kind,
            overwritable,
        }
    }
}

impl RangeOp for TestRange {
    type Kind = RangeKind;
    type Type = u64;

    fn range(&self) -> Range<Self::Type> {
        self.start..self.end
    }

    fn kind(&self) -> Self::Kind {
        self.kind.clone()
    }

    fn overwritable(&self, _other: &Self) -> bool {
        self.overwritable
    }

    fn clone_with_range(&self, range: Range<Self::Type>) -> Self {
        Self {
            start: range.start,
            end: range.end,
            kind: self.kind.clone(),
            overwritable: self.overwritable,
        }
    }
}
