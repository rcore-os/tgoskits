use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

use ax_fs_ng::vfs::FsContext;
use axfs_ng_vfs::{AtimePolicy, DeviceId, MountFlags, MountOptions};

pub fn render_mountinfo(fs_context: &FsContext) -> String {
    let entries = fs_context.mount_namespace().walk_tree();
    let mut buf = String::new();
    for (mount_id, parent_id, mp) in entries {
        let root_loc = mp.root_location();
        // Like Linux seq_path_root() / SEQ_SKIP, omit mounts outside the
        // process root instead of misreporting their mountpoint as "/".
        let Ok(mount_point) = root_loc.path_from(fs_context.root_dir()) else {
            continue;
        };
        let mount_root = root_loc
            .entry()
            .absolute_path()
            .map(|path| path.to_string())
            .unwrap_or_else(|_| "/".into());

        let fstype = root_loc.filesystem().name();
        let source = mp.source();
        let dev = DeviceId(mp.device());

        let options = render_options(mp.mount_options(), false);
        let super_options = if mp.is_filesystem_readonly() {
            "ro"
        } else {
            "rw"
        };

        let optional_fields = if mp.is_shared() {
            let gid = mp.peer_group_id();
            if gid != 0 {
                Some(format!("shared:{gid}"))
            } else {
                None
            }
        } else if mp.is_slave() {
            mp.first_master_peer_group_id()
                .map(|gid| format!("master:{gid}"))
        } else if mp.is_unbindable() {
            Some("unbindable".into())
        } else {
            None
        };
        let optional_fields = optional_fields
            .as_deref()
            .map_or(String::new(), |fields| format!(" {fields}"));

        let _ = writeln!(
            &mut buf,
            "{mount_id} {parent_id} {}:{} {mount_root} {mount_point} {options}{optional_fields} - \
             {fstype} {source} {super_options}",
            dev.major(),
            dev.minor(),
        );
    }
    buf
}

pub fn render_mounts(fs_context: &FsContext) -> String {
    let entries = fs_context.mount_namespace().walk_tree();
    let mut buf = String::new();
    for (_, _, mp) in entries {
        let root_loc = mp.root_location();
        // Like Linux seq_path_root() / SEQ_SKIP, omit mounts outside the
        // process root instead of misreporting their mountpoint as "/".
        let Ok(mount_point) = root_loc.path_from(fs_context.root_dir()) else {
            continue;
        };

        let fstype = root_loc.filesystem().name();
        let source = mp.source();
        let options = render_options(mp.mount_options(), mp.is_filesystem_readonly());

        let _ = writeln!(&mut buf, "{source} {mount_point} {fstype} {options} 0 0",);
    }
    buf
}

fn render_options(options: MountOptions, filesystem_readonly: bool) -> String {
    let mut opts = Vec::new();
    let readonly = filesystem_readonly || options.flags.contains(MountFlags::READ_ONLY);
    opts.push(if readonly { "ro" } else { "rw" });
    for (flag, name) in [
        (MountFlags::NO_SUID, "nosuid"),
        (MountFlags::NO_DEV, "nodev"),
        (MountFlags::NO_EXEC, "noexec"),
    ] {
        if options.flags.contains(flag) {
            opts.push(name);
        }
    }
    if options.atime == AtimePolicy::Never {
        opts.push("noatime");
    }
    if options.flags.contains(MountFlags::NO_DIR_ATIME) {
        opts.push("nodiratime");
    }
    if options.atime == AtimePolicy::Relative {
        opts.push("relatime");
    }
    opts.join(",")
}

use core::fmt::Write as _;
