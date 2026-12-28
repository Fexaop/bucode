#!/usr/bin/env python3
"""Benchmark bucode against rscode, VS Code and Zed on Linux, using rscode's definitions.

Apples to apples: no editor loads bundled extensions (VS Code gets an empty
built-in extensions dir; rscode keeps only the two theme packages it needs to
start), and all VS Code-family editors get the same user settings, the same
workspace and the same test extension (bench/fixtures/extensions/bench-first-call)
installed and activated at launch. The extension host therefore runs in every
VS Code-family editor, and its first answer from the main thread is timed.
Zed does not implement the VS Code extension API, so it runs with a clean
profile and no test extension; its extension time is n/a and its extension-host
memory is 0. VS Code 1.150's built-in agent host (copilot-runtime) cannot be
turned off with flags or settings; it is included in the totals and reported
separately.

Metrics (rscode docs/performance.md, "Whole app, measured from outside"):
  window_s     launch -> first on-screen window wider than 400 px
  ready_s      launch -> start of the first 2 s after the window with the process tree
               using under 10% of a core in each 0.5 s
  extension_s  launch -> first answer the test extension gets from the main thread
  cpu_s        CPU time of the process tree at ready (including exited children)
  idle_pct     CPU of the tree from IDLE_FROM s after launch over IDLE_SECONDS
  quit_s       WM_DELETE_WINDOW to the window -> every process of the tree is gone
  memory       peak anonymous/RSS of the tree, sum of per-process peaks, and PSS,
               anonymous and RSS of the tree at the end of the idle window (MiB)
  processes    processes in the tree at the end of the idle window
  exthost      PSS of extension-host processes at the end of the idle window (MiB)
  agenthost    PSS of VS Code's built-in agent-host processes at the end of the idle
               window (MiB; 0 for bucode, rscode and Zed)
  threads/fds  threads and open file descriptors in the tree at the end of the idle window
  pss detail   main process PSS and largest single-process PSS at the end of the idle window

All editors open the same folder, each with its own user-data dir, warm
file cache, one warm-up run not counted, randomised order per round. Windows
open on a private Xvfb display, never on the live desktop.

    python3 bench/bench.py --folder <dir> --runs 6 --long-runs 3

Environment: BUCODE, RSCODE, VSCODE, ZED override the editor binaries.
"""
import argparse
import hashlib
import json
import os
import platform
import random
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import sampler  # noqa: E402
import window as xwin  # noqa: E402

SETTINGS = {"chat.disableAIFeatures": True}
FIXTURE = os.path.join(HERE, 'fixtures', 'extensions', 'bench-first-call')
# rscode refuses to open a window when its default colour or icon theme is
# missing; these two packages only contribute themes and have no activation code.
RSCODE_THEME_PACKAGES = ('theme-defaults', 'theme-seti')
REPO = os.path.dirname(HERE)
DEFAULT_BUCODE = os.path.join(REPO, 'target', 'release', 'bucode')
DEFAULT_RSCODE = '/tmp/rscode-release/RSCode-linux-x64/rscode'
DEFAULT_VSCODE = '/usr/share/code/code'
DEFAULT_ZED = '/usr/lib/zed/zed-editor'


def log(msg):
    print(msg, file=sys.stderr, flush=True)


def file_sha256(path):
    """Hash a benchmark binary so results identify the exact build."""
    digest = hashlib.sha256()
    try:
        with open(path, 'rb') as file:
            for chunk in iter(lambda: file.read(1024 * 1024), b''):
                digest.update(chunk)
    except OSError:
        return ''
    return digest.hexdigest()


def meta_path(out):
    """Derive the metadata path without corrupting paths containing .tsv."""
    return os.path.splitext(out)[0] + '.meta.json'


def build_app_meta(apps):
    """Metadata identifying every editor binary used by a benchmark run."""
    return {
        app.name: {
            'version': app.version,
            'binary': app.binary,
            'flags': app.flags,
            'sha256': file_sha256(app.binary),
        }
        for app in apps
    }


def read_text(path):
    try:
        with open(path) as file:
            return file.read()
    except OSError:
        return ''


def proc_stat_state(pid):
    text = read_text(f'/proc/{pid}/stat')
    if not text:
        return None
    try:
        return text[text.rindex(')') + 2:].split()[0]
    except (ValueError, IndexError):
        return None


def alive(pid):
    state = proc_stat_state(pid)
    return state is not None and state != 'Z'


def load1():
    try:
        with open('/proc/loadavg') as file:
            return float(file.read().split()[0])
    except OSError:
        return 0.0


def wait_for_quiet(max_load, max_wait):
    waited = 0
    while True:
        load = load1()
        if load < max_load or waited >= max_wait:
            if load >= max_load:
                log(f'bench: load is {load:.2f} after waiting {max_wait}s; measuring anyway')
            return load
        time.sleep(5)
        waited += 5


def cpu_samples(cpu_log):
    lines = read_text(cpu_log).split('\n')[:-1]
    out = []
    for line in lines:
        parts = line.split()
        if len(parts) == 2:
            try:
                out.append((float(parts[0]), float(parts[1])))
            except ValueError:
                pass
    return out


def latest_cpu(cpu_log):
    samples = cpu_samples(cpu_log)
    return samples[-1] if samples else None


def wait_ready(cpu_log, shown, start, timeout):
    deadline = time.time() + timeout
    while time.time() < deadline:
        quiet = sampler.ready(cpu_samples(cpu_log), shown)
        if quiet is not None:
            return quiet
        time.sleep(0.2)
    raise TimeoutError(f'cpu did not settle within {timeout}s')


def wait_extension_answer(marker, start, timeout):
    """Wait for the fixture's timestamp file and return launch-to-answer seconds."""
    deadline = time.time() + timeout
    while True:
        text = read_text(marker).strip()
        if text:
            try:
                return round(float(text) - start, 3)
            except ValueError:
                pass
        if time.time() >= deadline:
            raise TimeoutError(f'test extension did not answer within {timeout:g} s')
        time.sleep(0.05)


def parse_sampler_output(text):
    lines = [line for line in text.splitlines() if line.strip()]
    if not lines:
        return None
    head = lines[0].split()
    if len(head) != 15:
        return None
    keys = ['peak_anonymous_mib', 'peak_rss_mib', 'process_peaks_rss_mib', 'pss_mib', 'anonymous_mib',
            'rss_mib', 'swap_mib', 'watches', 'max_user_watches', 'max_load', 'processes',
            'exthost_pss_mib', 'exthost_processes', 'agenthost_pss_mib', 'agenthost_processes']
    try:
        info = {key: (float(v) if key == 'max_load' else int(v)) for key, v in zip(keys, head)}
    except ValueError:
        return None
    procs = []
    for line in lines[1:]:
        parts = line.split(' ', 2)
        if len(parts) >= 2:
            try:
                procs.append((int(parts[0]), int(parts[1]), parts[2] if len(parts) > 2 else ''))
            except ValueError:
                pass
    info['_processes_detail'] = procs
    return info


def kill_group(proc):
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError, OSError):
        try:
            proc.kill()
        except OSError:
            pass


def start_sampler(cpu_log, app_log_path):
    """Start the sampler and wait until it is ready for the app's pid."""
    proc = subprocess.Popen(
        [sys.executable, os.path.join(HERE, 'sampler.py'), 'watch', '-', cpu_log, app_log_path],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    ready = proc.stdout.readline().strip()
    if ready != 'ready':
        err = proc.stderr.read().strip()
        proc.kill()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass
        raise RuntimeError(f'sampler did not start: {ready or err[:200]!r}')
    return proc


def launch_app(cmd, app_env, app_log_path, cpu_log):
    """Launch an app with an already-running sampler attached to its root pid."""
    os.makedirs(os.path.dirname(app_log_path), exist_ok=True)
    log_file = open(app_log_path, 'ab')
    sampler_proc = start_sampler(cpu_log, app_log_path)
    try:
        start = time.time()
        proc = subprocess.Popen(cmd, env=app_env, stdin=subprocess.DEVNULL, stdout=log_file,
                                stderr=subprocess.STDOUT, start_new_session=True)
        sampler_proc.stdin.write(f'{proc.pid}\n')
        sampler_proc.stdin.flush()
        return proc, sampler_proc, log_file, start
    except Exception:
        if sampler_proc.poll() is None:
            sampler_proc.kill()
            try:
                sampler_proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass
        log_file.close()
        raise


def quit_app(win_id, root_pid, pids, timeout=30.0):
    """Send WM_DELETE_WINDOW and wait until every tracked process is gone."""
    tracked = set(pids) | {root_pid}
    started = time.time()
    xwin.send_quit(win_id)
    deadline = started + timeout
    next_scan = started
    while True:
        if not any(alive(pid) for pid in tracked):
            return time.time() - started
        now = time.time()
        if now >= deadline:
            return None
        if now >= next_scan:
            # Catch children spawned after the snapshot; rescanning all of
            # /proc every 50 ms while polling pids every 5 ms keeps the floor
            # of this measurement around 5 ms instead of ~65 ms.
            listed = sampler.list_processes()
            members = sampler.grow({key for key in listed if key[0] == root_pid}, listed)
            tracked |= {pid for pid, _ in members}
            next_scan = now + 0.05
        time.sleep(0.005)


def apply_exthost_log_pid(metrics, app_log_path, process_details):
    """Recover VS Code's extension-host pid from the line it logs on exit.

    Electron overwrites /proc/<pid>/cmdline on Linux, so the command-line
    matcher in sampler.py cannot identify the extension host; the main log
    prints its pid only when it exits, after the sampler has finished.
    """
    found = re.findall(r'Extension host with pid (\d+)', read_text(app_log_path))
    if not found:
        return
    target = int(found[-1])
    for pid, pss, _ in process_details:
        if pid == target:
            metrics['exthost_pss_mib'] = pss
            metrics['exthost_processes'] = 1
            return


def shutdown_app(proc, pids=(), win_id=None, timeout=10.0):
    """Ask the app to quit, wait for its tree, then force-kill leftovers."""
    tracked = set(pids) | {proc.pid}
    if win_id is not None:
        try:
            xwin.send_quit(win_id)
        except Exception:
            pass
    deadline = time.time() + timeout
    next_scan = time.time()
    while True:
        if not any(alive(pid) for pid in tracked):
            break
        now = time.time()
        if now >= deadline:
            break
        if now >= next_scan:
            listed = sampler.list_processes()
            members = sampler.grow({key for key in listed if key[0] == proc.pid}, listed)
            tracked |= {pid for pid, _ in members}
            next_scan = now + 0.05
        time.sleep(0.005)
    leftover = [pid for pid in tracked if alive(pid)]
    if leftover:
        if alive(proc.pid):
            kill_group(proc)
        for pid in leftover:
            if pid != proc.pid and alive(pid):
                try:
                    os.kill(pid, signal.SIGKILL)
                except OSError:
                    pass
    try:
        proc.wait(timeout=2)
    except subprocess.TimeoutExpired:
        kill_group(proc)
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass


class App:
    def __init__(self, name, binary, version, flags):
        self.name = name
        self.binary = binary
        self.version = version
        self.flags = flags

    def command(self, data_dir, folder):
        if self.name == 'bucode':
            return [self.binary, folder]
        if self.name == 'zed':
            return [self.binary, '--user-data-dir', f'{data_dir}/user-data', folder]
        cmd = [self.binary, *self.flags]
        if self.name == 'vscode':
            cmd += ['--builtin-extensions-dir', f'{data_dir}/builtin-extensions',
                    '--shared-data-dir', f'{data_dir}/shared-data']
        cmd += ['--disable-workspace-trust', '--user-data-dir', f'{data_dir}/user-data',
                '--extensions-dir', f'{data_dir}/user-data/extensions', folder]
        return cmd

    def environment(self, data_dir, base):
        env = dict(base)
        # Never inherit an editor's IPC/extension environment when a benchmark
        # is launched from inside an editor terminal.
        for key in list(env):
            if key == 'VSCODE_EXTENSIONS' or key.startswith((
                'VSCODE_IPC_', 'VSCODE_CWD', 'VSCODE_AMD_ENTRYPOINT', 'VSCODE_NLS_CONFIG',
                'VSCODE_CODE_CACHE_PATH', 'VSCODE_PID', 'VSCODE_HANDLES_',
            )) or key == 'ELECTRON_RUN_AS_NODE':
                env.pop(key, None)
        # Isolate config, data, caches and state for every editor, not only
        # bucode/Zed: bucode discovers ~/.vscode/extensions through HOME, and
        # rscode/VS Code must not pick up host caches or personal extensions.
        env['HOME'] = f'{data_dir}/home'
        env['XDG_CONFIG_HOME'] = f'{data_dir}/config'
        env['XDG_DATA_HOME'] = f'{data_dir}/data'
        env['XDG_CACHE_HOME'] = f'{data_dir}/cache'
        env['XDG_STATE_HOME'] = f'{data_dir}/state'
        env['ELECTRON_OZONE_PLATFORM_HINT'] = 'x11'
        if self.name == 'bucode':
            env['BUCODE_CONFIG_DIR'] = f'{data_dir}/user-data'
        elif self.name == 'rscode':
            env['VSCODE_GPUI_EXTENSIONS'] = f'{data_dir}/builtin-extensions'
        return env


def prepare_data_dir(app, data, settings=None):
    """Create the matched profile and extension dirs for one editor."""
    user_data = os.path.join(data, 'user-data')
    extensions = os.path.join(user_data, 'extensions')
    builtins = os.path.join(data, 'builtin-extensions')
    os.makedirs(os.path.join(user_data, 'User'), exist_ok=True)
    os.makedirs(extensions, exist_ok=True)
    os.makedirs(builtins, exist_ok=True)
    os.makedirs(os.path.join(data, 'shared-data'), exist_ok=True)
    for sub in ('home', 'config', 'data', 'cache', 'state'):
        os.makedirs(os.path.join(data, sub), exist_ok=True)
    with open(os.path.join(user_data, 'User', 'settings.json'), 'w') as file:
        json.dump(SETTINGS if settings is None else settings, file)
    if app.name == 'zed':
        # Zed is not a VS Code extension host and ignores VS Code settings.
        # With --user-data-dir, Zed reads config from <user-data-dir>/config.
        # Disable AI, telemetry, auto-update and extension auto-install for a
        # quiet, matched "no extensions" profile; map the benchmark's
        # solid-caret setting to Zed's own key and pre-trust workspaces so the
        # first-run restricted-mode prompt does not block the editor.
        os.makedirs(os.path.join(user_data, 'config'), exist_ok=True)
        zed_settings = {
            'disable_ai': True,
            'auto_update': False,
            'telemetry': {'diagnostics': False, 'metrics': False},
            'auto_install_extensions': {'html': False},
            'suggest_extensions': False,
            'session': {'trust_all_worktrees': True},
            'title_bar': {'show_onboarding_banner': False},
        }
        if settings and 'editor.cursorBlinking' in settings:
            zed_settings['cursor_blink'] = False
        with open(os.path.join(user_data, 'config', 'settings.json'), 'w') as file:
            json.dump(zed_settings, file)
        return data
    shutil.copytree(FIXTURE, os.path.join(extensions, 'bench-first-call'))
    if app.name == 'rscode':
        source = os.path.join(os.path.dirname(app.binary), 'resources', 'app', 'extensions')
        for name in RSCODE_THEME_PACKAGES:
            src = os.path.join(source, name)
            if not os.path.isdir(src):
                sys.exit(f'bench: rscode is missing built-in theme package {src}')
            shutil.copytree(src, os.path.join(builtins, name))
    return data


def detect_version(binary):
    # VS Code's Electron binary does not answer --version; its product.json does.
    # (rscode ships a product.json too, but keeps a longer version in --version.)
    product = os.path.join(os.path.dirname(binary), 'resources', 'app', 'product.json')
    if os.path.basename(binary) in ('code', 'code-insiders') and os.path.isfile(product):
        try:
            with open(product) as file:
                return json.load(file).get('version', 'unknown')
        except (OSError, ValueError):
            pass
    if os.path.basename(binary).startswith('zed-editor'):
        cli = shutil.which('zeditor') or shutil.which('zed')
        if cli:
            try:
                out = subprocess.run([cli, '--version'], capture_output=True, text=True, timeout=10).stdout
                found = re.search(r'Zed\s+([0-9][^\s–-]*)', out)
                if found:
                    return found.group(1)
            except (OSError, subprocess.TimeoutExpired):
                pass
    try:
        out = subprocess.run([binary, '--version'], capture_output=True, text=True, timeout=10).stdout
    except (OSError, subprocess.TimeoutExpired):
        return 'unknown'
    lines = [line.strip() for line in out.splitlines() if line.strip()]
    return lines[0] if lines else 'unknown'


def make_apps(selected):
    env = os.environ
    specs = {
        'bucode': (env.get('BUCODE', DEFAULT_BUCODE), []),
        'rscode': (env.get('RSCODE', DEFAULT_RSCODE), []),
        'vscode': (env.get('VSCODE', DEFAULT_VSCODE), [
            '--no-sandbox', '--disable-dev-shm-usage',
            '--disable-extension', 'GitHub.copilot-chat',
        ]),
        'zed': (env.get('ZED', DEFAULT_ZED), []),
    }
    if not os.path.isdir(FIXTURE):
        sys.exit(f'bench: missing test extension: {FIXTURE}')
    if not selected:
        sys.exit(f'bench: no apps selected; choose from {", ".join(specs)}')
    apps = []
    seen = set()
    for name in selected:
        if name not in specs:
            sys.exit(f'bench: unknown app {name!r}; choose from {", ".join(specs)}')
        if name in seen:
            sys.exit(f'bench: duplicate app {name!r}')
        seen.add(name)
        binary, flags = specs[name]
        if not os.path.isfile(binary) or not os.access(binary, os.X_OK):
            sys.exit(f'bench: missing executable for {name}: {binary} (set {name.upper()})')
        apps.append(App(name, binary, detect_version(binary), flags))
    return apps


class Xvfb:
    def __init__(self):
        self.proc = None
        self.display = None

    def start(self):
        number = None
        for n in range(90, 130):
            if not os.path.exists(f'/tmp/.X11-unix/X{n}') and not os.path.exists(f'/tmp/.X{n}-lock'):
                number = n
                break
        if number is None:
            sys.exit('bench: no free X display number between :90 and :129')
        self.proc = subprocess.Popen(
            ['Xvfb', f':{number}', '-screen', '0', '1600x1000x24', '-nolisten', 'tcp'],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 5
        while time.time() < deadline:
            if self.proc.poll() is not None:
                self.proc = None
                sys.exit('bench: Xvfb exited during startup')
            if os.path.exists(f'/tmp/.X11-unix/X{number}'):
                self.display = f':{number}'
                return self.display
            time.sleep(0.05)
        self.stop()
        sys.exit('bench: Xvfb did not create its socket in 5 s')

    def stop(self):
        proc = self.proc
        self.proc = None
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                proc.kill()
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    pass


def read_tree_detail(pids):
    """Threads, open FDs and per-process memory details from /proc."""
    threads = fds = 0
    for pid in pids:
        try:
            threads += len(os.listdir(f'/proc/{pid}/task'))
        except OSError:
            pass
        try:
            fds += len(os.listdir(f'/proc/{pid}/fd'))
        except OSError:
            pass
    return threads, fds


def run_once(app, data_dir, folder, env, long_run, args, scratch, round_index):
    cpu_log = os.path.join(data_dir, f'cpu-{round_index}.log')
    app_log_path = os.path.join(scratch, 'logs', f'{app.name}-{round_index}.log')
    os.makedirs(os.path.dirname(app_log_path), exist_ok=True)
    for path in (cpu_log,):
        if os.path.exists(path):
            os.remove(path)

    wait_for_quiet(args.max_load, args.load_wait)
    before = [w for w, _, _ in xwin.wide_windows()]
    cmd = app.command(data_dir, folder)
    app_env = app.environment(data_dir, env)
    app_env['BENCH_DATA'] = data_dir
    app_env['FOLDER'] = folder
    marker = os.path.join(data_dir, 'first-call')
    if os.path.exists(marker):
        os.remove(marker)
    proc, sampler_proc, log_file, start = launch_app(cmd, app_env, app_log_path, cpu_log)
    metrics = {'app': app.name, 'round': round_index, 'long': int(long_run)}
    win_id = None
    try:
        found = xwin.wait_new(before, 60.0)
        if found is None:
            raise TimeoutError('no window in 60 s')
        shown, win_id = found
        ready_at, cpu_at_ready = wait_ready(cpu_log, shown, start, 180.0)
        metrics['window_s'] = round(shown - start, 3)
        metrics['ready_s'] = round(ready_at - start, 3)
        metrics['cpu_s'] = round(cpu_at_ready, 3)
        if app.name != 'zed':
            metrics['extension_s'] = wait_extension_answer(marker, start, 180.0)
        if long_run:
            target = start + args.idle_from
            while time.time() < target:
                time.sleep(min(0.25, max(0.0, target - time.time())))
            s0 = latest_cpu(cpu_log)
            time.sleep(args.idle_seconds)
            s1 = latest_cpu(cpu_log)
            if s0 is None or s1 is None or s1[0] <= s0[0]:
                raise RuntimeError('no CPU samples around the idle window')
            metrics['idle_pct'] = round((s1[1] - s0[1]) / (s1[0] - s0[0]) * 100.0, 2)

        sampler_proc.send_signal(signal.SIGTERM)
        out, err = sampler_proc.communicate(timeout=20)
        sampler_proc = None
        if err.strip():
            log(f'  sampler stderr ({app.name} r{round_index}): {err.strip()[:200]}')
        info = parse_sampler_output(out)
        if info is None:
            raise RuntimeError(f'bad sampler output: {out[:200]!r}')
        pids = [pid for pid, _, _ in info['_processes_detail']]
        if long_run:
            for key in ('peak_anonymous_mib', 'peak_rss_mib', 'process_peaks_rss_mib', 'pss_mib',
                        'anonymous_mib', 'rss_mib', 'swap_mib', 'watches', 'max_load', 'processes',
                        'exthost_pss_mib', 'exthost_processes', 'agenthost_pss_mib', 'agenthost_processes'):
                metrics[key] = info[key]
            metrics['threads'], metrics['fds'] = read_tree_detail(pids)
            process_pss = [pss for _, pss, _ in info['_processes_detail']]
            metrics['main_pss_mib'] = next(
                (pss for pid, pss, _ in info['_processes_detail'] if pid == proc.pid), 0)
            metrics['largest_process_pss_mib'] = max(process_pss, default=0)
            with open(os.path.join(scratch, 'logs', f'{app.name}-{round_index}.procs'), 'w') as file:
                for pid, pss, cmdline in sorted(info['_processes_detail'], key=lambda v: -v[1]):
                    file.write(f'{pid}\t{pss}\t{cmdline}\n')
        else:
            metrics['max_load'] = info['max_load']

        quit_s = quit_app(win_id, proc.pid, pids, timeout=30.0)
        if quit_s is None:
            kill_group(proc)
            raise TimeoutError('did not quit in 30 s after WM_DELETE_WINDOW')
        metrics['quit_s'] = round(quit_s, 3)
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass
        if long_run and app.name == 'vscode':
            apply_exthost_log_pid(metrics, app_log_path, info['_processes_detail'])
        return metrics
    except Exception as exc:  # noqa: BLE001 - benchmark harness reports the failure
        metrics['error'] = f'{type(exc).__name__}: {exc}'
        log(f'  FAILED {app.name} round {round_index}: {metrics["error"]}')
        kill_group(proc)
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
        if win_id is not None and alive(proc.pid):
            kill_group(proc)
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass


COLUMNS = ['app', 'round', 'long', 'window_s', 'ready_s', 'extension_s', 'cpu_s', 'idle_pct', 'quit_s',
           'peak_anonymous_mib', 'peak_rss_mib', 'process_peaks_rss_mib', 'pss_mib', 'anonymous_mib',
           'rss_mib', 'exthost_pss_mib', 'exthost_processes', 'agenthost_pss_mib',
           'agenthost_processes', 'processes', 'threads', 'fds', 'main_pss_mib',
           'largest_process_pss_mib', 'watches', 'max_load', 'swap_mib', 'error']

MEDIAN_COLUMNS_ALL = ['window_s', 'ready_s', 'extension_s', 'cpu_s', 'quit_s']
MEDIAN_COLUMNS_LONG = ['idle_pct', 'peak_anonymous_mib', 'peak_rss_mib', 'process_peaks_rss_mib',
                       'pss_mib', 'anonymous_mib', 'rss_mib', 'exthost_pss_mib', 'exthost_processes',
                       'agenthost_pss_mib', 'agenthost_processes', 'core_pss_mib',
                       'processes', 'threads', 'fds', 'main_pss_mib', 'largest_process_pss_mib',
                       'watches', 'swap_mib', 'max_load']


def median(values):
    values = [v for v in values if isinstance(v, (int, float))]
    if not values:
        return None
    return statistics.median(values)


def summarize(rows, apps):
    summary = {}
    for app in apps:
        mine = [r for r in rows if r['app'] == app.name and 'error' not in r]
        longs = [r for r in mine if r.get('long')]
        entry = {'runs': len(mine), 'long_runs': len(longs)}
        for key in MEDIAN_COLUMNS_ALL:
            entry[key] = median([r.get(key) for r in mine])
        for key in MEDIAN_COLUMNS_LONG:
            entry[key] = median([r.get(key) for r in longs])
        if longs:
            entry['core_pss_mib'] = median([
                (r.get('pss_mib') or 0) - (r.get('agenthost_pss_mib') or 0) for r in longs
            ])
        summary[app.name] = entry
    return summary


def fmt(value, digits=2):
    if value is None:
        return '—'
    if isinstance(value, float):
        return f'{value:.{digits}f}'
    return str(value)


def print_report(summary, apps, meta):
    log('')
    log(f"Benchmark: {meta['date']} · {meta['cpu_model']} · {meta['cores']} cores · "
        f"{meta['mem_gib']:.1f} GiB · kernel {meta['kernel']} · load {meta['load_before_run']:.2f}")
    for app in apps:
        log(f'  {app.name}: {app.version} ({app.binary})')
    log('')
    rows = [
        ('window_s', 'First window (s)', 2),
        ('ready_s', 'Ready (s)', 2),
        ('extension_s', 'Extension first answer (s)', 2),
        ('cpu_s', 'CPU until ready (s)', 2),
        ('quit_s', 'Quit (s)', 2),
        ('idle_pct', 'Idle CPU (% of a core)', 1),
        ('peak_anonymous_mib', 'Peak anonymous memory (MiB)', 0),
        ('peak_rss_mib', 'Peak RSS (MiB)', 0),
        ('process_peaks_rss_mib', "Sum of processes' peak RSS (MiB)", 0),
        ('pss_mib', 'PSS at idle (MiB)', 0),
        ('agenthost_pss_mib', 'Agent host PSS (MiB)', 0),
        ('core_pss_mib', 'PSS at idle excluding agent host (MiB)', 0),
        ('anonymous_mib', 'Anonymous at idle (MiB)', 0),
        ('rss_mib', 'RSS at idle (MiB)', 0),
        ('main_pss_mib', 'Main process PSS (MiB)', 0),
        ('largest_process_pss_mib', 'Largest process PSS (MiB)', 0),
        ('exthost_pss_mib', 'Extension host PSS (MiB)', 0),
        ('processes', 'Processes at idle', 0),
        ('threads', 'Threads at idle', 0),
        ('fds', 'Open file descriptors at idle', 0),
    ]
    header = '| Metric | ' + ' | '.join(app.name for app in apps) + ' |'
    sep = '|---|' + '|'.join('---:' for _ in apps) + '|'
    log(header)
    log(sep)
    for key, label, digits in rows:
        values = []
        for app in apps:
            entry = summary[app.name]
            v = entry.get(key)
            if key == 'processes':
                values.append('—' if v is None else str(int(v)))
            else:
                values.append(fmt(v, digits))
        log(f'| {label} | ' + ' | '.join(values) + ' |')
    log('')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--folder', default='/tmp/rscode-probe')
    parser.add_argument('--runs', type=int, default=6, help='measured rounds (default 6)')
    parser.add_argument('--long-runs', type=int, default=3, help='rounds with idle + memory (default 3)')
    parser.add_argument('--warmup', type=int, default=1)
    parser.add_argument('--idle-from', type=float, default=60.0)
    parser.add_argument('--idle-seconds', type=float, default=30.0)
    parser.add_argument('--max-load', type=float, default=10.0)
    parser.add_argument('--load-wait', type=float, default=120.0)
    parser.add_argument('--seed', type=int, default=20261224)
    parser.add_argument('--apps', default='bucode,rscode,vscode,zed')
    parser.add_argument('--out', default=os.path.join(HERE, 'results', 'latest.tsv'))
    parser.add_argument('--no-xvfb', action='store_true',
                        help='use the existing $DISPLAY instead of a private Xvfb (opens windows on your live desktop)')
    parser.add_argument('--keep', action='store_true', help='keep the scratch dir and app logs')
    args = parser.parse_args()

    if args.runs < 1:
        sys.exit('bench: --runs must be >= 1')
    if args.long_runs < 0:
        sys.exit('bench: --long-runs must be >= 0')
    if args.warmup < 0:
        sys.exit('bench: --warmup must be >= 0')
    if args.idle_from < 0:
        sys.exit('bench: --idle-from must be >= 0')
    if args.idle_seconds <= 0:
        sys.exit('bench: --idle-seconds must be > 0')
    if not os.path.isdir(args.folder):
        sys.exit(f'bench: folder does not exist: {args.folder}')
    folder = os.path.abspath(args.folder)
    apps = make_apps([name.strip() for name in args.apps.split(',') if name.strip()])

    xvfb = None
    if not args.no_xvfb:
        xvfb = Xvfb()
        display = xvfb.start()
    else:
        display = os.environ.get('DISPLAY')
        if not display:
            sys.exit('bench: --no-xvfb needs DISPLAY')

    env = dict(os.environ)
    env['DISPLAY'] = display
    env['WAYLAND_DISPLAY'] = ''
    env['XDG_SESSION_TYPE'] = 'x11'
    os.environ['DISPLAY'] = display
    os.environ['WAYLAND_DISPLAY'] = ''
    os.environ['XDG_SESSION_TYPE'] = 'x11'

    scratch = tempfile.mkdtemp(prefix='bucode-bench-')
    os.makedirs(os.path.join(scratch, 'logs'), exist_ok=True)
    rows = []
    try:
        data_dirs = {}
        for app in apps:
            data_dirs[app.name] = prepare_data_dir(app, os.path.join(scratch, app.name))

        rng = random.Random(args.seed)
        load_before_run = load1()
        total = args.warmup + args.runs
        for index in range(total):
            warmup = index < args.warmup
            round_index = index - args.warmup + 1
            order = list(apps)
            rng.shuffle(order)
            for app in order:
                tag = 'warm-up' if warmup else f'round {round_index}/{args.runs}'
                long_run = (not warmup) and round_index <= args.long_runs
                log(f'{tag} · {app.name}{" · long" if long_run else ""}')
                row = run_once(app, data_dirs[app.name], folder, env, long_run, args,
                               scratch, 0 if warmup else round_index)
                if 'error' in row:
                    log(f'  -> {row["error"]}')
                else:
                    ext = (f' ext {row["extension_s"]:.2f}s'
                           if row.get('extension_s') is not None else '')
                    log('  -> window {window_s:.2f}s ready {ready_s:.2f}s{ext} cpu {cpu_s:.2f}s quit {quit_s:.2f}s'
                        .format(**row, ext=ext))
                if not warmup:
                    rows.append(row)

        summary = summarize(rows, apps)
        meta = {
            'date': time.strftime('%Y-%m-%d %H:%M:%S %Z'),
            'folder': folder,
            'folder_files': sum(len(files) for _, _, files in os.walk(folder)),
            'folder_dirs': sum(len(dirs) for _, dirs, _ in os.walk(folder)),
            'display': f'Xvfb {display} 1600x1000x24' if xvfb else f'existing {display}',
            'cpu_model': '',
            'cores': os.cpu_count(),
            'mem_gib': 0.0,
            'kernel': platform.release(),
            'load_before_run': load_before_run,
            'runs': args.runs,
            'long_runs': args.long_runs,
            'warmup': args.warmup,
            'seed': args.seed,
            'max_load': args.max_load,
            'load_wait': args.load_wait,
            'idle_from': args.idle_from,
            'idle_seconds': args.idle_seconds,
            'settings': SETTINGS,
            'fixture': os.path.relpath(FIXTURE, REPO),
            'configuration': 'matched: no bundled extensions, same test extension in bucode/rscode/VS Code; '
                             'Zed has no VS Code extension API so it runs clean without the fixture',
            'apps': build_app_meta(apps),
            'python': platform.python_version(),
        }
        cpuinfo = read_text('/proc/cpuinfo')
        for line in cpuinfo.splitlines():
            if line.startswith('model name'):
                meta['cpu_model'] = line.split(':', 1)[1].strip()
                break
        for line in read_text('/proc/meminfo').splitlines():
            if line.startswith('MemTotal'):
                meta['mem_gib'] = round(int(line.split()[1]) / 1024 / 1024, 1)
                break

        os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
        tmp = args.out + '.tmp'
        with open(tmp, 'w') as file:
            file.write('\t'.join(COLUMNS) + '\n')
            for row in rows:
                file.write('\t'.join(str(row.get(col, '')) for col in COLUMNS) + '\n')
            file.write('\n')
            file.write('# medians (long-run metrics from long runs)\n')
            file.write('app\tmetric\tmedian\truns\n')
            for app in apps:
                entry = summary[app.name]
                for key in MEDIAN_COLUMNS_ALL + MEDIAN_COLUMNS_LONG:
                    if entry.get(key) is None:
                        continue
                    n = entry['long_runs'] if key in MEDIAN_COLUMNS_LONG else entry['runs']
                    file.write(f"{app.name}\t{key}\t{entry[key]}\t{n}\n")
        os.replace(tmp, args.out)
        meta_out = meta_path(args.out)
        tmp_meta = meta_out + '.tmp'
        with open(tmp_meta, 'w') as file:
            json.dump(meta, file, indent=2)
        os.replace(tmp_meta, meta_out)
        print_report(summary, apps, meta)
        log(f'wrote {args.out}')
    finally:
        if xvfb is not None:
            xvfb.stop()
        if args.keep:
            log(f'kept scratch dir {scratch}')
        else:
            shutil.rmtree(scratch, ignore_errors=True)


if __name__ == '__main__':
    main()
