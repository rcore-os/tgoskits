use std::{fmt, num::NonZeroUsize, str::FromStr};

/// A validated 1-based partition of an already selected, ordered package list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StdTestShard {
    index: NonZeroUsize,
    total: NonZeroUsize,
}

impl StdTestShard {
    pub(super) fn select(self, packages: Vec<String>) -> Vec<String> {
        packages
            .into_iter()
            .enumerate()
            .filter_map(|(position, package)| {
                (position % self.total == self.index.get() - 1).then_some(package)
            })
            .collect()
    }
}

impl FromStr for StdTestShard {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = || "expected shard INDEX/TOTAL with 1 <= INDEX <= TOTAL".to_string();
        let (index, total) = value.split_once('/').ok_or_else(invalid)?;
        let index = index.parse::<NonZeroUsize>().map_err(|_| invalid())?;
        let total = total.parse::<NonZeroUsize>().map_err(|_| invalid())?;
        if index > total {
            return Err(invalid());
        }
        Ok(Self { index, total })
    }
}

impl fmt::Display for StdTestShard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.index, self.total)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn partitions_cover_each_selected_package_once_and_reject_invalid_coordinates() {
        let packages = ["alpha", "beta", "gamma", "delta", "epsilon"].map(str::to_string);
        for total in [1, 2, 3, 8] {
            let mut covered = HashSet::new();
            for index in 1..=total {
                let shard = format!("{index}/{total}").parse::<StdTestShard>().unwrap();
                let selected = shard.select(packages.to_vec());
                assert!(
                    selected
                        .windows(2)
                        .all(|pair| packages.iter().position(|p| p == &pair[0])
                            < packages.iter().position(|p| p == &pair[1]))
                );
                for package in selected {
                    assert!(covered.insert(package), "shards must not overlap");
                }
            }
            assert_eq!(covered, packages.iter().cloned().collect());
        }
        for value in ["", "1", "0/1", "1/0", "3/2", "-1/2", "1/2/3", "1/x"] {
            assert!(value.parse::<StdTestShard>().is_err(), "accepted {value}");
        }
    }
}
