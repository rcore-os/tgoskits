//! Linux input class, parent devices and uevents share evdev's boot inventory.
use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
use core::fmt::Write;

use ax_input::EventType;
use axfs_ng_vfs::{DeviceId, VfsError, VfsResult};

use super::{
    DEVICE_ATTRIBUTES, DeviceAttributesDir, ParentKind, sysfs_directory, sysfs_file, sysfs_link,
    uevent::UeventFile,
};
pub(super) use crate::pseudofs::dev::event::registered_inputs;
use crate::pseudofs::{DirMaker, DirSchema, SimpleDir, SimpleFs, dev::event::InputDeviceInfo};

pub(super) fn class(fs: &Arc<SimpleFs>) -> DirMaker {
    let mut directory = DirSchema::new();
    for index in 0..registered_inputs().len() {
        directory.add(
            format!("event{index}"),
            sysfs_link(fs.clone(), move || Ok(event_target(index))),
        );
    }
    SimpleDir::new_maker(fs.clone(), Arc::new(directory))
}

pub(super) fn event_path(major: u32, minor: u32) -> VfsResult<String> {
    registered_inputs()
        .iter()
        .position(|info| info.dev_id == DeviceId::new(major, minor))
        .map(event_target)
        .ok_or(VfsError::NotFound)
}

fn event_target(index: usize) -> String {
    format!("../../devices/virtual/input/input{index}/event{index}")
}

pub(super) fn devices(fs: &Arc<SimpleFs>) -> DirMaker {
    let mut devices = DirSchema::new();
    for (index, info) in registered_inputs().iter().enumerate() {
        devices.add(format!("input{index}"), input_directory(fs, index, info));
    }
    SimpleDir::new_maker(fs.clone(), Arc::new(devices))
}

fn input_directory(fs: &Arc<SimpleFs>, index: usize, info: &'static InputDeviceInfo) -> DirMaker {
    let mut directory = DirSchema::new();
    directory.add(
        "name",
        sysfs_file(fs.clone(), move || {
            Ok(format!("{}\n", info.name.to_string_lossy()))
        }),
    );
    directory.add(
        "subsystem",
        sysfs_link(fs.clone(), || Ok("../../../../class/input")),
    );
    directory.add("id", identity(fs, info));
    directory.add("capabilities", capabilities(fs, info));
    directory.add(
        "properties",
        sysfs_file(fs.clone(), move || {
            Ok(format!("{}\n", bitmap(&info.properties)))
        }),
    );
    directory.add(
        "uevent",
        UeventFile::new_node(
            fs.clone(),
            format!("/devices/virtual/input/input{index}"),
            "input",
            properties(info),
        ),
    );
    let name = format!("event{index}");
    directory.add(
        &name,
        sysfs_directory(
            fs,
            DeviceAttributesDir {
                fs: fs.clone(),
                subsystem: "input",
                name: name.clone(),
                dev: (info.dev_id.major(), info.dev_id.minor()),
                devname: format!("input/{name}"),
                parent_kind: ParentKind::Input(index),
            },
            DEVICE_ATTRIBUTES,
        ),
    );
    SimpleDir::new_maker(fs.clone(), Arc::new(directory))
}

fn identity(fs: &Arc<SimpleFs>, info: &InputDeviceInfo) -> DirMaker {
    let id = info.product;
    let mut directory = DirSchema::new();
    for (name, value) in [
        ("bustype", id.bus_type),
        ("vendor", id.vendor),
        ("product", id.product),
        ("version", id.version),
    ] {
        directory.add(
            name,
            sysfs_file(fs.clone(), move || Ok(format!("{value:04x}\n"))),
        );
    }
    SimpleDir::new_maker(fs.clone(), Arc::new(directory))
}

const CODES: &[(&str, EventType)] = &[
    ("key", EventType::Key),
    ("rel", EventType::Relative),
    ("abs", EventType::Absolute),
    ("msc", EventType::Misc),
    ("led", EventType::Led),
    ("snd", EventType::Sound),
    ("ff", EventType::ForceFeedback),
    ("sw", EventType::Switch),
];

fn capabilities(fs: &Arc<SimpleFs>, info: &'static InputDeviceInfo) -> DirMaker {
    let mut directory = DirSchema::new();
    directory.add(
        "ev",
        sysfs_file(fs.clone(), move || Ok(format!("{:x}\n", info.events))),
    );
    for &(name, ty) in CODES {
        directory.add(
            name,
            sysfs_file(fs.clone(), move || {
                Ok(format!("{}\n", bitmap(info.codes(ty).unwrap_or_default())))
            }),
        );
    }
    SimpleDir::new_maker(fs.clone(), Arc::new(directory))
}

fn properties(info: &InputDeviceInfo) -> Vec<String> {
    let id = info.product;
    let mut body = vec![
        format!(
            "PRODUCT={:x}/{:x}/{:x}/{:x}",
            id.bus_type, id.vendor, id.product, id.version
        ),
        format!("NAME=\"{}\"", info.name.to_string_lossy()),
        format!("PROP={}", bitmap(&info.properties)),
        format!("EV={:x}", info.events),
    ];
    for &(name, ty) in CODES {
        if let Some(bits) = info.codes(ty) {
            body.push(format!("{}={}", name.to_ascii_uppercase(), bitmap(bits)));
        }
    }
    add_tags(&mut body, info);
    body
}

// Consumers without udev still need the same classification on the event node.
pub(super) fn add_tags(body: &mut Vec<String>, info: &InputDeviceInfo) {
    body.push("ID_INPUT=1".into());
    if info.is_keyboard() {
        body.push("ID_INPUT_KEYBOARD=1".into());
    }
    if info.is_mouse() {
        body.push("ID_INPUT_MOUSE=1".into());
    }
}

// input_print_bitmap prints native words most significant first, omitting leading zeros.
fn bitmap(bits: &[u8]) -> String {
    let mut text = String::new();
    for chunk in bits.chunks(size_of::<usize>()).rev() {
        let mut bytes = [0; size_of::<usize>()];
        bytes[..chunk.len()].copy_from_slice(chunk);
        let word = usize::from_le_bytes(bytes);
        if !text.is_empty() {
            text.push(' ');
        } else if word == 0 {
            continue;
        }
        write!(text, "{word:x}").expect("formatting a String cannot fail");
    }
    if text.is_empty() {
        text.push('0');
    }
    text
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use ax_input::{Event, InputDevice, InputDeviceId, InputError, InputResult};

    use super::*;

    // The QEMU system image includes a keyboard and an absolute tablet.
    // Exercise relative motion with and without buttons at the driver boundary.
    struct RelativeDevice(InputResult<bool>);

    impl InputDevice for RelativeDevice {
        fn name(&self) -> &str {
            "relative"
        }

        fn device_id(&self) -> InputDeviceId {
            InputDeviceId {
                bus_type: 3,
                vendor: 1,
                product: 2,
                version: 1,
            }
        }

        fn physical_location(&self) -> &str {
            ""
        }

        fn unique_id(&self) -> &str {
            ""
        }

        fn get_event_bits(&mut self, ty: EventType, out: &mut [u8]) -> InputResult<bool> {
            match ty {
                EventType::Relative => {
                    out[0] = 3;
                    Ok(true)
                }
                EventType::Key if self.0? => {
                    out[0x110 / 8] = 1;
                    Ok(true)
                }
                _ => Ok(false),
            }
        }

        fn read_event(&mut self) -> InputResult<Event> {
            Err(InputError::Again)
        }
    }

    #[test]
    fn relative_axes_do_not_require_keys_or_mask_probe_errors() {
        let probe = |keys| InputDeviceInfo::probe(&mut RelativeDevice(keys), DeviceId::new(13, 64));
        let axes = probe(Ok(false)).unwrap();
        let fields = properties(&axes);
        assert_eq!(axes.codes(EventType::Key), None);
        assert!(fields.iter().any(|field| field == "REL=3"));
        assert!(
            !fields
                .iter()
                .any(|field| field.starts_with("KEY=") || field.starts_with("ID_INPUT_"))
        );

        let mouse = probe(Ok(true)).unwrap();
        assert!(
            properties(&mouse)
                .iter()
                .any(|field| field == "ID_INPUT_MOUSE=1")
        );
        assert!(!mouse.is_keyboard());
        assert!(matches!(probe(Err(InputError::Io)), Err(InputError::Io)));
    }
}
