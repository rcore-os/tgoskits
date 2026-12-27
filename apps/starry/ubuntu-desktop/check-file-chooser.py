"""Check file selection and readback over the Ubuntu guest session bus."""
from pathlib import Path
from tempfile import TemporaryDirectory

from gi.repository import Gio, GLib

PORTAL = "org.freedesktop.portal.Desktop"
ROOT = "/org/freedesktop/portal/desktop"
REQUEST = "org.freedesktop.portal.Request"


def choose(folder):
    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    loop = GLib.MainLoop()
    response = []

    def received(connection, sender, path, interface, signal, params):
        if path == handle:
            response.append(params.unpack())
            loop.quit()

    subscription = bus.signal_subscribe(
        PORTAL, REQUEST, "Response", None, None, Gio.DBusSignalFlags.NONE, received
    )
    try:
        options = {"current_folder": GLib.Variant("ay", bytes(folder) + b"\0")}
        args = GLib.Variant("(ssa{sv})", ("", "Select starry.txt", options))
        reply = bus.call_sync(
            PORTAL, ROOT, "org.freedesktop.portal.FileChooser", "OpenFile", args,
            GLib.VariantType.new("(o)"), Gio.DBusCallFlags.NONE, 180000, None,
        )
        handle, = reply.unpack()
        print("Waiting for file selection", flush=True)
        timeout = GLib.timeout_add_seconds(900, loop.quit)
        try:
            loop.run()
        finally:
            if response:
                GLib.source_remove(timeout)
            else:
                bus.call_sync(PORTAL, handle, REQUEST, "Close", None, None,
                              Gio.DBusCallFlags.NONE, 10000, None)
    finally:
        bus.signal_unsubscribe(subscription)
    if not response:
        raise SystemExit("File selection timed out")
    code, result = response[0]
    if code:
        raise SystemExit(f"File chooser response code {code}")
    return result.get("uris", [])


def main():
    with TemporaryDirectory(dir=Path.home()) as folder:
        sample = Path(folder) / "starry.txt"
        content = b"StarryOS portal check\n"
        sample.write_bytes(content)
        print(f"Select {sample}", flush=True)
        uris = choose(sample.parent)
        if uris != [sample.as_uri()]:
            raise SystemExit("Unexpected selection")
        selected = Gio.File.new_for_uri(uris[0])
        ok, data, _ = selected.load_contents(None)
        if not ok or data != content:
            raise SystemExit("Unexpected contents")
        print("FileChooser readback passed")


if __name__ == "__main__":
    main()
