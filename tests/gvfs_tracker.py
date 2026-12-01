#!/usr/bin/env python3
"""Stands in for GVfs's mount tracker, and the backends serving its shares, on the e2e suite's
private bus. A share is a folder in the scratch tree, as GVfs's FUSE helper would show it.
Lines on stdin change it, and each is answered "ok":

  connect NAME KIND PATH [START]
                           a share is connected, to open at START, a path in it
  busy PATH / idle PATH    disconnecting it fails with GIO's "busy", or works again
  gone PATH                it goes, as if disconnected elsewhere

  python3 tests/gvfs_tracker.py BUS_ADDRESS
"""
import sys
import threading

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

TRACKER_PATH = "/org/gtk/vfs/mounttracker"
INFO = "(sossssssbay(aya{sv})ay)"
XML = """
<node>
  <interface name="org.gtk.vfs.MountTracker">
    <method name="ListMounts2">
      <arg type="b" direction="in"/>
      <arg type="a(sossssssbay(aya{sv})ay)" direction="out"/>
    </method>
    <signal name="Mounted"><arg type="(sossssssbay(aya{sv})ay)"/></signal>
    <signal name="Unmounted"><arg type="(sossssssbay(aya{sv})ay)"/></signal>
  </interface>
  <interface name="org.gtk.vfs.Mount">
    <method name="Unmount">
      <arg type="s" direction="in"/><arg type="o" direction="in"/><arg type="u" direction="in"/>
    </method>
  </interface>
</node>
"""
NODE = Gio.DBusNodeInfo.new_for_xml(XML)
BUSY = "org.gtk.GDBus.UnmappedGError.Quark._g_2dio_2derror_2dquark.Code26"

bus = Gio.DBusConnection.new_for_address_sync(sys.argv[1], Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)
# By object path: (name, kind, folder, registration id, busy, where to open)
shares = {}
count = 0


def info(path):
    name, kind, folder, _, _, start = shares[path]
    spec = (b"/\0", {"type": GLib.Variant("ay", kind.encode() + b"\0")})
    return (bus.get_unique_name(), path, name, name, "", "", "", "", True, folder.encode() + b"\0", spec, start.encode() + b"\0")


def tracker_call(_conn, _sender, _path, _iface, _method, _params, invocation):
    invocation.return_value(GLib.Variant(f"(a{INFO})", ([info(p) for p in shares],)))


def mount_call(_conn, _sender, path, _iface, _method, _params, invocation):
    if path not in shares:
        invocation.return_dbus_error("org.freedesktop.DBus.Error.UnknownMethod", f"Object does not exist at path “{path}”")
    elif shares[path][4]:
        invocation.return_dbus_error(BUSY, "File system is busy")
    else:
        invocation.return_value(None)
        drop(path)


def drop(path):
    body = GLib.Variant(f"({INFO})", (info(path),))
    bus.unregister_object(shares.pop(path)[3])
    bus.emit_signal(None, TRACKER_PATH, "org.gtk.vfs.MountTracker", "Unmounted", body)


def by_folder(folder):
    return next(p for p, s in shares.items() if s[2] == folder)


def command(line):
    global count
    word, *args = line.split(" ")
    if word == "connect":
        name, kind, folder, start = (args + ["/"])[:4]
        count += 1
        path = f"/org/gtk/vfs/mount/{count}"
        reg = bus.register_object(path, NODE.interfaces[1], mount_call, None, None)
        shares[path] = [name, kind, folder, reg, False, start]
        bus.emit_signal(None, TRACKER_PATH, "org.gtk.vfs.MountTracker", "Mounted", GLib.Variant(f"({INFO})", (info(path),)))
    elif word in ("busy", "idle"):
        shares[by_folder(args[0])][4] = word == "busy"
    elif word == "gone":
        drop(by_folder(args[0]))
    else:
        return f"unknown: {line}"
    return "ok"


def reader():
    for line in sys.stdin:
        done = threading.Event()
        answer = []

        def run(line=line.strip()):
            try:
                answer.append(command(line))
            except Exception as e:  # noqa: BLE001
                answer.append(f"error: {e!r}")
            done.set()
            return False

        GLib.idle_add(run)
        done.wait()
        print(answer[0], flush=True)
    loop.quit()


bus.register_object(TRACKER_PATH, NODE.interfaces[0], tracker_call, None, None)


def owned(*_):
    print("ok", flush=True)
    threading.Thread(target=reader, daemon=True).start()


Gio.bus_own_name_on_connection(bus, "org.gtk.vfs.Daemon", Gio.BusNameOwnerFlags.NONE, owned, None)
loop = GLib.MainLoop()
loop.run()
