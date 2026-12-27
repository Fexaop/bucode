#!/usr/bin/env python3
"""Shared X11 input/paint probe and synthetic sample files for interactive benchmarks.

Used by bench/typing.py and bench/scroll.py. Kept free of stdlib `typing` module
name collisions (the repository's CLI script is named typing.py, so shared code
lives here instead of importing that file).
"""
import ctypes
import select
import time
from ctypes import CDLL, POINTER, byref, c_int, c_ulong, c_void_p

ALPHABET = 'abcdefghijklmnopqrstuvwxyz'

x11 = CDLL('libX11.so.6')
xtst = CDLL('libXtst.so.6')
xdamage = CDLL('libXdamage.so.1')
x11.XOpenDisplay.restype = c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XCloseDisplay.argtypes = [c_void_p]
x11.XStringToKeysym.restype = c_ulong
x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
x11.XKeysymToKeycode.restype = ctypes.c_ubyte
x11.XKeysymToKeycode.argtypes = [c_void_p, c_ulong]
x11.XSetInputFocus.argtypes = [c_void_p, c_ulong, c_int, c_ulong]
x11.XRaiseWindow.argtypes = [c_void_p, c_ulong]
x11.XSync.argtypes = [c_void_p, c_int]
x11.XPending.argtypes = [c_void_p]
x11.XPending.restype = c_int
x11.XNextEvent.argtypes = [c_void_p, c_void_p]
x11.XConnectionNumber.argtypes = [c_void_p]
x11.XConnectionNumber.restype = c_int
xtst.XTestFakeKeyEvent.argtypes = [c_void_p, ctypes.c_uint, c_int, c_ulong]
xtst.XTestFakeButtonEvent.argtypes = [c_void_p, ctypes.c_uint, c_int, c_ulong]
xtst.XTestFakeMotionEvent.argtypes = [c_void_p, c_int, c_int, c_int, c_ulong]
xdamage.XDamageQueryExtension.argtypes = [c_void_p, POINTER(c_int), POINTER(c_int)]
xdamage.XDamageQueryExtension.restype = c_int
xdamage.XDamageCreate.argtypes = [c_void_p, c_ulong, c_int]
xdamage.XDamageCreate.restype = c_ulong
xdamage.XDamageSubtract.argtypes = [c_void_p, c_ulong, c_ulong, c_ulong]
xdamage.XDamageDestroy.argtypes = [c_void_p, c_ulong]


def read_text(path):
    try:
        with open(path) as file:
            return file.read()
    except OSError:
        return ''


def percentile(values, fraction):
    if not values:
        return None
    ordered = sorted(values)
    index = max(0, min(len(ordered) - 1, int(len(ordered) * fraction + 0.999999) - 1))
    return ordered[index]


def p95(values):
    return percentile(values, 0.95)


def p99(values):
    return percentile(values, 0.99)


def rust_block(index):
    return [
        f'pub fn compute_{index}(input: &[i32], bias: i64) -> i64 {{',
        f'    let mut total = bias + {index};',
        f'    for (position, value) in input.iter().enumerate() {{',
        f'        if (*value as i64) % {(index % 7) + 2} == 0 {{',
        f'            total += position as i64;',
        f'        }} else {{',
        f'            total -= (*value as i64) / {(index % 5) + 1};',
        f'        }}',
        f'    }}',
        f'    total',
        f'}}',
        '',
    ]


def make_sample(scenario):
    """Return (file suffix, file text, info) for a typing/scroll scenario."""
    if scenario == 'plain':
        lines = [f'line {i} of the typing latency benchmark file' for i in range(200)]
        text = '\n'.join(lines) + '\n'
        return '.txt', text, {'lines': len(lines), 'bytes': len(text)}
    if scenario == 'rust':
        lines = ['// typing latency benchmark: Rust syntax highlight fixture']
        index = 0
        while len(lines) < 500:
            lines.extend(rust_block(index))
            index += 1
        lines = lines[:500]
        text = '\n'.join(lines) + '\n'
        return '.rs', text, {'lines': len(lines), 'bytes': len(text)}
    if scenario == 'rust-large':
        lines = ['// typing latency benchmark: ~1 MiB Rust syntax highlight fixture']
        index = 0
        size = len(lines[0]) + 1
        target = 1024 * 1024
        while size < target:
            block = rust_block(index)
            lines.extend(block)
            size += sum(len(line) + 1 for line in block)
            index += 1
        text = '\n'.join(lines) + '\n'
        return '.rs', text, {'lines': len(lines), 'bytes': len(text)}
    if scenario == 'rust-5m':
        lines = ['// large-file benchmark: ~5 MiB Rust syntax highlight fixture']
        index = 0
        size = len(lines[0]) + 1
        target = 5 * 1024 * 1024
        while size < target:
            block = rust_block(index)
            lines.extend(block)
            size += sum(len(line) + 1 for line in block)
            index += 1
        text = '\n'.join(lines) + '\n'
        return '.rs', text, {'lines': len(lines), 'bytes': len(text)}
    raise ValueError(f'unknown sample scenario: {scenario}')


class PaintProbe:
    """One X11 connection watching a window's damage events."""

    def __init__(self, display_name, window):
        self.dpy = x11.XOpenDisplay(display_name.encode())
        if not self.dpy:
            raise RuntimeError(f'cannot open X display {display_name}')
        event_base = c_int()
        error_base = c_int()
        if not xdamage.XDamageQueryExtension(self.dpy, byref(event_base), byref(error_base)):
            raise RuntimeError('X Damage extension is unavailable')
        self.event_base = event_base.value
        x11.XRaiseWindow(self.dpy, c_ulong(window))
        x11.XSetInputFocus(self.dpy, c_ulong(window), 1, 0)
        x11.XSync(self.dpy, 0)
        self.damage = xdamage.XDamageCreate(self.dpy, c_ulong(window), 1)
        x11.XSync(self.dpy, 0)
        self._buffer = (ctypes.c_long * 24)()

    def close(self):
        if self.dpy:
            xdamage.XDamageDestroy(self.dpy, self.damage)
            x11.XCloseDisplay(self.dpy)
            self.dpy = None

    def _damage(self):
        return (self._buffer[0] & 0x7f) == self.event_base

    def drain(self, quiet, timeout):
        """Clear damage events until `quiet` seconds pass without one."""
        count = 0
        last = time.time()
        deadline = last + timeout
        while time.time() < deadline:
            while x11.XPending(self.dpy):
                x11.XNextEvent(self.dpy, self._buffer)
                if self._damage():
                    count += 1
                    last = time.time()
                    xdamage.XDamageSubtract(self.dpy, self.damage, 0, 0)
            if time.time() - last >= quiet:
                break
            select.select([x11.XConnectionNumber(self.dpy)], [], [], 0.01)
        x11.XSync(self.dpy, 0)
        xdamage.XDamageSubtract(self.dpy, self.damage, 0, 0)
        return count

    def keycode(self, symbol):
        code = x11.XKeysymToKeycode(self.dpy, x11.XStringToKeysym(symbol.encode()))
        if not code:
            raise RuntimeError(f'no keycode for {symbol!r}')
        return code

    def _fake(self, code, down):
        xtst.XTestFakeKeyEvent(self.dpy, code, 1 if down else 0, 0)

    def tap(self, symbol):
        code = self.keycode(symbol)
        t0 = time.perf_counter()
        self._fake(code, True)
        self._fake(code, False)
        x11.XSync(self.dpy, 0)
        return t0

    def move(self, x, y):
        xtst.XTestFakeMotionEvent(self.dpy, 0, int(x), int(y), 0)
        x11.XSync(self.dpy, 0)

    def wheel(self, button):
        t0 = time.perf_counter()
        xtst.XTestFakeButtonEvent(self.dpy, button, 1, 0)
        xtst.XTestFakeButtonEvent(self.dpy, button, 0, 0)
        x11.XSync(self.dpy, 0)
        return t0

    def wait_damage(self, started, timeout=2.0):
        end = started + timeout
        while time.perf_counter() < end:
            if x11.XPending(self.dpy):
                x11.XNextEvent(self.dpy, self._buffer)
                if self._damage():
                    elapsed = time.perf_counter() - started
                    xdamage.XDamageSubtract(self.dpy, self.damage, 0, 0)
                    return elapsed
                continue
            select.select([x11.XConnectionNumber(self.dpy)], [], [], 0.01)
        return None

    def chord(self, modifier, symbol):
        mod = self.keycode(modifier)
        code = self.keycode(symbol)
        self._fake(mod, True)
        self._fake(code, True)
        self._fake(code, False)
        self._fake(mod, False)
        x11.XSync(self.dpy, 0)
