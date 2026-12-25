#!/usr/bin/env python3
"""Typing-to-paint latency for bucode, rscode and VS Code on Linux.

Uses the same matched profile as `bench.py` (no bundled extensions, same
settings and test extension) and a real X11 window on a private Xvfb display.
Each editor opens a per-run plain-text file; after startup has settled, the
script focuses the window, injects lower-case keys through XTEST, and measures
the time from the XTEST key press to the first XDamage event for the window.
The typed buffer is saved with Ctrl+S and read back to prove the keys reached
the document.

    python3 bench/typing.py --runs 3 --keys 30 --out bench/results/typing.tsv
"""
import argparse
import ctypes
import json
import os
import platform
import random
import select
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from ctypes import CDLL, POINTER, byref, c_int, c_ulong, c_void_p

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import bench as harness  # noqa: E402
import window as xwin  # noqa: E402

SETTINGS = {**harness.SETTINGS, 'editor.cursorBlinking': 'solid'}
SAMPLE_LINES = [f'line {i} of the typing latency benchmark file' for i in range(200)]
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
xdamage.XDamageQueryExtension.argtypes = [c_void_p, POINTER(c_int), POINTER(c_int)]
xdamage.XDamageQueryExtension.restype = c_int
xdamage.XDamageCreate.argtypes = [c_void_p, c_ulong, c_int]
xdamage.XDamageCreate.restype = c_ulong
xdamage.XDamageSubtract.argtypes = [c_void_p, c_ulong, c_ulong, c_ulong]
xdamage.XDamageDestroy.argtypes = [c_void_p, c_ulong]


def log(msg):
    print(msg, file=sys.stderr, flush=True)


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


def write_sample(path):
    with open(path, 'w') as file:
        file.write('\n'.join(SAMPLE_LINES) + '\n')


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


def run_once(app, data_dir, env, args, scratch, round_index, warmup):
    sample = os.path.join(data_dir, 'sample.txt')
    marker = os.path.join(data_dir, 'first-call')
    cpu_log = os.path.join(data_dir, f'cpu-typing-{round_index}.log')
    app_log_path = os.path.join(scratch, 'logs', f'{app.name}-typing-{round_index}.log')
    os.makedirs(os.path.dirname(app_log_path), exist_ok=True)
    for path in (cpu_log, marker):
        if os.path.exists(path):
            os.remove(path)
    write_sample(sample)
    original = read_text(sample)

    harness.wait_for_quiet(args.max_load, args.load_wait)
    before = [window for window, _, _ in xwin.wide_windows()]
    cmd = app.command(data_dir, sample)
    app_env = app.environment(data_dir, env)
    app_env['BENCH_DATA'] = data_dir
    app_env['FOLDER'] = data_dir
    start = time.time()
    log_file = open(app_log_path, 'ab')
    proc = subprocess.Popen(cmd, env=app_env, stdin=subprocess.DEVNULL, stdout=log_file,
                            stderr=subprocess.STDOUT, start_new_session=True)
    sampler_proc = subprocess.Popen(
        [sys.executable, os.path.join(HERE, 'sampler.py'), 'watch', str(proc.pid), cpu_log, app_log_path],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    metrics = {'app': app.name, 'round': round_index}
    probe = None
    win_id = None
    try:
        found = xwin.wait_new(before, 60.0)
        if found is None:
            raise TimeoutError('no window in 60 s')
        shown, win_id = found
        harness.wait_ready(cpu_log, shown, start, 180.0)
        deadline = time.time() + 180.0
        while not read_text(marker).strip():
            if time.time() >= deadline:
                raise TimeoutError('test extension did not answer within 180 s')
            time.sleep(0.05)

        sampler_proc.send_signal(signal.SIGTERM)
        sampler_proc.communicate(timeout=20)
        sampler_proc = None

        probe = PaintProbe(os.environ['DISPLAY'], win_id)
        probe.drain(quiet=1.0, timeout=30.0)
        idle = probe.drain(quiet=0.5, timeout=5.0)
        # Some editors animate scrollbars/notifications after the first frame.
        if idle:
            probe.drain(quiet=1.0, timeout=15.0)

        latencies = []
        timeouts = 0
        for index in range(args.keys):
            probe.drain(quiet=0.08, timeout=2.0)
            symbol = ALPHABET[index % len(ALPHABET)]
            started = probe.tap(symbol)
            elapsed = probe.wait_damage(started)
            if elapsed is None:
                timeouts += 1
            else:
                latencies.append(elapsed * 1000.0)

        probe.chord('Control_L', 's')
        time.sleep(0.8)
        saved = read_text(sample) != original
        if not saved:
            raise RuntimeError('typed keys did not reach the buffer (Ctrl+S left the file unchanged)')
        if timeouts:
            raise RuntimeError(f'{timeouts} key press(es) produced no paint within 2 s')

        metrics.update({
            'keys': len(latencies),
            'timeouts': timeouts,
            'median_ms': round(statistics.median(latencies), 2) if latencies else None,
            'p95_ms': round(p95(latencies), 2) if latencies else None,
            'max_ms': round(max(latencies), 2) if latencies else None,
            'saved': int(saved),
        })
        metrics['_latencies'] = latencies
        return metrics
    except Exception as exc:  # noqa: BLE001 - report the failed run in the table
        metrics['error'] = f'{type(exc).__name__}: {exc}'
        metrics['_latencies'] = []
        log(f'  FAILED {app.name} typing round {round_index}: {metrics["error"]}')
        return metrics
    finally:
        if probe is not None:
            probe.close()
        if sampler_proc is not None and sampler_proc.poll() is None:
            sampler_proc.kill()
            try:
                sampler_proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass
        log_file.close()
        if win_id is not None:
            try:
                xwin.send_quit(win_id)
            except Exception:
                pass
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            harness.kill_group(proc)
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass


def summarize(rows, apps):
    summary = {}
    for app in apps:
        latencies = []
        run_medians = []
        errors = 0
        for row in rows:
            if row['app'] != app.name:
                continue
            latencies.extend(row.get('_latencies', []))
            if 'error' in row:
                errors += 1
            elif row.get('median_ms') is not None:
                run_medians.append(row['median_ms'])
        summary[app.name] = {
            'keys': len(latencies),
            'runs': len([r for r in rows if r['app'] == app.name and 'error' not in r]),
            'errors': errors,
            'median_ms': round(statistics.median(latencies), 2) if latencies else None,
            'p95_ms': round(p95(latencies), 2) if latencies else None,
            'max_ms': round(max(latencies), 2) if latencies else None,
            'run_median_min_ms': round(min(run_medians), 2) if run_medians else None,
            'run_median_max_ms': round(max(run_medians), 2) if run_medians else None,
        }
    return summary


def print_report(summary, apps):
    log('')
    header = '| Metric | ' + ' | '.join(app.name for app in apps) + ' |'
    log(header)
    log('|---|' + '|'.join('---:' for _ in apps) + '|')
    rows = [
        ('median_ms', 'Typing to first paint, median (ms)', 2),
        ('p95_ms', 'Typing to first paint, p95 (ms)', 2),
        ('max_ms', 'Typing to first paint, max (ms)', 2),
        ('run_median_min_ms', 'Run median, min (ms)', 2),
        ('run_median_max_ms', 'Run median, max (ms)', 2),
        ('keys', 'Key presses sampled', 0),
    ]
    for key, label, digits in rows:
        values = []
        for app in apps:
            value = summary[app.name].get(key)
            if value is None:
                values.append('—')
            elif isinstance(value, float):
                values.append(f'{value:.{digits}f}')
            else:
                values.append(str(value))
        log(f'| {label} | ' + ' | '.join(values) + ' |')
    log('')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--runs', type=int, default=3)
    parser.add_argument('--keys', type=int, default=30, help='key presses per run (default 30)')
    parser.add_argument('--warmup', type=int, default=1)
    parser.add_argument('--max-load', type=float, default=10.0)
    parser.add_argument('--load-wait', type=float, default=120.0)
    parser.add_argument('--seed', type=int, default=20261225)
    parser.add_argument('--apps', default='bucode,rscode,vscode')
    parser.add_argument('--out', default=os.path.join(HERE, 'results', 'typing-latest.tsv'))
    parser.add_argument('--no-xvfb', action='store_true',
                        help='use the existing $DISPLAY instead of a private Xvfb (opens windows on your live desktop)')
    parser.add_argument('--keep', action='store_true', help='keep the scratch dir and app logs')
    args = parser.parse_args()

    apps = harness.make_apps([name.strip() for name in args.apps.split(',') if name.strip()])
    xvfb = None
    if not args.no_xvfb:
        xvfb = harness.Xvfb()
        display = xvfb.start()
    else:
        display = os.environ.get('DISPLAY')
        if not display:
            sys.exit('typing: --no-xvfb needs DISPLAY')
    env = dict(os.environ)
    env['DISPLAY'] = display
    env['WAYLAND_DISPLAY'] = ''
    env['XDG_SESSION_TYPE'] = 'x11'
    os.environ['DISPLAY'] = display
    os.environ['WAYLAND_DISPLAY'] = ''
    os.environ['XDG_SESSION_TYPE'] = 'x11'

    scratch = tempfile.mkdtemp(prefix='bucode-typing-')
    os.makedirs(os.path.join(scratch, 'logs'), exist_ok=True)
    rows = []
    try:
        data_dirs = {}
        for app in apps:
            data_dirs[app.name] = harness.prepare_data_dir(
                app, os.path.join(scratch, app.name), settings=SETTINGS)
        rng = random.Random(args.seed)
        total = args.warmup + args.runs
        for index in range(total):
            warmup = index < args.warmup
            round_index = index - args.warmup + 1
            order = list(apps)
            rng.shuffle(order)
            for app in order:
                tag = 'warm-up' if warmup else f'round {round_index}/{args.runs}'
                log(f'{tag} · {app.name}')
                row = run_once(app, data_dirs[app.name], env, args, scratch,
                               0 if warmup else round_index, warmup)
                if 'error' in row:
                    log(f'  -> {row["error"]}')
                else:
                    log(f'  -> median {row["median_ms"]:.2f} ms  p95 {row["p95_ms"]:.2f} ms  '
                        f'max {row["max_ms"]:.2f} ms')
                if not warmup:
                    rows.append(row)
        summary = summarize(rows, apps)
        print_report(summary, apps)

        out = os.path.abspath(args.out)
        os.makedirs(os.path.dirname(out), exist_ok=True)
        columns = ['app', 'round', 'keys', 'timeouts', 'median_ms', 'p95_ms', 'max_ms', 'saved', 'error']
        tmp = out + '.tmp'
        with open(tmp, 'w') as file:
            file.write('\t'.join(columns) + '\n')
            for row in rows:
                file.write('\t'.join(str(row.get(col, '')) for col in columns) + '\n')
            file.write('\n# summary (all key presses pooled)\n')
            file.write('app\tmetric\tvalue\truns\terrors\n')
            for app in apps:
                entry = summary[app.name]
                for key in ('median_ms', 'p95_ms', 'max_ms', 'run_median_min_ms', 'run_median_max_ms', 'keys'):
                    if entry.get(key) is not None:
                        file.write(f'{app.name}\t{key}\t{entry[key]}\t{entry["runs"]}\t{entry["errors"]}\n')
        os.replace(tmp, out)
        meta = {
            'date': time.strftime('%Y-%m-%d %H:%M:%S %Z'),
            'display': f'Xvfb {display} 1600x1000x24' if xvfb else f'existing {display}',
            'runs': args.runs,
            'warmup': args.warmup,
            'keys_per_run': args.keys,
            'settings': SETTINGS,
            'configuration': 'matched: no bundled extensions, same test extension, plain-text file opened',
            'load_before_run': harness.load1(),
            'apps': {app.name: {'version': app.version, 'binary': app.binary, 'flags': app.flags}
                     for app in apps},
            'python': platform.python_version(),
        }
        with open(out.replace('.tsv', '.meta.json'), 'w') as file:
            json.dump(meta, file, indent=2)
        log(f'wrote {out}')
    finally:
        if xvfb is not None:
            xvfb.stop()
        if args.keep:
            log(f'kept scratch dir {scratch}')
        else:
            shutil.rmtree(scratch, ignore_errors=True)


if __name__ == '__main__':
    main()
