//! Generic devicetree `iommus` routing resolution for platform devices.
//!
//! This module only parses and validates devicetree properties. It contains no
//! IOMMU hardware knowledge and never downgrades a malformed or failed route to
//! direct DMA.

use alloc::string::{String, ToString};
use core::fmt;

use fdt_edit::{NodeType, Phandle};
#[cfg(feature = "rknpu")]
use rdrive::probe::fdt::FdtInfo;

/// Validated `iommus` routing decision for a single zero-cell consumer node.
#[derive(Clone, Copy)]
pub(crate) enum IommuRoute<'a> {
    /// The consumer declares no `iommus` property. Bypass/direct DMA is only
    /// permissible if the consumer allows it and confirms hardware paging is
    /// disabled.
    Absent,
    /// The consumer references a valid zero-cell provider whose `status` is
    /// `"disabled"`.
    Disabled {
        provider: NodeType<'a>,
        phandle: u32,
    },
    /// The consumer references a single enabled zero-cell provider.
    EnabledZeroCell {
        provider: NodeType<'a>,
        phandle: u32,
    },
}

/// Reason an `iommus` route cannot be accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IommuRouteError {
    /// The consumer node itself has `status = "disabled"`.
    ConsumerDisabled,
    /// A `status` property is not a valid NUL-terminated UTF-8 string.
    NonStringStatus { path: String },
    /// A `status` property holds a value outside `okay`/`ok`/`disabled`.
    InvalidStatus { path: String, value: String },
    /// `iommus` is empty or its byte length is not a multiple of 4.
    InvalidPropertyLength(usize),
    /// The phandle cell does not resolve to any node in the devicetree.
    UnknownPhandle(u32),
    /// The referenced provider lacks `#iommu-cells`.
    MissingIommuCells { phandle: u32, path: String },
    /// The referenced provider's `#iommu-cells` is not a single `u32` cell.
    InvalidIommuCellsLength {
        phandle: u32,
        path: String,
        len: usize,
    },
    /// The referenced provider requires a non-zero cell count unsupported by
    /// this single zero-cell entry point.
    UnsupportedIommuCells {
        phandle: u32,
        path: String,
        cells: u32,
    },
    /// `iommus` carries extra cells beyond the single zero-cell provider.
    ExtraSpecifiers { phandle: u32, extra_cells: usize },
}

impl fmt::Display for IommuRouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConsumerDisabled => write!(f, "consumer node is disabled"),
            Self::NonStringStatus { path } => {
                write!(f, "node `{path}` has non-string status property")
            }
            Self::InvalidStatus { path, value } => {
                write!(f, "node `{path}` has invalid status `{value}`")
            }
            Self::InvalidPropertyLength(len) => {
                write!(f, "invalid iommus property length {len}")
            }
            Self::UnknownPhandle(phandle) => {
                write!(f, "iommus references unknown phandle {phandle:#x}")
            }
            Self::MissingIommuCells { phandle, path } => {
                write!(
                    f,
                    "iommu provider `{path}` ({phandle:#x}) is missing #iommu-cells"
                )
            }
            Self::InvalidIommuCellsLength { phandle, path, len } => {
                write!(
                    f,
                    "iommu provider `{path}` ({phandle:#x}) has invalid #iommu-cells length {len}"
                )
            }
            Self::UnsupportedIommuCells {
                phandle,
                path,
                cells,
            } => {
                write!(
                    f,
                    "iommu provider `{path}` ({phandle:#x}) has unsupported #iommu-cells = {cells}"
                )
            }
            Self::ExtraSpecifiers {
                phandle,
                extra_cells,
            } => {
                write!(
                    f,
                    "iommus for zero-cell provider {phandle:#x} has {extra_cells} unexpected \
                     trailing cell(s)"
                )
            }
        }
    }
}

/// Resolves the `iommus` property of `info.node` assuming at most one
/// zero-cell provider (`#iommu-cells = 0`).
#[cfg(feature = "rknpu")]
pub(crate) fn resolve_single_zero_cell<'a>(
    info: &FdtInfo<'a>,
) -> Result<IommuRoute<'a>, IommuRouteError> {
    resolve_single_zero_cell_with(info.node, |phandle| info.get_by_phandle(phandle))
}

/// Resolves `iommus` using an injected phandle lookup function.
pub(crate) fn resolve_single_zero_cell_with<'a, F>(
    consumer: NodeType<'a>,
    lookup: F,
) -> Result<IommuRoute<'a>, IommuRouteError>
where
    F: Fn(Phandle) -> Option<NodeType<'a>>,
{
    if !node_enabled(consumer).map_err(|err| match err {
        StatusParseError::NonString => IommuRouteError::NonStringStatus {
            path: consumer.path(),
        },
        StatusParseError::Invalid(value) => IommuRouteError::InvalidStatus {
            path: consumer.path(),
            value,
        },
    })? {
        return Err(IommuRouteError::ConsumerDisabled);
    }

    let Some(property) = consumer.as_node().get_property("iommus") else {
        return Ok(IommuRoute::Absent);
    };
    let data = &property.data;
    if data.is_empty() || !data.len().is_multiple_of(4) {
        return Err(IommuRouteError::InvalidPropertyLength(data.len()));
    }
    let phandle = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if matches!(phandle, 0 | u32::MAX) {
        return Err(IommuRouteError::UnknownPhandle(phandle));
    }
    let provider =
        lookup(Phandle::from(phandle)).ok_or(IommuRouteError::UnknownPhandle(phandle))?;
    let provider_path = provider.path();
    validate_zero_iommu_cells(provider, phandle, &provider_path)?;
    if data.len() > 4 {
        return Err(IommuRouteError::ExtraSpecifiers {
            phandle,
            extra_cells: (data.len() - 4) / 4,
        });
    }
    let enabled = node_enabled(provider).map_err(|err| match err {
        StatusParseError::NonString => IommuRouteError::NonStringStatus {
            path: provider_path.clone(),
        },
        StatusParseError::Invalid(value) => IommuRouteError::InvalidStatus {
            path: provider_path.clone(),
            value,
        },
    })?;
    if enabled {
        Ok(IommuRoute::EnabledZeroCell { provider, phandle })
    } else {
        Ok(IommuRoute::Disabled { provider, phandle })
    }
}

enum StatusParseError {
    NonString,
    Invalid(String),
}

fn node_enabled(node: NodeType<'_>) -> Result<bool, StatusParseError> {
    let Some(property) = node.as_node().get_property("status") else {
        return Ok(true);
    };
    let Some(status) = property.as_str() else {
        return Err(StatusParseError::NonString);
    };
    match status {
        "okay" | "ok" => Ok(true),
        "disabled" => Ok(false),
        other => Err(StatusParseError::Invalid(other.to_string())),
    }
}

fn validate_zero_iommu_cells(
    provider: NodeType<'_>,
    phandle: u32,
    path: &str,
) -> Result<(), IommuRouteError> {
    let Some(prop) = provider.as_node().get_property("#iommu-cells") else {
        return Err(IommuRouteError::MissingIommuCells {
            phandle,
            path: path.to_string(),
        });
    };
    if prop.data.len() != 4 {
        return Err(IommuRouteError::InvalidIommuCellsLength {
            phandle,
            path: path.to_string(),
            len: prop.data.len(),
        });
    }
    let cells = u32::from_be_bytes([prop.data[0], prop.data[1], prop.data[2], prop.data[3]]);
    if cells != 0 {
        return Err(IommuRouteError::UnsupportedIommuCells {
            phandle,
            path: path.to_string(),
            cells,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use fdt_edit::{Fdt, Node, Property};

    use super::*;

    fn u32_prop(name: &str, values: &[u32]) -> Property {
        let mut data = Vec::with_capacity(values.len() * 4);
        for v in values {
            data.extend_from_slice(&v.to_be_bytes());
        }
        Property::new(name, data)
    }

    fn str_prop(name: &str, value: &str) -> Property {
        let mut data = Vec::from(value.as_bytes());
        data.push(0);
        Property::new(name, data)
    }

    fn resolve<'a>(fdt: &'a Fdt, consumer_name: &str) -> Result<IommuRoute<'a>, IommuRouteError> {
        let consumer = fdt
            .all_nodes()
            .find(|node| node.name() == consumer_name)
            .expect("consumer node exists");
        resolve_single_zero_cell_with(consumer, |phandle| fdt.get_by_phandle(phandle))
    }

    fn build_tree(
        consumer_status: Option<&str>,
        iommus: Option<Property>,
        provider_status: Option<Property>,
        provider_cells: Option<Property>,
    ) -> Fdt {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let mut prov_node = Node::new("iommu@fdab9000");
        prov_node.set_property(u32_prop("phandle", &[0xb0]));
        if let Some(cells) = provider_cells {
            prov_node.set_property(cells);
        }
        if let Some(status) = provider_status {
            prov_node.set_property(status);
        }

        fdt.add_node(root, prov_node);
        let dev = fdt.add_node(root, Node::new("npu@fdab0000"));
        let dev_node = fdt.node_mut(dev).unwrap();
        if let Some(status) = consumer_status {
            dev_node.set_property(str_prop("status", status));
        }
        if let Some(iommus) = iommus {
            dev_node.set_property(iommus);
        }
        fdt
    }

    #[test]
    fn absent_iommus_returns_absent() {
        let fdt = build_tree(
            Some("okay"),
            None,
            None,
            Some(u32_prop("#iommu-cells", &[0])),
        );
        assert!(matches!(
            resolve(&fdt, "npu@fdab0000"),
            Ok(IommuRoute::Absent)
        ));
    }

    #[test]
    fn valid_disabled_provider_returns_disabled() {
        let fdt = build_tree(
            Some("okay"),
            Some(u32_prop("iommus", &[0xb0])),
            Some(str_prop("status", "disabled")),
            Some(u32_prop("#iommu-cells", &[0])),
        );
        assert!(matches!(
            resolve(&fdt, "npu@fdab0000"),
            Ok(IommuRoute::Disabled { phandle: 0xb0, provider }) if provider.path() == "/iommu@fdab9000"
        ));
    }

    #[test]
    fn enabled_provider_accepts_absent_okay_and_ok_status() {
        for status in [
            None,
            Some(str_prop("status", "okay")),
            Some(str_prop("status", "ok")),
        ] {
            let fdt = build_tree(
                None,
                Some(u32_prop("iommus", &[0xb0])),
                status,
                Some(u32_prop("#iommu-cells", &[0])),
            );
            assert!(matches!(
                resolve(&fdt, "npu@fdab0000"),
                Ok(IommuRoute::EnabledZeroCell { phandle: 0xb0, provider }) if provider.path() == "/iommu@fdab9000"
            ));
        }
    }

    #[test]
    fn disabled_consumer_is_rejected() {
        let fdt = build_tree(
            Some("disabled"),
            Some(u32_prop("iommus", &[0xb0])),
            Some(str_prop("status", "okay")),
            Some(u32_prop("#iommu-cells", &[0])),
        );
        assert!(matches!(
            resolve(&fdt, "npu@fdab0000"),
            Err(IommuRouteError::ConsumerDisabled)
        ));
    }

    #[test]
    fn invalid_provider_status_bad_phandle_and_cells_are_rejected() {
        let bad_status = build_tree(
            Some("okay"),
            Some(u32_prop("iommus", &[0xb0])),
            Some(str_prop("status", "fail")),
            Some(u32_prop("#iommu-cells", &[0])),
        );
        assert!(matches!(
            resolve(&bad_status, "npu@fdab0000"),
            Err(IommuRouteError::InvalidStatus { .. })
        ));

        let bad_non_str = build_tree(
            Some("okay"),
            Some(u32_prop("iommus", &[0xb0])),
            Some(Property::new("status", alloc::vec![0xff, 0xfe])),
            Some(u32_prop("#iommu-cells", &[0])),
        );
        assert!(matches!(
            resolve(&bad_non_str, "npu@fdab0000"),
            Err(IommuRouteError::NonStringStatus { .. })
        ));

        let unknown = build_tree(
            Some("okay"),
            Some(u32_prop("iommus", &[0x99])),
            Some(str_prop("status", "okay")),
            Some(u32_prop("#iommu-cells", &[0])),
        );
        assert!(matches!(
            resolve(&unknown, "npu@fdab0000"),
            Err(IommuRouteError::UnknownPhandle(0x99))
        ));

        let missing_cells = build_tree(
            Some("okay"),
            Some(u32_prop("iommus", &[0xb0])),
            Some(str_prop("status", "okay")),
            None,
        );
        assert!(matches!(
            resolve(&missing_cells, "npu@fdab0000"),
            Err(IommuRouteError::MissingIommuCells { .. })
        ));

        let nonzero_cells = build_tree(
            Some("okay"),
            Some(u32_prop("iommus", &[0xb0, 1])),
            Some(str_prop("status", "okay")),
            Some(u32_prop("#iommu-cells", &[1])),
        );
        assert!(matches!(
            resolve(&nonzero_cells, "npu@fdab0000"),
            Err(IommuRouteError::UnsupportedIommuCells { cells: 1, .. })
        ));

        let extra_specifiers = build_tree(
            Some("okay"),
            Some(u32_prop("iommus", &[0xb0, 0xb0])),
            Some(str_prop("status", "okay")),
            Some(u32_prop("#iommu-cells", &[0])),
        );
        assert!(matches!(
            resolve(&extra_specifiers, "npu@fdab0000"),
            Err(IommuRouteError::ExtraSpecifiers {
                phandle: 0xb0,
                extra_cells: 1,
            })
        ));

        let empty_prop = build_tree(
            Some("okay"),
            Some(Property::new("iommus", Vec::new())),
            Some(str_prop("status", "okay")),
            Some(u32_prop("#iommu-cells", &[0])),
        );
        assert!(matches!(
            resolve(&empty_prop, "npu@fdab0000"),
            Err(IommuRouteError::InvalidPropertyLength(0))
        ));
    }
}
