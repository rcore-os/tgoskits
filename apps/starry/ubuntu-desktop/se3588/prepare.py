"""Build an isolated Ubuntu ARM64 X11 initramfs from a trusted SE3588 SDK."""

import json
import os
import re
import shutil
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

src = Path(sys.argv[1]).resolve(strict=True)
autologin = os.getenv("SE3588_AUTOLOGIN", "1")
if autologin not in ("0", "1"):
    raise ValueError("SE3588_AUTOLOGIN must be 0 or 1")
serial_logout = os.getenv("SE3588_SERIAL_LOGOUT", "0")
if serial_logout not in ("0", "1") or (serial_logout == "1" and autologin != "1"):
    raise ValueError("SE3588_SERIAL_LOGOUT must be 0, or 1 with lab autologin")
drag_check = os.getenv("SE3588_DRAG_CHECK", "0")
if drag_check not in ("0", "1") or (
    drag_check == "1" and (autologin != "1" or os.getenv("SE3588_PERSISTENT") == "1")
):
    raise ValueError("SE3588_DRAG_CHECK requires a disposable lab session")
duration = int(os.environ.get("SE3588_DESKTOP_SECONDS", "0"))
if not 0 <= duration <= 86400:
    raise ValueError("SE3588_DESKTOP_SECONDS must be between 0 and 86400")
here = Path(__file__).resolve().parent
ET.parse(here / "panel.xml")
root = Path("root")
root.mkdir()
lib = "usr/lib/aarch64-linux-gnu/"
mesa_root = os.getenv("SE3588_MESA_ROOT")
mesa = Path(mesa_root).resolve(strict=True) if mesa_root else None
# Use a single coherent EGL/GBM implementation. Keep GLVND, Xorg and
# dependencies such as libc and libdrm from the board's Ubuntu SDK.
mesa_files = {
    lib + "libgbm.so.1",
    lib + "gbm/dri_gbm.so",
    lib + "libgallium-25.2.7.so",
    lib + "libEGL_mesa.so.0",
}


def copy(name):
    tree = mesa if mesa and name in mesa_files else src
    path = (tree / name).resolve(strict=True)
    if not path.is_relative_to(tree):
        raise ValueError(path)
    dest = root / name
    if dest.exists():
        return
    dest.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(path, dest)
    dest.chmod(0o755)
    with path.open("rb") as stream:
        head = stream.read(20)
    if not head.startswith(b"\x7fELF"):
        if name in mesa_files:
            raise ValueError(f"invalid Mesa library {path}")
        return
    if head[18:20] != b"\xb7\x00":
        raise ValueError(path)
    dynamic = subprocess.check_output(["readelf", "-d", path], text=True)
    for soname in re.findall(r"Shared library: \[(.*?)\]", dynamic):
        if Path(soname).name != soname:
            raise ValueError(soname)
        # The SDK installs Gedit's private library in its own ELF RUNPATH.
        if name == "usr/bin/gedit" and soname.startswith("libgedit-"):
            copy(lib + "gedit/" + soname)
        else:
            copy(lib + soname)


for directory in "dev proc sys tmp run root home/starry var/log var/lib/xkb etc/X11 usr/share/X11/xorg.conf.d".split():
    (root / directory).mkdir(parents=True, exist_ok=True)
for name in "lib/ld-linux-aarch64.so.1 bin/dash usr/lib/os-release usr/lib/xorg/Xorg usr/share/fonts/truetype/dejavu/DejaVuSans.ttf".split():
    copy(name)
for app in "cat sleep ls grep sed xkbcomp xdpyinfo xwininfo xsetroot".split():
    copy("usr/bin/" + app)
for mod in "drivers/modesetting_drv input/libinput_drv libshadow".split():
    copy("usr/lib/xorg/modules/" + mod + ".so")
for name in ("usr/share/X11/xkb", "usr/share/X11/locale"):
    shutil.copytree(src / name, root / name, symlinks=True)
(root / "var/run").symlink_to("../run")
(root / "bin/sh").symlink_to("dash")
(root / "etc/passwd").write_text(
    "starry:x:1000:1000:Starry:/home/starry:/bin/sh\n"
    "root:x:0:0:root:/root:/bin/sh\nmessagebus:x:101:101:D-Bus:/run/dbus:/bin/false\n"
)
(root / "etc/group").write_text("starry:x:1000:\nroot:x:0:\nmessagebus:x:101:\n")
(root / "etc/fonts.conf").write_text(
    "<fontconfig><dir>/usr/share/fonts</dir><cachedir>/tmp</cachedir></fontconfig>"
)
xorg = (here / "xorg.conf").read_text()
if mesa:
    for path in sorted(mesa_files):
        copy(path)
    copy("usr/bin/taskset")
    copy("usr/lib/xorg/modules/libglamoregl.so")
    for name in ("libGL.so.1", "libOpenGL.so.0", "libEGL.so.1", "libGLESv2.so.2"):
        copy(lib + name)
    vendor = root / "usr/share/glvnd/egl_vendor.d/50_mesa.json"
    vendor.parent.mkdir(parents=True, exist_ok=True)
    vendor.write_text(
        json.dumps(
            {
                "file_format_version": "1.0.0",
                "ICD": {"library_path": "libEGL_mesa.so.0"},
            }
        )
    )
    xorg = xorg.replace('"AccelMethod" "none"', '"AccelMethod" "glamor"')
    subprocess.run(
        [
            "aarch64-linux-gnu-gcc",
            "-Os",
            "-s",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-I",
            mesa / "usr/include",
            "-idirafter",
            "/usr/include",
            here / "mali-gles.c",
            f"-L{root / lib}",
            f"-Wl,-rpath-link,{root / lib}",
            "-l:libEGL.so.1",
            "-l:libgbm.so.1",
            "-l:libGLESv2.so.2",
            "-o",
            root / "usr/bin/mali-gles",
        ],
        check=True,
    )
(root / "etc/X11/xorg.conf").write_text(xorg)
if drag_check == "1":
    copy(lib + "libXtst.so.6")
    subprocess.run(
        [
            "aarch64-linux-gnu-gcc",
            "-Os",
            "-s",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-idirafter",
            src / "usr/include",
            here / "check-drag.c",
            f"-L{root / lib}",
            f"-Wl,-rpath-link,{root / lib}",
            "-l:libXtst.so.6",
            "-l:libX11.so.6",
            "-o",
            root / "usr/bin/check-drag",
        ],
        check=True,
    )
shutil.copyfile(here / "desktop.sh", root / "desktop.sh")
subprocess.run(
    [
        "aarch64-linux-gnu-gcc",
        "-static",
        "-Os",
        "-s",
        "-Wall",
        "-Wextra",
        "-Werror",
        f"-DDESKTOP_SECONDS={duration}",
        here / "init.c",
        "-o",
        root / "init",
    ],
    check=True,
)

for app in (
    "xfwm4",
    "xfce4-panel",
    "dbus-run-session",
    "dbus-daemon",
    "dbus-uuidgen",
    "xprop",
    "mkdir",
    "id",
):
    copy("usr/bin/" + app)
for path in (
    "usr/share/X11/xorg.conf.d/40-libinput.conf",
    "usr/share/glib-2.0/schemas/gschemas.compiled",
    "usr/share/dbus-1/session.conf",
    "usr/share/dbus-1/system.conf",
    "usr/share/dbus-1/services/org.xfce.Xfconf.service",
    lib + "xfce4/xfconf/xfconfd",
    "lib/terminfo/x/xterm",
):
    copy(path)
for plugin in (
    "clock",
    "tasklist",
    "separator",
    "applicationsmenu",
    "showdesktop",
    "actions",
):
    copy(lib + "xfce4/panel/plugins/lib" + plugin + ".so")
    copy("usr/share/xfce4/panel/plugins/" + plugin + ".desktop")
for name in (
    "usr/share/themes/Default/xfwm4",
    "usr/share/themes/Default/xfce-notify-4.0",
    "usr/share/themes/Greybird/xfwm4",
    "usr/share/themes/Greybird/gtk-3.0",
    "usr/share/libinput",
    "usr/share/terminfo/x",
):
    if (src / name).is_dir():
        shutil.copytree(src / name, root / name, symlinks=True)
shutil.copyfile(here / "session.sh", root / "session.sh")
if serial_logout == "1":
    (root / "etc/serial-logout").touch()
shutil.copyfile(
    here.parents[3] / "platforms/axplat-dyn/boards/se3588/boot/display/seed-input.sh",
    root / "seed-input.sh",
)
for path in (
    "usr/share/xfwm4/defaults",
    lib + "gconv/gconv-modules",
    lib + "gconv/ISO8859-1.so",
    "usr/share/mime/mime.cache",
    "usr/share/mime/text/plain.xml",
    "usr/share/dbus-1/services/org.gnome.gedit.service",
    "usr/share/icons/hicolor/scalable/apps/org.gnome.gedit.svg",
    "usr/share/icons/hicolor/index.theme",
    lib + "xfce4/panel/wrapper-2.0",
    lib + "xfce4/panel/migrate",
    lib + "gdk-pixbuf-2.0/2.10.0/loaders.cache",
    lib + "gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader-xpm.so",
    lib + "gdk-pixbuf-2.0/2.10.0/loaders/libpixbufloader-svg.so",
    "usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
):
    copy(path)
panel = root / "home/starry/.config/xfce4/xfconf/xfce-perchannel-xml/xfce4-panel.xml"
panel.parent.mkdir(parents=True)
shutil.copyfile(here / "panel.xml", panel)

# Use the distribution's session manager and its five failsafe clients.
for name in (
    "xfce4-session xfce4-session-logout xfdesktop xfsettingsd thunar "
    "xfce4-appfinder xfce4-terminal xfconf-query xfce4-settings-manager "
    "xfce4-display-settings xauth iceauth xrandr xset dbus-send "
    "dbus-update-activation-environment uname xfdesktop-settings "
    "xfce4-keyboard-settings xfce4-mouse-settings xfce4-appearance-settings "
    "xfce4-session-settings xfce4-settings-editor xfwm4-settings "
    "xfwm4-workspace-settings xfwm4-tweaks-settings xfce4-mime-helper exo-open "
    "sync chown chmod pwd touch cp mv rm date env gedit "
    "basename dirname realpath head tail cut tr sort wc clear echo printf "
    "whoami df du ln find stat"
).split():
    copy("usr/bin/" + name)
(root / "usr/bin/Thunar").symlink_to("thunar")
for name in (
    "etc/xdg/xfce4/xfconf/xfce-perchannel-xml/xfce4-session.xml",
    "etc/xdg/autostart/xfsettingsd.desktop",
    "etc/xdg/autostart/xfce4-notifyd.desktop",
    "etc/xdg/xfce4/xfconf/xfce-perchannel-xml/xfce4-desktop.xml",
    "etc/xdg/xfce4/xfconf/xfce-perchannel-xml/xfce4-keyboard-shortcuts.xml",
    "etc/xdg/xfce4/xfconf/xfce-perchannel-xml/xsettings.xml",
    "etc/xdg/tumbler/tumbler.rc",
    "usr/lib/xorg/protocol.txt",
    "usr/bin/gio",
    "usr/bin/xfce4-popup-applicationsmenu",
    "usr/bin/xfce4-screenshooter",
    "usr/bin/xkill",
    "usr/share/dbus-1/services/org.xfce.xfce4-notifyd.Notifications.service",
    "usr/share/dbus-1/services/org.xfce.Tumbler.Cache1.service",
    "usr/share/dbus-1/services/org.xfce.Tumbler.Manager1.service",
    "usr/share/dbus-1/services/org.xfce.Tumbler.Thumbnailer1.service",
    lib + "xfce4/notifyd/xfce4-notifyd",
    lib + "tumbler-1/tumblerd",
    lib + "tumbler-1/plugins/cache/tumbler-xdg-cache.so",
    lib + "tumbler-1/plugins/cache/tumbler-cache-plugin.so",
    lib + "tumbler-1/plugins/tumbler-desktop-thumbnailer.so",
    lib + "tumbler-1/plugins/tumbler-jpeg-thumbnailer.so",
    lib + "tumbler-1/plugins/tumbler-pixbuf-thumbnailer.so",
    "usr/share/xfce4/helpers/thunar.desktop",
    "usr/share/xfce4/helpers/xfce4-terminal.desktop",
    "usr/share/xfce4/backdrops/lubancat-wallpaper.png",
    "etc/xdg/menus/xfce-applications.menu",
    "etc/xdg/menus/xfce-settings-manager.menu",
    "usr/share/dbus-1/services/org.xfce.Thunar.service",
    "usr/share/dbus-1/services/org.xfce.Thunar.FileManager1.service",
    "usr/share/xfce4/backdrops/xubuntu-wallpaper.png",
    "usr/share/icons/Adwaita/index.theme",
):
    copy(name)
for name in (
    "usr/lib/locale/C.utf8",
    "usr/share/gtksourceview-4",
    lib + "gedit/girepository-1.0",
    "usr/share/xfce4/terminal",
    "usr/share/icons/Adwaita/16x16",
    "usr/share/icons/Adwaita/48x48",
    "usr/share/icons/elementary-xfce",
    "usr/share/icons/elementary-xfce-dark",
):
    shutil.copytree(src / name, root / name, symlinks=True)

for entry in (src / "usr/share/desktop-directories").glob("xfce-*.directory"):
    copy(str(entry.relative_to(src)))

# Ubuntu's distributor-logo links go through /etc/alternatives. Resolve
# those in the SDK, never on the build host. Keep aliases within the theme.
theme = Path("usr/share/icons/elementary-xfce")
for logo in (root / theme / "places").glob("*/distributor-logo.png"):
    if not logo.is_symlink() or not logo.readlink().is_absolute():
        continue
    size = logo.parent.name
    link = Path(f"/etc/alternatives/elementary-xfce-branding-{size}")
    if logo.readlink() != link:
        raise ValueError(f"unexpected distributor logo link {logo}")
    target = (src / link.relative_to("/")).readlink()
    if target.parent != Path("/") / theme / "places" / size:
        raise ValueError(f"unexpected distributor logo target {target}")
    logo.unlink()
    logo.symlink_to(target.name)

# xfce-personal.directory omits the suffix used by the SDK artwork.
# Leave the original theme cache intact and supply the menu's fallback.
personal = root / theme / "categories/24/preferences-desktop-personal-directory.png"
fallback = root / "usr/share/icons/hicolor/24x24/categories"
fallback.mkdir(parents=True, exist_ok=True)
shutil.copyfile(personal, fallback / "preferences-desktop-personal.png")

for icon in (
    "apps/48/org.xfce.panel.applicationsmenu.png",
    "apps/48/org.xfce.panel.showdesktop.png",
    "places/48/user-home.png",
    "places/48/folder.png",
    "devices/48/drive-harddisk.png",
):
    path = (root / theme / icon).resolve(strict=True)
    if not path.is_relative_to((root / theme).resolve()) or not path.is_file():
        raise ValueError(f"invalid Xfce icon {icon}")

for name in (
    "org.gnome.gedit",
    "thunar",
    "xfce4-terminal",
    "xfce4-appfinder",
    "xfce-settings-manager",
    "xfce-display-settings",
    "xfce4-run",
    "xfce4-screenshooter",
    "xfce4-settings-editor",
    "xfce-backdrop-settings",
    "xfce-keyboard-settings",
    "xfce-mouse-settings",
    "xfce-ui-settings",
    "xfce-session-settings",
    "xfce-wm-settings",
    "xfce-wmtweaks-settings",
    "xfce-workspaces-settings",
    "xfce4-session-logout",
):
    copy("usr/share/applications/" + name + ".desktop")
for name in (
    "org.xfce.terminal",
    "org.xfce.thunar",
    "org.xfce.appfinder",
    "org.xfce.settings.manager",
    "org.xfce.session.logout",
):
    for icon in (src / "usr/share/icons/hicolor").glob("*/apps/" + name + ".png"):
        copy(str(icon.relative_to(src)))

# Exercise the installed launchers and menu categories through the session's
# own GTK theme, including inherited icons and pixbuf loaders.
icons = {"user-home", "drive-harddisk", "folder", "text-x-generic", "xfce4-panel-menu"}
for entries in (
    "applications/*.desktop",
    "xfce4/panel/plugins/*.desktop",
    "desktop-directories/*.directory",
):
    for entry in (root / "usr/share").glob(entries):
        for line in entry.read_text().splitlines():
            if line.startswith("Icon="):
                icons.add(line.removeprefix("Icon="))
(root / "etc/xfce-icons").write_text("".join(f"{name}\n" for name in sorted(icons)))
subprocess.run(
    [
        "aarch64-linux-gnu-gcc",
        "-Os",
        "-s",
        "-Wall",
        "-Wextra",
        "-Werror",
        here / "check-desktop.c",
        f"-L{root / lib}",
        f"-Wl,-rpath-link,{root / lib}",
        "-l:libgtk-3.so.0",
        "-l:libgdk-3.so.0",
        "-l:libgobject-2.0.so.0",
        "-o",
        root / "usr/bin/check-desktop",
    ],
    check=True,
)
(root / "home/starry/Desktop").mkdir()
(root / "home/starry/Documents").mkdir()
(root / "home/starry/Documents/Notes.txt").write_text(
    "StarryOS on SE3588\nThis session is temporary. Files disappear on reboot.\n"
)
(root / "home/starry/.config/mimeapps.list").write_text(
    "[Default Applications]\ntext/plain=org.gnome.gedit.desktop\n"
    "inode/directory=thunar.desktop\n"
)
(root / "etc/hostname").write_text("se3588\n")
(root / "etc/hosts").write_text("127.0.0.1 localhost se3588\n")
(root / "etc/xdg/xfce4/helpers.rc").write_text(
    "TerminalEmulator=xfce4-terminal\nFileManager=thunar\n"
)
autostart = root / "home/starry/.config/autostart"
autostart.mkdir()
for app, command in (
    ("terminal", "xfce4-terminal --disable-server --geometry=76x22+440+220"),
    ("files", "thunar /home/starry"),
):
    (autostart / f"{app}.desktop").write_text(
        f"[Desktop Entry]\nType=Application\nName={app}\nExec={command}\n"
    )

# GTK 3 introspection data needed by Gedit and its plugin engine.
for typelib in (
    "GtkSource-4 Gtk-3.0 xlib-2.0 Gdk-3.0 cairo-1.0 Pango-1.0 HarfBuzz-0.0 "
    "GObject-2.0 GLib-2.0 Gio-2.0 GdkPixbuf-2.0 GModule-2.0 Atk-1.0 "
    "PeasGtk-1.0 Peas-1.0 GIRepository-2.0"
).split():
    copy(lib + "girepository-1.0/" + typelib + ".typelib")

copy(lib + "libsodium.so.23")
subprocess.run(
    [
        "aarch64-linux-gnu-gcc",
        "-Os",
        "-s",
        "-Wall",
        "-Wextra",
        "-Werror",
        f"-DAUTOLOGIN={autologin}",
        "-idirafter",
        src / "usr/include",
        here / "login.c",
        "-Wl,-rpath-link," + str(src / lib),
        src / lib / "libX11.so.6",
        src / lib / "libsodium.so.23",
        "-o",
        root / "login",
    ],
    check=True,
)

if os.getenv("SE3588_PERSISTENT") == "1":
    (root / "home/starry").rename(root / "etc/skel")
    (root / "etc/skel/Documents/Notes.txt").write_text("StarryOS on SE3588\n")
    subprocess.run(
        [
            "aarch64-linux-gnu-gcc",
            "-Os",
            "-s",
            "-Wall",
            "-Wextra",
            "-Werror",
            here / "home.c",
            "-o",
            root / "mount-home",
        ],
        check=True,
    )
