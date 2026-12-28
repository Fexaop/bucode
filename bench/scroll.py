#!/usr/bin/env python3
"""Scroll-to-paint latency for bucode, rscode, VS Code and Zed on Linux.

Uses the same matched profile as `typing.py`, opens a 500-line Rust file on a
private Xvfb display, waits for startup to settle, moves the pointer into the
window and injects wheel-down button events through XTEST. The measured value
is the time from each wheel notch to the first XDamage event for the window.
The caret is solid, so a damage event is caused by the scroll repaint rather
than a blinking cursor.
"""
import argparse
import json
import os
import platform
import random
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import bench as harness  # noqa: E402
import interactive  # noqa: E402
import window as xwin  # noqa: E402

SETTINGS = {**harness.SETTINGS, 'editor.cursorBlinking': 'solid'}
SCROLLS = 30


def log(msg):
    print(msg, file=sys.stderr, flush=True)


def read_text(path):
    try:
        with open(path) as file:
            return file.read()
    except OSError:
        return ''


def run_once(app, data_dir, env, args, scratch, round_index):
    suffix, content, sample_info = interactive.make_sample('rust')
    sample = os.path.join(data_dir, 'scroll' + suffix)
    marker = os.path.join(data_dir, 'first-call')
    cpu_log = os.path.join(data_dir, f'cpu-scroll-{round_index}.log')
    app_log_path = os.path.join(scratch, 'logs', f'{app.name}-scroll-{round_index}.log')
    os.makedirs(os.path.dirname(app_log_path), exist_ok=True)
    for path in (cpu_log, marker):
        if os.path.exists(path):
            os.remove(path)
    with open(sample, 'w') as file:
        file.write(content)

    harness.wait_for_quiet(args.max_load, args.load_wait)
    before = [window for window, _, _ in xwin.wide_windows()]
    cmd = app.command(data_dir, sample)
    app_env = app.environment(data_dir, env)
    app_env['BENCH_DATA'] = data_dir
    app_env['FOLDER'] = data_dir
    start = time.time()
    log_file = open(app_log_path, 'ab')
    try:
        proc = subprocess.Popen(cmd, env=app_env, stdin=subprocess.DEVNULL, stdout=log_file,
                                stderr=subprocess.STDOUT, start_new_session=True)
    except Exception:
        log_file.close()
        raise
    sampler_proc = None
    metrics = {'app': app.name, 'round': round_index, 'sample_lines': sample_info['lines'],
               'sample_bytes': sample_info['bytes']}
    probe = None
    win_id = None
    try:
        sampler_proc = subprocess.Popen(
            [sys.executable, os.path.join(HERE, 'sampler.py'), 'watch', str(proc.pid), cpu_log, app_log_path],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        found = xwin.wait_new(before, 60.0)
        if found is None:
            raise TimeoutError('no window in 60 s')
        shown, win_id = found
        harness.wait_ready(cpu_log, shown, start, 180.0)
        if app.name != 'zed':
            deadline = time.time() + 180.0
            while not read_text(marker).strip():
                if time.time() >= deadline:
                    raise TimeoutError('test extension did not answer within 180 s')
                time.sleep(0.05)
        sampler_proc.send_signal(signal.SIGTERM)
        sampler_proc.communicate(timeout=20)
        sampler_proc = None

        probe = interactive.PaintProbe(os.environ['DISPLAY'], win_id)
        geometry = xwin.window_geometry(win_id) or (0, 0, 1600, 1000)
        probe.move(geometry[0] + geometry[2] // 2, geometry[1] + geometry[3] // 2)
        probe.drain(quiet=1.0, timeout=30.0)
        idle = probe.drain(quiet=0.5, timeout=5.0)
        if idle:
            probe.drain(quiet=1.0, timeout=15.0)

        latencies = []
        timeouts = 0
        for _ in range(args.scrolls):
            probe.drain(quiet=0.08, timeout=2.0)
            started = probe.wheel(5)
            elapsed = probe.wait_damage(started)
            if elapsed is None:
                timeouts += 1
            else:
                latencies.append(elapsed * 1000.0)
        if timeouts:
            raise RuntimeError(f'{timeouts} wheel event(s) produced no paint within 2 s')

        metrics.update({
            'scrolls': len(latencies),
            'timeouts': timeouts,
            'min_ms': round(min(latencies), 2) if latencies else None,
            'median_ms': round(statistics.median(latencies), 2) if latencies else None,
            'mean_ms': round(statistics.mean(latencies), 2) if latencies else None,
            'p90_ms': round(interactive.percentile(latencies, 0.90), 2) if latencies else None,
            'p95_ms': round(interactive.p95(latencies), 2) if latencies else None,
            'p99_ms': round(interactive.p99(latencies), 2) if latencies else None,
            'max_ms': round(max(latencies), 2) if latencies else None,
            'stdev_ms': round(statistics.stdev(latencies), 2) if len(latencies) > 1 else 0.0,
        })
        metrics['_latencies'] = latencies
        return metrics
    except Exception as exc:  # noqa: BLE001 - report the failed run in the table
        metrics['error'] = f'{type(exc).__name__}: {exc}'
        metrics['_latencies'] = []
        log(f'  FAILED {app.name} scroll round {round_index}: {metrics["error"]}')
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
            'scrolls': len(latencies),
            'runs': len([r for r in rows if r['app'] == app.name and 'error' not in r]),
            'errors': errors,
            'min_ms': round(min(latencies), 2) if latencies else None,
            'median_ms': round(statistics.median(latencies), 2) if latencies else None,
            'mean_ms': round(statistics.mean(latencies), 2) if latencies else None,
            'p90_ms': round(interactive.percentile(latencies, 0.90), 2) if latencies else None,
            'p95_ms': round(interactive.p95(latencies), 2) if latencies else None,
            'p99_ms': round(interactive.p99(latencies), 2) if latencies else None,
            'max_ms': round(max(latencies), 2) if latencies else None,
            'stdev_ms': round(statistics.stdev(latencies), 2) if len(latencies) > 1 else None,
            'run_median_min_ms': round(min(run_medians), 2) if run_medians else None,
            'run_median_max_ms': round(max(run_medians), 2) if run_medians else None,
        }
    return summary


def print_report(summary, apps):
    log('')
    log('| Metric | ' + ' | '.join(app.name for app in apps) + ' |')
    log('|---|' + '|'.join('---:' for _ in apps) + '|')
    rows = [
        ('median_ms', 'Scroll to first paint, median (ms)'),
        ('p90_ms', 'Scroll to first paint, p90 (ms)'),
        ('p95_ms', 'Scroll to first paint, p95 (ms)'),
        ('p99_ms', 'Scroll to first paint, p99 (ms)'),
        ('max_ms', 'Scroll to first paint, max (ms)'),
        ('min_ms', 'Scroll to first paint, min (ms)'),
        ('mean_ms', 'Scroll to first paint, mean (ms)'),
        ('scrolls', 'Wheel notches sampled'),
    ]
    for key, label in rows:
        values = []
        for app in apps:
            value = summary[app.name].get(key)
            if value is None:
                values.append('—')
            elif isinstance(value, float):
                values.append(f'{value:.2f}')
            else:
                values.append(str(value))
        log(f'| {label} | ' + ' | '.join(values) + ' |')
    log('')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--runs', type=int, default=3)
    parser.add_argument('--warmup', type=int, default=1)
    parser.add_argument('--scrolls', type=int, default=SCROLLS, help='wheel notches per run (default 30)')
    parser.add_argument('--max-load', type=float, default=10.0)
    parser.add_argument('--load-wait', type=float, default=120.0)
    parser.add_argument('--seed', type=int, default=20261227)
    parser.add_argument('--apps', default='bucode,rscode,vscode,zed')
    parser.add_argument('--out', default=os.path.join(HERE, 'results', 'scroll-latest.tsv'))
    parser.add_argument('--no-xvfb', action='store_true')
    parser.add_argument('--keep', action='store_true')
    args = parser.parse_args()

    if args.runs < 1:
        sys.exit('scroll: --runs must be >= 1')
    if args.warmup < 0:
        sys.exit('scroll: --warmup must be >= 0')
    if args.scrolls < 1:
        sys.exit('scroll: --scrolls must be >= 1')
    apps = harness.make_apps([name.strip() for name in args.apps.split(',') if name.strip()])
    xvfb = None
    if not args.no_xvfb:
        xvfb = harness.Xvfb()
        display = xvfb.start()
    else:
        display = os.environ.get('DISPLAY')
        if not display:
            sys.exit('scroll: --no-xvfb needs DISPLAY')
    env = dict(os.environ)
    env['DISPLAY'] = display
    env['WAYLAND_DISPLAY'] = ''
    env['XDG_SESSION_TYPE'] = 'x11'
    os.environ['DISPLAY'] = display
    os.environ['WAYLAND_DISPLAY'] = ''
    os.environ['XDG_SESSION_TYPE'] = 'x11'

    scratch = tempfile.mkdtemp(prefix='bucode-scroll-')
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
                               0 if warmup else round_index)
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
        columns = ['app', 'round', 'scrolls', 'timeouts', 'sample_lines', 'sample_bytes', 'min_ms',
                   'median_ms', 'mean_ms', 'p90_ms', 'p95_ms', 'p99_ms', 'max_ms', 'stdev_ms', 'error']
        tmp = out + '.tmp'
        with open(tmp, 'w') as file:
            file.write('\t'.join(columns) + '\n')
            for row in rows:
                file.write('\t'.join(str(row.get(col, '')) for col in columns) + '\n')
            file.write('\n# summary (all wheel notches pooled)\n')
            file.write('app\tmetric\tvalue\truns\terrors\n')
            for app in apps:
                entry = summary[app.name]
                for key in ('min_ms', 'median_ms', 'mean_ms', 'p90_ms', 'p95_ms', 'p99_ms', 'max_ms',
                            'stdev_ms', 'run_median_min_ms', 'run_median_max_ms', 'scrolls'):
                    if entry.get(key) is not None:
                        file.write(f'{app.name}\t{key}\t{entry[key]}\t{entry["runs"]}\t{entry["errors"]}\n')
        os.replace(tmp, out)
        meta = {
            'date': time.strftime('%Y-%m-%d %H:%M:%S %Z'),
            'display': f'Xvfb {display} 1600x1000x24' if xvfb else f'existing {display}',
            'runs': args.runs,
            'warmup': args.warmup,
            'scrolls_per_run': args.scrolls,
            'scenario': 'rust-500-lines',
            'settings': SETTINGS,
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
