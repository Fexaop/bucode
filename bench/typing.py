#!/usr/bin/env python3
"""Typing-to-paint latency for bucode, rscode, VS Code and Zed on Linux.

Uses the same matched profile as `bench.py` (no bundled extensions, same
settings and test extension, except Zed which cannot load VS Code extensions)
and a real X11 window on a private Xvfb display. Each editor opens a per-run
text file; after startup has settled, the script focuses the window, injects
lower-case keys through XTEST, and measures the time from the XTEST key press
to the first XDamage event for the window. The typed buffer is saved with
Ctrl+S and read back to prove the keys reached the document.

Scenarios:
  --scenario plain       200-line plain-text file (default)
  --scenario rust        500-line syntax-highlighted Rust file
  --scenario rust-large  ~1 MiB syntax-highlighted Rust file

    python3 bench/typing.py --runs 5 --keys 40 --out bench/results/typing.tsv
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


def log(msg):
    print(msg, file=sys.stderr, flush=True)


def run_once(app, data_dir, env, args, scratch, round_index):
    suffix, content, sample_info = interactive.make_sample(args.scenario)
    sample = os.path.join(data_dir, 'sample' + suffix)
    marker = os.path.join(data_dir, 'first-call')
    cpu_log = os.path.join(data_dir, f'cpu-typing-{round_index}.log')
    app_log_path = os.path.join(scratch, 'logs', f'{app.name}-typing-{round_index}.log')
    os.makedirs(os.path.dirname(app_log_path), exist_ok=True)
    for path in (cpu_log, marker):
        if os.path.exists(path):
            os.remove(path)
    with open(sample, 'w') as file:
        file.write(content)
    original = content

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
    metrics = {'app': app.name, 'round': round_index,
               'sample_lines': sample_info['lines'], 'sample_bytes': sample_info['bytes']}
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
            while not interactive.read_text(marker).strip():
                if time.time() >= deadline:
                    raise TimeoutError('test extension did not answer within 180 s')
                time.sleep(0.05)

        sampler_proc.send_signal(signal.SIGTERM)
        sampler_proc.communicate(timeout=20)
        sampler_proc = None

        probe = interactive.PaintProbe(os.environ['DISPLAY'], win_id)
        probe.drain(quiet=1.0, timeout=30.0)
        idle = probe.drain(quiet=0.5, timeout=5.0)
        # Some editors animate scrollbars/notifications after the first frame.
        if idle:
            probe.drain(quiet=1.0, timeout=15.0)

        latencies = []
        timeouts = 0
        for index in range(args.keys):
            probe.drain(quiet=0.08, timeout=2.0)
            symbol = interactive.ALPHABET[index % len(interactive.ALPHABET)]
            started = probe.tap(symbol)
            elapsed = probe.wait_damage(started)
            if elapsed is None:
                timeouts += 1
            else:
                latencies.append(elapsed * 1000.0)

        probe.chord('Control_L', 's')
        deadline = time.time() + 5.0
        saved = False
        while time.time() < deadline:
            if interactive.read_text(sample) != original:
                saved = True
                break
            time.sleep(0.05)
        if not saved:
            raise RuntimeError('typed keys did not reach the buffer (Ctrl+S left the file unchanged)')
        if timeouts:
            raise RuntimeError(f'{timeouts} key press(es) produced no paint within 2 s')

        metrics.update({
            'keys': len(latencies),
            'timeouts': timeouts,
            'min_ms': round(min(latencies), 2) if latencies else None,
            'median_ms': round(statistics.median(latencies), 2) if latencies else None,
            'mean_ms': round(statistics.mean(latencies), 2) if latencies else None,
            'p90_ms': round(interactive.percentile(latencies, 0.90), 2) if latencies else None,
            'p95_ms': round(interactive.p95(latencies), 2) if latencies else None,
            'p99_ms': round(interactive.p99(latencies), 2) if latencies else None,
            'max_ms': round(max(latencies), 2) if latencies else None,
            'stdev_ms': round(statistics.stdev(latencies), 2) if len(latencies) > 1 else 0.0,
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
        ('median_ms', 'Typing to first paint, median (ms)'),
        ('p90_ms', 'Typing to first paint, p90 (ms)'),
        ('p95_ms', 'Typing to first paint, p95 (ms)'),
        ('p99_ms', 'Typing to first paint, p99 (ms)'),
        ('max_ms', 'Typing to first paint, max (ms)'),
        ('min_ms', 'Typing to first paint, min (ms)'),
        ('mean_ms', 'Typing to first paint, mean (ms)'),
        ('run_median_min_ms', 'Run median, min (ms)'),
        ('run_median_max_ms', 'Run median, max (ms)'),
        ('keys', 'Key presses sampled'),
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
    parser.add_argument('--keys', type=int, default=30, help='key presses per run (default 30)')
    parser.add_argument('--warmup', type=int, default=1)
    parser.add_argument('--max-load', type=float, default=10.0)
    parser.add_argument('--load-wait', type=float, default=120.0)
    parser.add_argument('--seed', type=int, default=20261225)
    parser.add_argument('--scenario', choices=['plain', 'rust', 'rust-large'], default='plain',
                        help='sample file: 200-line plain text, 500-line Rust, or ~1 MiB Rust')
    parser.add_argument('--apps', default='bucode,rscode,vscode,zed')
    parser.add_argument('--out', default=os.path.join(HERE, 'results', 'typing-latest.tsv'))
    parser.add_argument('--no-xvfb', action='store_true',
                        help='use the existing $DISPLAY instead of a private Xvfb (opens windows on your live desktop)')
    parser.add_argument('--keep', action='store_true', help='keep the scratch dir and app logs')
    args = parser.parse_args()

    if args.runs < 1:
        sys.exit('typing: --runs must be >= 1')
    if args.warmup < 0:
        sys.exit('typing: --warmup must be >= 0')
    if args.keys < 1:
        sys.exit('typing: --keys must be >= 1')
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
        columns = ['app', 'round', 'keys', 'timeouts', 'sample_lines', 'sample_bytes', 'min_ms',
                   'median_ms', 'mean_ms', 'p90_ms', 'p95_ms', 'p99_ms', 'max_ms', 'stdev_ms',
                   'saved', 'error']
        tmp = out + '.tmp'
        with open(tmp, 'w') as file:
            file.write('\t'.join(columns) + '\n')
            for row in rows:
                file.write('\t'.join(str(row.get(col, '')) for col in columns) + '\n')
            file.write('\n# summary (all key presses pooled)\n')
            file.write('app\tmetric\tvalue\truns\terrors\n')
            for app in apps:
                entry = summary[app.name]
                for key in ('min_ms', 'median_ms', 'mean_ms', 'p90_ms', 'p95_ms', 'p99_ms', 'max_ms',
                            'stdev_ms', 'run_median_min_ms', 'run_median_max_ms', 'keys'):
                    if entry.get(key) is not None:
                        file.write(f'{app.name}\t{key}\t{entry[key]}\t{entry["runs"]}\t{entry["errors"]}\n')
        os.replace(tmp, out)
        meta = {
            'date': time.strftime('%Y-%m-%d %H:%M:%S %Z'),
            'display': f'Xvfb {display} 1600x1000x24' if xvfb else f'existing {display}',
            'runs': args.runs,
            'warmup': args.warmup,
            'keys_per_run': args.keys,
            'scenario': args.scenario,
            'settings': SETTINGS,
            'configuration': 'matched: no bundled extensions, same test extension, sample file opened; '
                             'Zed has no VS Code extension API so it runs clean without the fixture',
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
