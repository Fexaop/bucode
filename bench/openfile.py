#!/usr/bin/env python3
"""Large-file open benchmark for bucode, rscode, VS Code and Zed on Linux.

Launches each editor directly on a synthetic Rust file (500 lines, ~1 MiB or
~5 MiB) on a private Xvfb display with the same matched profile as `bench.py`
(no bundled extensions; same test extension for the VS Code-family editors;
Zed runs clean because it has no VS Code extension API). Measures launch to
first window, CPU-settled ready, extension first answer, CPU at ready, process
tree memory, and quit time. Raw rows and per-scenario medians are written to
TSV; metadata goes to `<out>.meta.json`.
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

SCENARIOS = {
    'rust-500': 'rust',
    'rust-1m': 'rust-large',
    'rust-5m': 'rust-5m',
}


def log(msg):
    print(msg, file=sys.stderr, flush=True)


def run_once(app, data_dir, scenario, env, args, scratch, round_index):
    kind = SCENARIOS[scenario]
    suffix, content, sample_info = interactive.make_sample(kind)
    sample = os.path.join(data_dir, f'sample-{scenario}{suffix}')
    marker = os.path.join(data_dir, 'first-call')
    cpu_log = os.path.join(data_dir, f'cpu-open-{scenario}-{round_index}.log')
    app_log_path = os.path.join(scratch, 'logs', f'{app.name}-open-{scenario}-{round_index}.log')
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
    metrics = {
        'app': app.name,
        'scenario': scenario,
        'round': round_index,
        'sample_lines': sample_info['lines'],
        'sample_bytes': sample_info['bytes'],
    }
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
        ready_at, cpu_at_ready = harness.wait_ready(cpu_log, shown, start, args.ready_timeout)
        metrics['window_s'] = round(shown - start, 3)
        metrics['ready_s'] = round(ready_at - start, 3)
        metrics['cpu_s'] = round(cpu_at_ready, 3)
        if app.name != 'zed':
            deadline = time.time() + args.ready_timeout
            while not interactive.read_text(marker).strip():
                if time.time() >= deadline:
                    raise TimeoutError('test extension did not answer in time')
                time.sleep(0.05)
            metrics['extension_s'] = round(float(interactive.read_text(marker).strip()) - start, 3)

        sampler_proc.send_signal(signal.SIGTERM)
        out, err = sampler_proc.communicate(timeout=20)
        sampler_proc = None
        if err.strip():
            log(f'  sampler stderr ({app.name} r{round_index}): {err.strip()[:200]}')
        info = harness.parse_sampler_output(out)
        if info is None:
            raise RuntimeError(f'bad sampler output: {out[:200]!r}')
        pids = [pid for pid, _, _ in info['_processes_detail']]
        metrics.update({
            'peak_anonymous_mib': info['peak_anonymous_mib'],
            'peak_rss_mib': info['peak_rss_mib'],
            'process_peaks_rss_mib': info['process_peaks_rss_mib'],
            'pss_mib': info['pss_mib'],
            'anonymous_mib': info['anonymous_mib'],
            'rss_mib': info['rss_mib'],
            'watches': info['watches'],
            'max_load': info['max_load'],
            'processes': info['processes'],
            'exthost_pss_mib': info['exthost_pss_mib'],
            'exthost_processes': info['exthost_processes'],
            'agenthost_pss_mib': info['agenthost_pss_mib'],
            'agenthost_processes': info['agenthost_processes'],
        })
        metrics['threads'], metrics['fds'] = harness.read_tree_detail(pids)
        metrics['main_pss_mib'] = next(
            (pss for pid, pss, _ in info['_processes_detail'] if pid == proc.pid), 0)
        metrics['largest_process_pss_mib'] = max(
            (pss for _, pss, _ in info['_processes_detail']), default=0)

        quit_s = harness.quit_app(win_id, proc.pid, pids, timeout=30.0)
        if quit_s is None:
            harness.kill_group(proc)
            raise TimeoutError('did not quit in 30 s after WM_DELETE_WINDOW')
        metrics['quit_s'] = round(quit_s, 3)
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass
        return metrics
    except Exception as exc:  # noqa: BLE001 - report the failed run in the table
        metrics['error'] = f'{type(exc).__name__}: {exc}'
        log(f'  FAILED {app.name} open {scenario} round {round_index}: {metrics["error"]}')
        harness.kill_group(proc)
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass
        return metrics
    finally:
        if sampler_proc is not None and sampler_proc.poll() is None:
            sampler_proc.kill()
            try:
                sampler_proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass
        log_file.close()
        if win_id is not None and harness.alive(proc.pid):
            harness.kill_group(proc)
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass


COLUMNS = ['app', 'scenario', 'round', 'sample_lines', 'sample_bytes', 'window_s', 'ready_s',
           'extension_s', 'cpu_s', 'quit_s', 'peak_anonymous_mib', 'peak_rss_mib',
           'process_peaks_rss_mib', 'pss_mib', 'anonymous_mib', 'rss_mib', 'exthost_pss_mib',
           'exthost_processes', 'agenthost_pss_mib', 'agenthost_processes', 'processes', 'threads',
           'fds', 'main_pss_mib', 'largest_process_pss_mib', 'watches', 'max_load', 'error']

SUMMARY_KEYS = ['window_s', 'ready_s', 'extension_s', 'cpu_s', 'quit_s', 'peak_anonymous_mib',
                'peak_rss_mib', 'process_peaks_rss_mib', 'pss_mib', 'anonymous_mib', 'rss_mib',
                'exthost_pss_mib', 'processes', 'threads', 'fds', 'main_pss_mib',
                'largest_process_pss_mib']


def median(values):
    values = [v for v in values if isinstance(v, (int, float))]
    return statistics.median(values) if values else None


def summarize(rows, apps, scenarios):
    summary = {}
    for app in apps:
        for scenario in scenarios:
            mine = [r for r in rows if r['app'] == app.name and r['scenario'] == scenario]
            ok = [r for r in mine if 'error' not in r]
            entry = {'runs': len(ok), 'errors': len(mine) - len(ok)}
            for key in SUMMARY_KEYS:
                entry[key] = median([r.get(key) for r in ok])
            summary[(app.name, scenario)] = entry
    return summary


def fmt(value, digits=2):
    if value is None:
        return '—'
    if isinstance(value, float):
        return f'{value:.{digits}f}'
    return str(value)


def print_report(summary, apps, scenarios):
    row_specs = [
        ('window_s', 'First window (s)', 2),
        ('ready_s', 'Ready (s)', 2),
        ('extension_s', 'Extension first answer (s)', 2),
        ('cpu_s', 'CPU until ready (s)', 2),
        ('quit_s', 'Quit (s)', 2),
        ('peak_rss_mib', 'Peak RSS (MiB)', 0),
        ('peak_anonymous_mib', 'Peak anonymous (MiB)', 0),
        ('pss_mib', 'PSS at stop (MiB)', 0),
        ('processes', 'Processes', 0),
        ('threads', 'Threads', 0),
        ('fds', 'Open FDs', 0),
    ]
    for scenario in scenarios:
        log('')
        log(f'## {scenario}')
        log('| Metric | ' + ' | '.join(app.name for app in apps) + ' |')
        log('|---|' + '|'.join('---:' for _ in apps) + '|')
        for key, label, digits in row_specs:
            values = []
            for app in apps:
                entry = summary[(app.name, scenario)]
                v = entry.get(key)
                if key in ('processes', 'threads', 'fds') and v is not None:
                    values.append(str(int(v)))
                else:
                    values.append(fmt(v, digits))
            log(f'| {label} | ' + ' | '.join(values) + ' |')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--runs', type=int, default=2)
    parser.add_argument('--warmup', type=int, default=1)
    parser.add_argument('--scenarios', default='rust-500,rust-1m,rust-5m')
    parser.add_argument('--max-load', type=float, default=10.0)
    parser.add_argument('--load-wait', type=float, default=120.0)
    parser.add_argument('--ready-timeout', type=float, default=180.0)
    parser.add_argument('--seed', type=int, default=20261227)
    parser.add_argument('--apps', default='bucode,rscode,vscode,zed')
    parser.add_argument('--out', default=os.path.join(HERE, 'results', 'openfile-latest.tsv'))
    parser.add_argument('--no-xvfb', action='store_true')
    parser.add_argument('--keep', action='store_true')
    args = parser.parse_args()

    if args.runs < 1:
        sys.exit('openfile: --runs must be >= 1')
    if args.warmup < 0:
        sys.exit('openfile: --warmup must be >= 0')
    if args.ready_timeout <= 0:
        sys.exit('openfile: --ready-timeout must be > 0')
    scenarios = [s.strip() for s in args.scenarios.split(',') if s.strip()]
    if not scenarios:
        sys.exit(f'openfile: no scenarios selected; choose from {", ".join(SCENARIOS)}')
    unknown = [s for s in scenarios if s not in SCENARIOS]
    if unknown:
        sys.exit(f'openfile: unknown scenario(s): {", ".join(unknown)}; choose from {", ".join(SCENARIOS)}')
    apps = harness.make_apps([name.strip() for name in args.apps.split(',') if name.strip()])
    xvfb = None
    if not args.no_xvfb:
        xvfb = harness.Xvfb()
        display = xvfb.start()
    else:
        display = os.environ.get('DISPLAY')
        if not display:
            sys.exit('openfile: --no-xvfb needs DISPLAY')
    env = dict(os.environ)
    env['DISPLAY'] = display
    env['WAYLAND_DISPLAY'] = ''
    env['XDG_SESSION_TYPE'] = 'x11'
    os.environ['DISPLAY'] = display
    os.environ['WAYLAND_DISPLAY'] = ''
    os.environ['XDG_SESSION_TYPE'] = 'x11'

    scratch = tempfile.mkdtemp(prefix='bucode-openfile-')
    os.makedirs(os.path.join(scratch, 'logs'), exist_ok=True)
    rows = []
    sample_info = {}
    try:
        for scenario in scenarios:
            _, _, info = interactive.make_sample(SCENARIOS[scenario])
            sample_info[scenario] = info
        data_dirs = {}
        for app in apps:
            data_dirs[app.name] = harness.prepare_data_dir(
                app, os.path.join(scratch, app.name), settings=harness.SETTINGS)
        rng = random.Random(args.seed)
        for scenario in scenarios:
            log(f'=== {scenario} ({sample_info[scenario]["lines"]} lines, '
                f'{sample_info[scenario]["bytes"]} bytes) ===')
            total = args.warmup + args.runs
            for index in range(total):
                warmup = index < args.warmup
                round_index = index - args.warmup + 1
                order = list(apps)
                rng.shuffle(order)
                for app in order:
                    tag = 'warm-up' if warmup else f'round {round_index}/{args.runs}'
                    log(f'{scenario} · {tag} · {app.name}')
                    row = run_once(app, data_dirs[app.name], scenario, env, args, scratch,
                                   0 if warmup else round_index)
                    if 'error' in row:
                        log(f'  -> {row["error"]}')
                    else:
                        ext = (f' ext {row["extension_s"]:.2f}s'
                               if row.get('extension_s') is not None else '')
                        log('  -> window {window_s:.2f}s ready {ready_s:.2f}s{ext} '
                            'rss {peak_rss_mib:.0f} MiB quit {quit_s:.2f}s'
                            .format(**row, ext=ext))
                    if not warmup:
                        rows.append(row)

        summary = summarize(rows, apps, scenarios)
        print_report(summary, apps, scenarios)

        out = os.path.abspath(args.out)
        os.makedirs(os.path.dirname(out), exist_ok=True)
        tmp = out + '.tmp'
        with open(tmp, 'w') as file:
            file.write('\t'.join(COLUMNS) + '\n')
            for row in rows:
                file.write('\t'.join(str(row.get(col, '')) for col in COLUMNS) + '\n')
            file.write('\n# summary (medians per scenario)\n')
            file.write('app\tscenario\tmetric\tmedian\truns\terrors\n')
            for app in apps:
                for scenario in scenarios:
                    entry = summary[(app.name, scenario)]
                    for key in SUMMARY_KEYS:
                        if entry.get(key) is None:
                            continue
                        file.write(f'{app.name}\t{scenario}\t{key}\t{entry[key]}\t'
                                   f'{entry["runs"]}\t{entry["errors"]}\n')
        os.replace(tmp, out)
        meta = {
            'date': time.strftime('%Y-%m-%d %H:%M:%S %Z'),
            'display': f'Xvfb {display} 1600x1000x24' if xvfb else f'existing {display}',
            'runs': args.runs,
            'warmup': args.warmup,
            'scenarios': {name: sample_info[name] for name in scenarios},
            'settings': harness.SETTINGS,
            'configuration': 'matched: no bundled extensions, same test extension for bucode/rscode/VS Code; '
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
