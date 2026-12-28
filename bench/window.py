#!/usr/bin/env python3
"""X11 window probe for bench.py.

rscode's port/tools/perf/bench-window.py matches a window to the launched process
through _NET_WM_PID. BUI's X11 host does not set that property, so this probe
instead diffs the display: bench.py snapshots the wide mapped top-level windows
before a launch and waits for a new one to appear. Benchmarks run on a private
Xvfb display, so any new window belongs to the app under test.

CLI:
    window.py list                     print "<window id> <width> <height>" lines
    window.py wait <timeout> [ids..]   wait for a mapped window >400 px wide not in ids
    window.py quit <window id>         send WM_DELETE_WINDOW
"""
import sys
import time
from ctypes import CDLL, CFUNCTYPE, POINTER, Structure, Union, byref, c_int, c_long, c_uint, c_ulong, c_void_p

x11 = CDLL('libX11.so.6')
x11.XOpenDisplay.restype = c_void_p
x11.XInternAtom.restype = c_ulong
x11.XDefaultRootWindow.restype = c_ulong

IS_VIEWABLE = 2
CLIENT_MESSAGE = 33


class Attributes(Structure):
    _fields_ = [
        ('x', c_int), ('y', c_int), ('width', c_int), ('height', c_int), ('border_width', c_int), ('depth', c_int),
        ('visual', c_void_p), ('root', c_ulong), ('window_class', c_int), ('bit_gravity', c_int),
        ('win_gravity', c_int), ('backing_store', c_int), ('backing_planes', c_ulong), ('backing_pixel', c_ulong),
        ('save_under', c_int), ('colormap', c_ulong), ('map_installed', c_int), ('map_state', c_int),
        ('all_event_masks', c_long), ('your_event_mask', c_long), ('do_not_propagate_mask', c_long),
        ('override_redirect', c_int), ('screen', c_void_p),
    ]


class ClientMessage(Structure):
    _fields_ = [
        ('type', c_int), ('serial', c_ulong), ('send_event', c_int), ('display', c_void_p), ('window', c_ulong),
        ('message_type', c_ulong), ('format', c_int), ('data', c_long * 5),
    ]


class Event(Union):
    _fields_ = [('client', ClientMessage), ('pad', c_long * 24)]


# A window can close between the query of the tree and the read of its attributes.
_ignore_error = CFUNCTYPE(c_int, c_void_p, c_void_p)(lambda display, error: 0)
x11.XSetErrorHandler(_ignore_error)

_display = None


def display():
    global _display
    if _display is None:
        _display = c_void_p(x11.XOpenDisplay(None))
        if not _display:
            sys.exit('window.py: no X11 display (DISPLAY unset or unreachable)')
    return _display


def atom(name):
    return c_ulong(x11.XInternAtom(display(), name, 0))


def wide_windows():
    """Mapped, non-override-redirect top-level windows wider than 400 px."""
    dpy = display()
    root, parent, children, count = c_ulong(), c_ulong(), POINTER(c_ulong)(), c_uint()
    if not x11.XQueryTree(dpy, c_ulong(x11.XDefaultRootWindow(dpy)), byref(root), byref(parent), byref(children), byref(count)):
        return []
    found = children[:count.value]
    if found:
        x11.XFree(children)
    out = []
    for window in found:
        attributes = Attributes()
        if not x11.XGetWindowAttributes(dpy, c_ulong(window), byref(attributes)):
            continue
        if attributes.map_state == IS_VIEWABLE and attributes.width > 400 and not attributes.override_redirect:
            out.append((int(window), attributes.width, attributes.height))
    return out


def window_geometry(window):
    """Return (x, y, width, height) for a window, or None if it disappeared."""
    attributes = Attributes()
    if not x11.XGetWindowAttributes(display(), c_ulong(window), byref(attributes)):
        return None
    return attributes.x, attributes.y, attributes.width, attributes.height


def wait_new(before, timeout):
    """Wait for a wide window not in `before`. Returns (epoch, window id)."""
    deadline = time.time() + timeout
    before = set(before)
    while time.time() < deadline:
        for window, _, _ in wide_windows():
            if window not in before:
                return time.time(), window
        time.sleep(0.01)
    return None


def send_quit(window):
    dpy = display()
    message = ClientMessage(type=CLIENT_MESSAGE, window=c_ulong(window), message_type=atom(b'WM_PROTOCOLS'), format=32)
    message.data[0] = atom(b'WM_DELETE_WINDOW').value
    x11.XSendEvent(dpy, c_ulong(window), 0, c_long(0), byref(Event(client=message)))
    x11.XSync(dpy, 0)


if __name__ == '__main__':
    if sys.argv[1:2] == ['list']:
        for window, width, height in wide_windows():
            print(window, width, height)
    elif sys.argv[1:2] == ['wait']:
        timeout = float(sys.argv[2])
        before = [int(v) for v in sys.argv[3:]]
        found = wait_new(before, timeout)
        if found is None:
            sys.exit(1)
        print(f'{found[0]:.3f}', found[1])
    elif sys.argv[1:2] == ['quit']:
        send_quit(int(sys.argv[2]))
    else:
        sys.exit('usage: window.py list | wait <timeout> [ids..] | quit <window id>')
