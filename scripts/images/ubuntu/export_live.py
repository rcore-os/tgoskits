"""Export Ubuntu Desktop from an official Live image or dedicated demo disk."""
import argparse
import os
from pathlib import Path
import re
import stat
import subprocess
import tarfile

from recipe import media, recipes, ubuntu

MIB = 1024**2
# PipeWire 1.6 enables priority inheritance by default for data loops.
# StarryOS lacks PI futex operations. Keep the worker, using a normal mutex.
AUDIO_LOOP = b"""context.properties = {
    context.data-loops = [ { thread.name = data-loop.0 loop.prio-inherit = false } ]
}
"""
AUDIO_CONFIGS = ("pipewire/pipewire", "pipewire/pipewire-pulse", "pipewire/client",
                 "pipewire/filter-chain", "wireplumber/wireplumber")
LIVE_CONFIGS = {f"etc/{config}.conf.d/90-starry.conf": AUDIO_LOOP for config in AUDIO_CONFIGS}
# Keep resolved's upstream server list without requiring a loopback DNS stub.
LIVE_CONFIGS["etc/systemd/resolved.conf.d/90-starry.conf"] = b"[Resolve]\nDNSStubListener=no\n"
EXCLUDE = (
    "var/log/", "var/cache/", "var/lib/snapd/", "var/lib/apt/lists/", "var/lib/cloud/",
    "var/lib/NetworkManager/", "var/lib/systemd/random-seed", "etc/ssh/ssh_host_",
    "etc/ssl/private/", "etc/NetworkManager/system-connections/", "etc/netplan/",
    "usr/share/doc/", "usr/share/man/", "usr/share/help/", "usr/share/locale-langpack/",
    "usr/lib/firmware/", "usr/lib/modules/", "usr/lib/debug/", "usr/lib/llvm-18/",
    "usr/src/", "usr/include/", "boot/", "swap.img", "swapfile", "root/", "home/desktop/",
    "var/lib/dbus/machine-id", "etc/machine-id.old",
)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("arch")
    parser.add_argument("output", type=Path)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("disk", type=Path, nargs="?")
    source.add_argument("--iso", type=Path)
    args = parser.parse_args()
    media(args.arch)
    password = os.environ.pop("UBUNTU_DESKTOP_PASSWORD", None)
    archive = args.output.with_name("root.tar")
    account = {}
    if args.iso:
        account = demo_account(password)
        extract_desktop(args.iso, archive)
    else:
        export_disk(args.disk, archive)
    with tarfile.open(archive, "r:") as tar, args.output.open("xb") as dst:
        pack(tar, dst, args.arch, account)
    if not 0 < args.output.stat().st_size <= 1024 * MIB:
        raise ValueError("compressed memory root exceeds the 1 GiB firmware limit")


def demo_account(password):
    if not password:
        raise ValueError("missing demo password")
    digest = subprocess.check_output(["openssl", "passwd", "-6", "-stdin"],
                                     input=password.encode() + b"\n").strip()
    return {
        "etc/passwd": b"desktop:x:1000:1000:Desktop Test:/home/desktop:/bin/bash",
        "etc/group": b"desktop:x:1000:",
        "etc/shadow": b"desktop:" + digest + b":20000:0:99999:7:::",
        "etc/gshadow": b"desktop:!::",
    }


def extract_desktop(iso, archive):
    # Only the desktop layer is needed. Do not boot casper or run target binaries.
    print(f"Extracting Ubuntu desktop layer from {iso}", flush=True)
    layer = archive.with_name("minimal.squashfs")
    with layer.open("xb") as dst:
        subprocess.run(["7z", "x", "-so", iso, "casper/minimal.squashfs"], stdout=dst, check=True)
    with archive.open("xb") as dst:
        subprocess.run(["sqfs2tar", layer], stdout=dst, check=True)


def export_disk(source, archive):
    cache = Path(os.getenv("XDG_CACHE_HOME") or Path.home() / ".cache")
    demo = Path(os.getenv("UBUNTU_DESKTOP_DIR") or cache / "tgoskits/ubuntu-desktop")
    disk = Path(source) if source else demo / "vm/rootfs.raw"
    if not disk.is_file():
        raise ValueError(f"missing demo disk {disk}, check the path or run images rootfs build")
    print(f"Exporting read-only Ubuntu disk {disk}", flush=True)
    guest = ["guestfish", "--ro", "--format=raw", "-a", disk.resolve(), "run", ":"]
    layout = subprocess.check_output(
        [*guest, "part-get-parttype", "/dev/sda", ":", "vfs-type", "/dev/sda2"], text=True
    )
    if layout.split() != ["gpt", "ext4"]:
        raise ValueError("expected GPT with an ext4 second partition")
    # Seekable input lets tarfile resolve hard links without extracting as root.
    subprocess.run([*guest, "mount-ro", "/dev/sda2", "/", ":", "tar-out", "/", archive], check=True)


def live_configs(arch):
    configs = LIVE_CONFIGS.copy()
    if arch in ("aarch64", "riscv64"):
        # logind assigns /dev/console to seat0, suspending the Wayland
        # session on serial login. Use the actual console=ttyS0 device.
        configs["etc/systemd/system/console-getty.service.d/90-starry.conf"] = (
            b"[Service]\nTTYPath=/dev/ttyS0\n"
        )
        # TCG can take several minutes to initialize the graphical session.
        # Keep each unit's normal readiness check and stop timeout.
        for unit in ("org.gnome.Shell@", "org.freedesktop.IBus.session.GNOME",
                     "xdg-desktop-portal",
                     "xdg-desktop-portal-gnome", "xdg-desktop-portal-gtk"):
            configs[f"etc/systemd/user/{unit}.service.d/90-starry.conf"] = (
                b"[Service]\nTimeoutStartSec=10min\n"
            )
        # The broker probes backends only at startup. Under emulation their
        # D-Bus activation can time out before they own their bus names.
        # Wait for both Type=dbus units, but allow a degraded session if one fails.
        backends = b"xdg-desktop-portal-gnome.service xdg-desktop-portal-gtk.service"
        broker = "etc/systemd/user/xdg-desktop-portal.service.d/90-starry.conf"
        configs[broker] = (
            b"[Unit]\nWants=" + backends + b"\nAfter=" + backends + b"\n" + configs[broker]
        )
        if arch == "aarch64":
            # GTK 3 can fault while handling a settings event on first login.
            # Keep the broker waiting for the D-Bus name during one retry.
            gtk = "etc/systemd/user/xdg-desktop-portal-gtk.service.d/90-starry.conf"
            configs[gtk] = (
                b"[Unit]\nStartLimitIntervalSec=30min\nStartLimitBurst=2\n"
                + configs[gtk]
                + b"RestartForceExitStatus=SIGSEGV\nRestartMode=direct\nRestartSec=1s\n"
            )
    return configs


def login_config(name, data):
    # The settings daemons start together under TCG. Restarting them before
    # they acquire their bus names adds more load to the first login.
    if (name.startswith("usr/lib/systemd/user/org.gnome.SettingsDaemon.")
            and name.endswith(".service")
            and not re.search(rb"(?m)^Timeout(?:Start)?Sec\s*=", data)):
        return re.sub(rb"(?m)^Type=dbus$", b"Type=dbus\nTimeoutStartSec=5min", data, count=1)
    # The boot-relative deadlines have already passed by the time the user
    # manager starts under TCG. Preserve the collection/upload spacing and
    # recurring schedules, but keep both jobs out of the first login.
    if name in ("usr/lib/systemd/user/ubuntu-insights-collect.timer",
                "usr/lib/systemd/user/ubuntu-insights-upload.timer"):
        minutes = b"30" if name.endswith("-collect.timer") else b"33"
        data = re.sub(rb"(?m)^OnBootSec=\d+min$", b"OnActiveSec=" + minutes + b"min", data)
        return re.sub(rb"\d+ mins after boot", minutes + b" mins after timer activation", data)
    if name == "etc/profile.d/im-config_wayland.sh":
        # Avoid spawning im-config's configuration probes on text consoles.
        # Early graphical sessions may not have a display socket yet.
        return (
            b'if [ "${XDG_SESSION_TYPE-}" = tty ] && '
            b'[ -z "${DISPLAY-}${WAYLAND_DISPLAY-}" ]; then return 0; fi\n' + data
        )
    if name == "etc/pam.d/login":
        # Running update-motd scripts under TCG can exhaust login's
        # 60 s deadline. Still display an existing message if available.
        return re.sub(
            rb"(?m)^([ \t]*session[ \t]+optional[ \t]+pam_motd\.so"
            rb"[ \t]+motd=/run/motd\.dynamic)[ \t]*$",
            rb"\1 noupdate", data,
        )
    return data


def pack(tar, dst, arch, account):
    required = {"usr/bin/gnome-shell", "usr/sbin/gdm3", "usr/lib/systemd/systemd", "usr/lib/os-release",
                "etc/shadow", "etc/passwd", "sbin", "usr/sbin/init", "home/desktop"}
    configs = live_configs(arch) if account else {}
    config_dirs = {str(parent) for path in configs for parent in Path(path).parents
                   if str(parent) != "."}
    if account:
        required.update(account)
        required.remove("home/desktop")
    seen = set()
    buf = bytearray()
    for inode, item in enumerate(tar, 1):
        name = item.name.removeprefix("./")
        if name in ("", ".") or name.startswith(EXCLUDE):
            continue
        if name.startswith("usr/share/locale/") and name.split("/")[3].split("_")[0] not in (
            "en", "zh", "locale.alias"
        ):
            continue
        if name in seen or name.startswith("/") or ".." in name.split("/"):
            raise ValueError(f"unsafe or duplicate archive path: {name}")
        seen.add(name)
        if account and name in config_dirs and not item.isdir():
            raise ValueError(f"expected a directory for Live settings: {name}")
        if name.startswith("home/") and name != "home/desktop":
            raise ValueError("expected only the desktop demo home")
        if item.isdir():
            kind, data = stat.S_IFDIR, b""
        elif item.issym():
            kind, data = stat.S_IFLNK, os.fsencode(item.linkname)
            if account and name == "etc/resolv.conf" and data in (
                b"../run/systemd/resolve/stub-resolv.conf", b"/run/systemd/resolve/stub-resolv.conf"
            ):
                data = b"../run/systemd/resolve/resolv.conf"
        elif (item.islnk() and name.startswith("usr/lib/cargo/bin/coreutils/")
              and item.linkname.removeprefix("./") == "usr/bin/coreutils"
              and "usr/bin/coreutils" in seen):
            # Ubuntu 26.04 uses a multicall binary. The newc writer emits
            # independent inodes, so expanding each alias costs over 1 GiB.
            kind, data = stat.S_IFLNK, b"/usr/bin/coreutils"
        elif item.isfile() or item.islnk():
            kind = stat.S_IFREG
            data = b""
            if name not in ("etc/fstab", "etc/machine-id", "etc/crypttab"):
                with tar.extractfile(item) as src:
                    data = src.read(240 * MIB + 1)
                    if len(data) > 240 * MIB:
                        raise ValueError(f"file too large for Live frame: {name}")
            if account and arch in ("aarch64", "riscv64"):
                data = login_config(name, data)
            if name in account:
                if any(row.startswith(b"desktop:") for row in data.splitlines()):
                    raise ValueError(f"unexpected desktop account in {name}")
                if name == "etc/group" and any(row.split(b":")[2] == b"1000" for row in data.splitlines()):
                    raise ValueError("desktop GID already in use")
                data = data.rstrip(b"\n") + b"\n" + account[name] + b"\n"
            if name == "usr/lib/os-release":
                fields = dict(line.split(b"=", 1) for line in data.splitlines() if b"=" in line)
                if (fields.get(b"ID", b"").strip(b'"') != b"ubuntu"
                        or fields.get(b"VERSION_ID", b"").strip(b'"') != ubuntu["version"].encode()):
                    raise ValueError(f"expected Ubuntu {ubuntu['version']}")
            if name == "usr/lib/systemd/systemd":
                machine = recipes["targets"][arch]["elf_machine"]
                if data[:6] != b"\x7fELF\x02\x01" or int.from_bytes(data[18:20], "little") != machine:
                    raise ValueError(f"expected {arch} systemd")
            if name == "etc/passwd":
                users = [row.split(b":")[0] for row in data.splitlines()
                         if 1000 <= int(row.split(b":")[2]) < 60000]
                if users != [b"desktop"]:
                    raise ValueError("expected a dedicated desktop demo account")
        else:
            continue
        required.discard(name)
        if len(buf) + len(data) > 240 * MIB and buf:
            flush(buf, dst)
        append(buf, name, inode, kind | item.mode, item.uid, item.gid, int(item.mtime), data)
    if required:
        raise ValueError(f"missing desktop files: {sorted(required)}")
    if account:
        if "home/desktop" in seen:
            raise ValueError("unexpected existing desktop home")
        inode += 1
        append(buf, "home/desktop", inode, stat.S_IFDIR | 0o750, 1000, 1000, 0, b"")
        for directory in sorted(config_dirs - seen):
            inode += 1
            append(buf, directory, inode, stat.S_IFDIR | 0o755, 0, 0, 0, b"")
        for path, contents in configs.items():
            if path in seen:
                raise ValueError(f"unexpected existing Live override: {path}")
            inode += 1
            append(buf, path, inode, stat.S_IFREG | 0o644, 0, 0, 0, contents)
    flush(buf, dst)


def append(buf, name, inode, mode, uid, gid, mtime, data):
    path = os.fsencode(name) + b"\0"
    fields = (inode, mode, uid, gid, 1, mtime, len(data), 0, 0, 0, 0, len(path), 0)
    if any(not 0 <= field <= 0xffffffff for field in fields):
        raise ValueError(f"metadata cannot be encoded as newc: {name}")
    buf.extend(b"070701" + b"".join(b"%08x" % field for field in fields) + path)
    buf.extend(bytes(-len(buf) % 4))
    buf.extend(data)
    buf.extend(bytes(-len(buf) % 4))


def flush(buf, dst):
    append(buf, "TRAILER!!!", 0, 0, 0, 0, 0, b"")
    subprocess.run(["zstd", "-q", "-T3", "-9", "-c"], input=buf, stdout=dst, check=True)
    buf.clear()


if __name__ == "__main__":
    os.umask(0o077)
    main()
