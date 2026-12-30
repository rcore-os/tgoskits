//! Read-only sysfs projection of the live interfaces in the mounted network view.

use alloc::{borrow::Cow, boxed::Box, format, string::String, sync::Arc};

use ax_memory_addr::PAGE_SIZE_4K;
use ax_net::{InterfaceFlags, InterfaceId, InterfaceInfo, InterfaceKind};
use axfs_ng_vfs::{
    DirEntry, FileTime, NamespaceAccess, NodePermission, VfsError, VfsResult,
    tree::{RwFile, SimpleFileOperation},
};

use super::uevent::UeventFile;
use crate::{
    file::link,
    namespace::NetNamespaceView,
    pseudofs::{
        DirMaker, DirSchema, NodeOpsMux, SimpleDir, SimpleDirOps, SimpleFile, SimpleFs,
        SimpleSymlink,
    },
};

pub(super) struct NetworkTree {
    pub(super) class: DirMaker,
    pub(super) devices: DirMaker,
}

impl NetworkTree {
    pub(super) fn new(fs: &Arc<SimpleFs>, namespace: NetNamespaceView) -> Self {
        let directory = |view, namespace| {
            SimpleDir::new_maker(
                fs.clone(),
                Arc::new(NetworkDirectory {
                    fs: fs.clone(),
                    view,
                    namespace,
                }),
            )
        };
        Self {
            class: directory(NetworkView::Class, namespace.clone()),
            devices: directory(NetworkView::Devices, namespace),
        }
    }
}

enum NetworkView {
    Class,
    Devices,
}

struct NetworkDirectory {
    fs: Arc<SimpleFs>,
    view: NetworkView,
    namespace: NetNamespaceView,
}

impl SimpleDirOps for NetworkDirectory {
    fn is_cacheable(&self) -> bool {
        false
    }

    fn revalidate_child_in(
        &self,
        _: NamespaceAccess<'_>,
        name: &str,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        // Interface indices outlive renames and are never recycled. A new
        // device with the same name must not validate a held directory.
        let id = match self.view {
            NetworkView::Class => expected.user_data().get::<InterfaceId>().map(|id| *id),
            NetworkView::Devices => expected
                .downcast::<SimpleDir<InterfaceDirectory>>()
                .ok()
                .map(|dir| dir.operations().id),
        };
        Ok(id.is_some_and(|id| {
            self.namespace
                .interface_by_id(id)
                .is_some_and(|info| info.name == name)
        }))
    }

    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(
            self.namespace
                .interfaces()
                .map(|interface| Cow::Owned(interface.name)),
        )
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let interface = self
            .namespace
            .interface_by_name(name)
            .ok_or(VfsError::NotFound)?;
        Ok(match self.view {
            NetworkView::Class => {
                let target = format!("../../devices/virtual/net/{}", interface.name);
                SimpleSymlink::new_with_data(
                    self.fs.clone(),
                    move || Ok(target.clone()),
                    interface.id,
                )
                .into()
            }
            NetworkView::Devices => NodeOpsMux::Dir(SimpleDir::new_maker(
                self.fs.clone(),
                Arc::new(InterfaceDirectory {
                    id: interface.id,
                    entries: attributes(&self.fs, &interface, &self.namespace),
                }),
            )),
        })
    }
}

struct InterfaceDirectory {
    id: InterfaceId,
    entries: DirSchema,
}

impl SimpleDirOps for InterfaceDirectory {
    fn revalidate_child_in(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        self.entries.revalidate_child_in(access, name, expected)
    }

    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        self.entries.child_names()
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        self.entries.lookup_child(name)
    }
}

fn attributes(
    fs: &Arc<SimpleFs>,
    interface: &InterfaceInfo,
    namespace: &NetNamespaceView,
) -> DirSchema {
    let mut directory = DirSchema::new();
    for (name, attribute) in [
        ("ifindex", Attribute::Index),
        ("iflink", Attribute::Index),
        ("type", Attribute::HardwareType),
        ("address", Attribute::Address),
        ("addr_len", Attribute::AddressLength),
        ("broadcast", Attribute::Broadcast),
        ("mtu", Attribute::Mtu),
        ("flags", Attribute::Flags),
        ("carrier", Attribute::Carrier),
        ("operstate", Attribute::Operstate),
    ] {
        directory.add(
            name,
            attribute.new_file(fs, namespace.clone(), interface.id),
        );
    }
    directory.add(
        "subsystem",
        SimpleSymlink::new(fs.clone(), || Ok(String::from("../../../../class/net"))),
    );
    directory.add(
        "uevent",
        UeventFile::new_node(
            fs.clone(),
            format!("/devices/virtual/net/{}", interface.name),
            "net",
            alloc::vec![
                format!("INTERFACE={}", interface.name),
                format!("IFINDEX={}", interface.id.get()),
            ],
        ),
    );
    directory
}

#[derive(Clone, Copy)]
enum Attribute {
    Index,
    HardwareType,
    Address,
    AddressLength,
    Broadcast,
    Mtu,
    Flags,
    Carrier,
    Operstate,
}

impl Attribute {
    fn new_file(
        self,
        fs: &Arc<SimpleFs>,
        namespace: NetNamespaceView,
        id: InterfaceId,
    ) -> Arc<SimpleFile> {
        let file = SimpleFile::new_regular(
            fs.clone(),
            RwFile::new(move |operation| match operation {
                SimpleFileOperation::Read => self.read(&namespace, id).map(Some),
                SimpleFileOperation::Write(_) => Err(VfsError::OperationNotSupported),
            }),
        );
        let mode = if matches!(self, Attribute::Mtu | Attribute::Flags | Attribute::Carrier) {
            0o644
        } else {
            0o444
        };
        file.set_attrs(
            NodePermission::from_bits_truncate(mode),
            0,
            0,
            FileTime::ZERO,
            FileTime::ZERO,
            FileTime::ZERO,
        );
        file.set_fixed_size(PAGE_SIZE_4K as u64);
        file
    }

    fn read(self, namespace: &NetNamespaceView, id: InterfaceId) -> VfsResult<String> {
        let interface = namespace
            .interface_by_id(id)
            .ok_or(VfsError::NoSuchDevice)?;
        let flags = interface.flags;
        Ok(match self {
            Self::Index => format!("{}\n", interface.id.get()),
            Self::HardwareType => format!("{}\n", link::hardware_type(interface.kind)),
            Self::AddressLength => {
                format!(
                    "{}\n",
                    if interface.kind == InterfaceKind::Tun {
                        0
                    } else {
                        6
                    }
                )
            }
            Self::Address => match interface.kind {
                InterfaceKind::Tun => String::from("\n"),
                InterfaceKind::Loopback => format_address([0; 6]),
                InterfaceKind::Ethernet | InterfaceKind::Tap | InterfaceKind::Monitor => {
                    format_address(interface.mac.ok_or(VfsError::InvalidData)?.0)
                }
            },
            Self::Broadcast => match interface.kind {
                InterfaceKind::Tun => String::from("\n"),
                InterfaceKind::Loopback => format_address([0; 6]),
                InterfaceKind::Monitor => format_address([0; 6]),
                InterfaceKind::Ethernet | InterfaceKind::Tap => format_address([0xff; 6]),
            },
            Self::Mtu => format!("{}\n", interface.mtu),
            Self::Flags => format!("0x{:x}\n", link::administrative_flags(flags)),
            Self::Carrier => {
                if !flags.contains(InterfaceFlags::UP) {
                    return Err(VfsError::InvalidInput);
                }
                format!("{}\n", u8::from(flags.contains(InterfaceFlags::RUNNING)))
            }
            Self::Operstate => {
                let state = if !flags.contains(InterfaceFlags::UP) {
                    "down"
                } else if interface.kind == InterfaceKind::Loopback {
                    "unknown"
                } else if flags.contains(InterfaceFlags::RUNNING) {
                    "up"
                } else {
                    "down"
                };
                format!("{state}\n")
            }
        })
    }
}

fn format_address(address: [u8; 6]) -> String {
    let [a, b, c, d, e, f] = address;
    format!("{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{f:02x}\n")
}
