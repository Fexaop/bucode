#!/usr/bin/env python3
"""Measure installed footprint (logical bytes and file count) of each editor.

bucode ships as a single binary plus an external Bun runtime (default `bun` on
PATH) that it requires for the extension host; the other editors are measured
over their installation directory (rscode release tree, VS Code /usr/share/code,
Zed's /usr/lib/zed plus its zeditor CLI wrapper when present). `install_bytes`
covers only each editor's own installation; bucode's external Bun runtime is
reported separately and added in `total_with_runtime_bytes` so the install
footprint keeps its original meaning while the runtime requirement is visible.
Logical size is the sum of file sizes, matching package installed-size
accounting; allocated disk usage can differ with filesystem compression/sparse
files. Symlinks are not followed: symlinked files count by their link size,
and symlinked directories are not traversed.
"""
import argparse
import json
import os
import platform
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import bench as harness  # noqa: E402


def measure_path(path):
    if not os.path.exists(path):
        return 0, 0
    if not os.path.isdir(path):
        stat = os.stat(path)
        return stat.st_size, 1
    total = 0
    count = 0
    for root, _dirs, files in os.walk(path, followlinks=False):
        for name in files:
            full = os.path.join(root, name)
            try:
                stat = os.lstat(full)
            except OSError:
                continue
            # Symlinks count by their own link size and are never followed
            # (matching package logical-size accounting without double counts).
            total += stat.st_size
            count += 1
    return total, count


def bun_runtime():
    """Locate and measure the external Bun runtime bucode uses for extensions."""
    found = shutil.which('bun')
    if not found:
        return None
    path = os.path.realpath(found)
    try:
        stat = os.stat(path)
    except OSError:
        return None
    version = 'unknown'
    try:
        result = subprocess.run([path, '--version'], capture_output=True, text=True,
                                timeout=5, check=False)
        if result.returncode == 0 and result.stdout.strip():
            version = result.stdout.strip()
    except (OSError, subprocess.TimeoutExpired):
        pass
    return {
        'path': path,
        'version': version,
        'bytes': stat.st_size,
        'sha256': harness.file_sha256(path),
    }


def install_paths(app):
    binary = os.path.realpath(app.binary)
    if app.name == 'bucode':
        return [binary], 'single executable plus external Bun runtime (extension host)'
    if app.name == 'rscode':
        return [os.path.dirname(binary)], 'extracted release directory'
    if app.name == 'vscode':
        return [os.path.dirname(binary)], 'application directory'
    if app.name == 'zed':
        paths = [os.path.dirname(binary)]
        cli = shutil.which('zeditor')
        if cli and os.path.realpath(cli) == os.path.realpath('/usr/bin/zeditor'):
            paths.append(os.path.realpath(cli))
        return paths, 'editor binary directory plus zeditor CLI'
    return [os.path.dirname(binary)], 'application directory'


def dedupe_paths(paths):
    """Drop duplicate or nested paths so a symlinked CLI target is not counted twice."""
    unique = []
    for path in paths:
        candidate = os.path.abspath(path)
        nested = False
        for existing in unique:
            if candidate == existing:
                nested = True
                break
            try:
                if os.path.commonpath([candidate, existing]) == existing:
                    nested = True
                    break
            except ValueError:
                pass
        if not nested:
            unique.append(candidate)
    return unique


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--apps', default='bucode,rscode,vscode,zed')
    parser.add_argument('--out', default=os.path.join(HERE, 'results', 'footprint-latest.tsv'))
    args = parser.parse_args()
    apps = harness.make_apps([name.strip() for name in args.apps.split(',') if name.strip()])

    bun = bun_runtime()
    rows = []
    for app in apps:
        paths, note = install_paths(app)
        paths = dedupe_paths(paths)
        install_bytes = 0
        install_files = 0
        for path in paths:
            size, count = measure_path(path)
            install_bytes += size
            install_files += count
        binary_bytes = os.stat(app.binary).st_size
        external = None
        if app.name == 'bucode':
            if bun:
                external = bun
                note = 'single executable plus external Bun runtime (extension host)'
            else:
                note = 'single executable (external Bun runtime not found on PATH; extension host needs bun)'
        external_bytes = external['bytes'] if external else 0
        total_bytes = install_bytes + external_bytes
        rows.append({
            'app': app.name,
            'version': app.version,
            'binary': app.binary,
            'binary_bytes': binary_bytes,
            'install_paths': ':'.join(paths),
            'install_bytes': install_bytes,
            'install_mib': round(install_bytes / 1024 / 1024, 2),
            'install_files': install_files,
            'external_runtime_path': external['path'] if external else '',
            'external_runtime_version': external['version'] if external else '',
            'external_runtime_bytes': external_bytes,
            'external_runtime_mib': round(external_bytes / 1024 / 1024, 2),
            'total_with_runtime_bytes': total_bytes,
            'total_with_runtime_mib': round(total_bytes / 1024 / 1024, 2),
            'note': note,
        })

    columns = ['app', 'version', 'binary', 'binary_bytes', 'install_paths', 'install_bytes',
               'install_mib', 'install_files', 'external_runtime_path', 'external_runtime_version',
               'external_runtime_bytes', 'external_runtime_mib', 'total_with_runtime_bytes',
               'total_with_runtime_mib', 'note']
    out = os.path.abspath(args.out)
    os.makedirs(os.path.dirname(out), exist_ok=True)
    tmp = out + '.tmp'
    with open(tmp, 'w') as file:
        file.write('\t'.join(columns) + '\n')
        for row in rows:
            file.write('\t'.join(str(row[col]) for col in columns) + '\n')
    os.replace(tmp, out)
    apps_meta = {}
    for app in apps:
        entry = {'version': app.version, 'binary': app.binary,
                 'sha256': harness.file_sha256(app.binary)}
        if app.name == 'bucode':
            entry['external_runtime'] = dict(bun) if bun else None
        apps_meta[app.name] = entry
    meta = {
        'date': time.strftime('%Y-%m-%d %H:%M:%S %Z'),
        'python': platform.python_version(),
        'apps': apps_meta,
    }
    meta_out = harness.meta_path(out)
    tmp_meta = meta_out + '.tmp'
    with open(tmp_meta, 'w') as file:
        json.dump(meta, file, indent=2)
    os.replace(tmp_meta, meta_out)

    print('| Editor | Version | Executable | Install footprint | External runtime | Total footprint | Files |')
    print('|---|---|---:|---:|---:|---:|---:|')
    for row in rows:
        if row['external_runtime_path']:
            external = f"{row['external_runtime_mib']:.1f} MiB"
            total = f"{row['total_with_runtime_mib']:.1f} MiB"
        elif row['app'] == 'bucode':
            external = 'missing (needs bun)'
            total = '—'
        else:
            external = '—'
            total = f"{row['total_with_runtime_mib']:.1f} MiB"
        print(f"| {row['app']} | {row['version']} | {row['binary_bytes'] / 1024 / 1024:.1f} MiB | "
              f"{row['install_mib']:.1f} MiB | {external} | {total} | {row['install_files']:,} |")
    print(f'wrote {out}')


if __name__ == '__main__':
    main()
