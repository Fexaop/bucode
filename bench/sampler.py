#!/usr/bin/env python3
"""Process-tree sampler for bench.py, mirroring rscode's perf definitions.

Adapted from rscode's port/tools/perf/bench-memory.py (Apache-2.0, rokartur/rscode).

    sampler.py watch <root-pid|-> <cpu-log> [app-log]
        Samples the process tree under <root-pid> every 50 ms until SIGTERM.
        With "-", prints "ready" and waits for the root pid on stdin, so the
        sampler is already running before the app is launched and cannot miss
        its first CPU samples.
        Appends "<epoch> <CPU s of the tree so far>" to <cpu-log> on every scan.
        On SIGTERM prints one summary line to stdout:
          <peak anonymous> <peak RSS> <sum of per-process peak RSS> <settled PSS>
          <settled anonymous> <settled RSS> <max swap> <inotify watches>
          <fs.inotify.max_user_watches> <max 1-min load> <processes>
          <extension host PSS> <extension host processes>
          <agent host PSS> <agent host processes>
        followed by "<pid> <Pss MiB> <command>" for every process of the tree.
    sampler.py ready <cpu-log> <shown epoch>
        Prints "<ready epoch> <CPU s>" for the start of the first 2 s after <shown>
        in which the tree used under 10% of a core in each 0.5 s; exit 1 if none yet.
    sampler.py selftest

Definitions follow rscode docs/performance.md: "ready" is the start of the first
quiet 2 s; peak memory is the largest sampled sum over the process tree; the
extension host is identified by its command line (rscode's bootstrap-exthost.js,
bucode's bun .../exthost/<hash>/host.js, or VS Code's --dns-result-order). The
agent host is VS Code's built-in copilot-runtime and the node utility process
that hosts it; the other editors report 0.
"""
import glob
import os
import re
import signal
import sys
import time


def read(path):
    try:
        with open(path) as file:
            return file.read()
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        return ''


def kib(text):
    fields = (line.split() for line in text.splitlines())
    return {field[0][:-1]: int(field[1]) for field in fields if len(field) == 3 and field[2] == 'kB'}


# {(pid, start time): (parent pid, own CPU s, CPU s of the children it waited for)}
def list_processes():
    listed = {}
    for path in glob.iglob('/proc/[0-9]*/stat'):
        if text := read(path):
            try:
                fields = text[text.rindex(')') + 2:].split()
                user, system, waited_user, waited_system = (int(field) / os.sysconf('SC_CLK_TCK') for field in fields[11:15])
                listed[int(path.split('/')[2]), int(fields[19])] = int(fields[1]), user + system, waited_user + waited_system
            except (ValueError, IndexError):
                continue
    return listed


def grow(members, listed):
    members = members & listed.keys()
    while True:
        pids = {pid for pid, _ in members}
        children = {key for key, (parent, *_) in listed.items() if parent in pids} - members
        if not children:
            return members
        members |= children


def orphaned_cpu(before, after):
    exited = sum(own + waited for key, (_, own, waited) in before.items() if key not in after)
    collected = sum(waited - before[key][2] for key, (_, _, waited) in after.items() if key in before)
    return max(0, exited - collected)


def ready(samples, shown):
    samples = [sample for sample in samples if sample[0] >= shown]
    start = 0
    for index, (at, cpu) in enumerate(samples):
        end = next((sample for sample in samples[index:] if sample[0] - at >= 0.5), None)
        if end is None:
            return None
        if end[1] - cpu >= 0.1 * (end[0] - at):
            start = index + 1
        elif at - samples[start][0] >= 1.5:
            return samples[start]
    return None


def watches(pid):
    return sum(read(path).count('inotify wd:') for path in glob.iglob(f'/proc/{pid}/fdinfo/*'))


def mib(kibibytes):
    return round(kibibytes / 1024)


def command_of(pid):
    raw = read(f'/proc/{pid}/cmdline')
    if not raw:
        return ''
    parts = [p for p in raw.split('\0') if p]
    if not parts:
        return ''
    return ' '.join([os.path.basename(parts[0]), *parts[1:]])


def is_extension_host(cmd):
    return (
        'bootstrap-exthost' in cmd
        or '--dns-result-order' in cmd
        or (cmd.startswith('bun ') and '/exthost/' in cmd and cmd.endswith('host.js'))
    )


def is_agent_host(cmd):
    return 'copilot-runtime' in cmd


def host_groups(processes, parents, root, agent_roots=()):
    """Return (extension host pids, agent host pids) for the settled tree.

    VS Code's agent host is a node utility process that spawns copilot-runtime;
    the utility process has a generic command line, so it is found from the
    pid VS Code prints on the agent host's stderr (`[AgentHost:stderr] (node:PID)`)
    and, as a fallback, as the parent of a copilot-runtime process. Its whole
    subtree is counted.
    """
    ext = sorted(pid for pid, (_, cmd) in processes.items() if is_extension_host(cmd))
    agent = {pid for pid, (_, cmd) in processes.items() if is_agent_host(cmd)}
    roots = {parents.get(pid) for pid in list(agent)}
    roots |= {pid for pid in agent_roots if pid in processes}
    agent |= {pid for pid in roots if pid in processes and pid != root}
    changed = True
    while changed:
        changed = False
        for pid in processes:
            if pid not in agent and parents.get(pid) in agent:
                agent.add(pid)
                changed = True
    return ext, sorted(agent)


def watch(root, cpu_log, app_log=None):
    bench = os.getppid()
    if root is None:
        # Handshake: the sampler is spawned before the app so its Python startup
        # time does not eat the app's first CPU/memory samples.
        print('ready', flush=True)
        line = sys.stdin.readline().strip()
        if not line:
            sys.exit('sampler: no root pid on stdin')
        try:
            root = int(line)
        except ValueError:
            sys.exit(f'sampler: bad root pid {line!r}')
    members = {key for key in list_processes() if key[0] == root}
    if not members:
        sys.exit(f'sampler: no process {root}')
    stop_requested = []
    signal.signal(signal.SIGTERM, lambda *_: stop_requested.append(True))
    peak_anonymous = peak_rss = peak_swap = peak_load = exited_cpu = 0
    process_peaks = {}
    tree = {}
    log = open(cpu_log, 'w', buffering=1)
    while True:
        stopping = stop_requested or os.getppid() != bench
        listed = list_processes()
        members = grow(members, listed)
        before, tree = tree, {key: listed[key] for key in members}
        exited_cpu += orphaned_cpu(before, tree)
        log.write(f'{time.time():.3f} {exited_cpu + sum(own + waited for _, own, waited in tree.values()):.4f}\n')
        status = {key: kib(read(f'/proc/{key[0]}/status')) for key in members}
        for key, fields in status.items():
            process_peaks[key] = max(process_peaks.get(key, 0), fields.get('VmHWM', 0))
        peak_anonymous = max(peak_anonymous, sum(fields.get('RssAnon', 0) for fields in status.values()))
        peak_rss = max(peak_rss, sum(fields.get('VmRSS', 0) for fields in status.values()))
        machine = kib(read('/proc/meminfo'))
        if machine:
            peak_swap = max(peak_swap, machine.get('SwapTotal', 0) - machine.get('SwapFree', 0))
        peak_load = max(peak_load, os.getloadavg()[0])
        if stopping:
            break
        time.sleep(0.05)

    settled = {pid: kib(read(f'/proc/{pid}/smaps_rollup')) for pid, _ in members}
    pids = sorted(settled)

    def total(name):
        return mib(sum(fields.get(name, 0) for fields in settled.values()))

    processes = {pid: (settled[pid].get('Pss', 0), command_of(pid)) for pid in pids}
    parents = {pid: parent for (pid, _), (parent, *_) in tree.items()}
    log_pids = set()
    if app_log:
        log_pids = {
            int(pid)
            for pid in re.findall(r'\[AgentHost:stderr\] \(node:(\d+)\)', read(app_log))
        }
    exthost, agenthost = host_groups(processes, parents, root, log_pids)
    exthost_pss = mib(sum(processes[pid][0] for pid in exthost))
    agenthost_pss = mib(sum(processes[pid][0] for pid in agenthost))
    print(
        mib(peak_anonymous), mib(peak_rss), mib(sum(process_peaks.values())), total('Pss'), total('Anonymous'),
        total('Rss'), mib(peak_swap), sum(watches(pid) for pid in pids),
        read('/proc/sys/fs/inotify/max_user_watches').strip(), round(peak_load, 1), len(pids),
        exthost_pss, len(exthost), agenthost_pss, len(agenthost),
    )
    for pid in pids:
        pss, cmd = processes[pid]
        print(pid, mib(pss), cmd[:300])


def ready_command(cpu_log, shown):
    lines = read(cpu_log).split('\n')[:-1]
    samples = []
    for line in lines:
        parts = line.split()
        if len(parts) == 2:
            try:
                samples.append((float(parts[0]), float(parts[1])))
            except ValueError:
                pass
    quiet = ready(samples, shown)
    if quiet is None:
        sys.exit(1)
    print(f'{quiet[0]:.3f} {quiet[1]:.2f}')


def selftest():
    root, child, git, grandchild, stranger, reused = (10, 1), (11, 2), (12, 3), (13, 4), (20, 5), (12, 9)
    members = grow({root}, {grandchild: (11, 0), root: (1, 0), child: (10, 0), git: (11, 0), stranger: (1, 0)})
    assert members == {root, child, git, grandchild}
    members = grow(members, {root: (1, 0), grandchild: (1, 0), reused: (1, 0), stranger: (1, 0)})
    assert members == {root, grandchild}
    assert orphaned_cpu({root: (1, 1.0, 0), child: (10, 2.0, 0)}, {root: (1, 1.0, 2.0)}) == 0
    assert orphaned_cpu({root: (1, 1.0, 0), grandchild: (1, 0.5, 0)}, {root: (1, 1.0, 0)}) == 0.5
    family = {root: (1, 1.0, 0), child: (10, 2.0, 0), grandchild: (11, 3.0, 0)}
    assert orphaned_cpu(family, {root: (1, 1.0, 5.0)}) == 0
    assert orphaned_cpu(family, {root: (1, 1.0, 2.0)}) == 3.0
    samples = [(tick * 0.05, min(tick * 0.05, 1) + min(max(tick * 0.05 - 2, 0), 0.1)) for tick in range(101)]
    quiet = ready(samples, 0.5)
    assert 2 < quiet[0] < 2.15 and quiet[1] > 1.04
    assert ready(samples[:75], 0.5) is None
    assert ready(samples, 2.5)[0] == 2.5
    assert ready([(tick * 0.05, 0 if tick < 40 else 0.1) for tick in range(101)], 0)[0] == 2
    assert kib('Name:\tcat\nVmHWM:\t    2048 kB\nThreads:\t1\n') == {'VmHWM': 2048}
    me = os.getpid()
    assert me in {pid for pid, _ in list_processes()}
    assert kib(read(f'/proc/{me}/smaps_rollup'))['Pss'] > 0
    assert is_extension_host('bun bootstrap-exthost.js') and not is_extension_host('bucode .')
    assert is_extension_host('bun /home/u/.cache/bucode/exthost/abc123/host.js')
    assert not is_extension_host('bun /tmp/other/host.js')
    assert is_agent_host('copilot-runtime --headless') and not is_agent_host('bucode .')
    procs = {
        1: (100, 'bucode /tmp'),
        2: (50, 'bun /home/u/.cache/bucode/exthost/abc123/host.js'),
        3: (80, 'code --type=utility'),
        4: (40, 'copilot-runtime --headless'),
        5: (10, 'dconf watch /system/proxy/'),
    }
    parents = {1: 0, 2: 1, 3: 1, 4: 3, 5: 1}
    assert host_groups(procs, parents, 1) == ([2], [3, 4])
    assert host_groups(procs, parents, 1, {3}) == ([2], [3, 4])
    assert host_groups({1: (0, 'app'), 2: (0, 'code'), 3: (0, 'x')}, {1: 0, 2: 1, 3: 1}, 1, {1, 3}) == ([], [3])
    print('sampler selftest: ok')


if __name__ == '__main__':
    if sys.argv[1:] == ['selftest']:
        selftest()
    elif sys.argv[1:2] == ['watch']:
        root_arg = sys.argv[2]
        watch(None if root_arg == '-' else int(root_arg), sys.argv[3],
              sys.argv[4] if len(sys.argv) > 4 else None)
    elif sys.argv[1:2] == ['ready']:
        ready_command(sys.argv[2], float(sys.argv[3]))
    else:
        sys.exit('usage: sampler.py watch <root-pid|-> <cpu-log> [app-log] | ready <cpu-log> <shown epoch> | selftest')
