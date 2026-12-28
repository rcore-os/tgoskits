use ax_config::ConfigError;
use cargo_metadata::Metadata;

pub(super) fn forward_platform_features(
    features: &[String],
    metadata: &Metadata,
) -> Result<Vec<String>, ConfigError> {
    let ax_std = metadata
        .packages
        .iter()
        .find(|package| package.name == "ax-std");
    let mut forwarded = Vec::with_capacity(features.len());
    for feature in features {
        let (owner, name) = feature.split_once('/').unwrap_or(("", feature.as_str()));
        if matches!(owner, "" | "ax-std" | "ax-runtime") {
            match name {
                // The kernel and platform manifests always select these.
                "alloc" | "backtrace" | "drivers" | "ext4fs" | "fatfs" | "fd" | "fp-simd"
                | "fs" | "hv" | "ipi" | "paging" | "smp" | "std-compat" | "task-ext" | "tls"
                | "wake-ipi" => continue,
                "dns" | "net" => {
                    forwarded.push("net".to_owned());
                    continue;
                }
                "efi" | "lockdep" | "rtc" | "rt-trace" => {
                    forwarded.push(name.to_owned());
                    continue;
                }
                _ => {}
            }
        }
        if matches!(owner, "" | "axvisor")
            && matches!(name, "boot-splash" | "local-terminal" | "host-firmware")
        {
            // Keep the capability on the platform binary so its feature can
            // select the matching axplat-dyn host-display combination.
            forwarded.push(name.to_owned());
            continue;
        }
        if matches!(owner, "" | "ax-std")
            && let Some([driver_feature]) = ax_std
                .and_then(|package| package.features.get(name))
                .map(Vec::as_slice)
            && driver_feature.starts_with("ax-driver/")
        {
            forwarded.push(driver_feature.clone());
            continue;
        }
        match owner {
            "ax-std" | "ax-runtime" => {
                return Err(crate::build::invalid_config_value(
                    "features",
                    feature,
                    "use a public Axvisor capability or an ax-driver feature",
                ));
            }
            "axvm" if matches!(name, "ram-aperture-test" | "rt-trace" | "sstc") => {
                forwarded.push(name.to_owned());
            }
            "" if name.starts_with("log-level-") || name == "ax-std" => {}
            _ => forwarded.push(feature.clone()),
        }
    }
    forwarded.sort();
    forwarded.dedup();
    Ok(forwarded)
}

pub(super) fn is_host_display_feature(feature: &str) -> bool {
    let name = feature.strip_prefix("axvisor/").unwrap_or(feature);
    matches!(name, "boot-splash" | "local-terminal" | "host-firmware")
}

pub(crate) fn reject_unsupported_nested_platform_features(
    features: &[String],
    known_platforms: &[String],
) -> Result<(), ConfigError> {
    if let Some(feature) = features
        .iter()
        .find(|feature| is_removed_dynamic_platform_feature(feature))
    {
        return Err(crate::build::invalid_config_value(
            "features",
            feature,
            "Axvisor has dynamic platform support enabled; remove dynamic platform features",
        ));
    }

    if let Some(feature) = features
        .iter()
        .find(|feature| matches!(feature.as_str(), "vmx" | "svm"))
    {
        return Err(crate::build::invalid_config_value(
            "features",
            feature,
            "x86 virtualization backend is selected from CPU capabilities at runtime",
        ));
    }

    if let Some(feature) = features.iter().find(|feature| {
        nested_platform_feature_name(feature, known_platforms).is_some()
            || known_platforms.iter().any(|platform| platform == *feature)
    }) {
        return Err(crate::build::invalid_config_value(
            "features",
            feature,
            "select platform capabilities on the Axvisor platform package",
        ));
    }
    Ok(())
}

pub(super) fn is_removed_dynamic_platform_feature(feature: &str) -> bool {
    matches!(
        feature,
        "dyn-plat"
            | "plat-dyn"
            | "axplat-dyn"
            | "ax-hal/plat-dyn"
            | "ax-std/plat-dyn"
            | "axvm/plat-dyn"
            | "ax-driver/plat-dyn"
    ) || feature.starts_with("axplat-dyn/")
}

fn nested_platform_feature_name<'a>(
    feature: &'a str,
    known_platforms: &[String],
) -> Option<&'a str> {
    feature
        .strip_prefix("ax-std/")
        .filter(|name| is_platform_control_feature(name, known_platforms))
}

fn is_platform_control_feature(name: &str, known_platforms: &[String]) -> bool {
    name == "plat-dyn" || known_platforms.iter().any(|platform| platform == name)
}
