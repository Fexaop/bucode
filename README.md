<h1 align="center">
  <img src="docs/branding/bucode-icon.svg" alt="bucode logo" width="88">
</h1>

<p align="center">
  <img src="docs/branding/bucode-banner.svg" alt="bucode — a native Rust code editor" width="900">
</p>

<p align="center"><strong>VS Code, rebuilt on BUI.</strong><br>
A native Rust code editor drawn by the engine behind Blender's interface — without Electron, Chromium, or a DOM.</p>

<p align="center">
  <a href="#features">Features</a> ·
  <a href="#getting-started">Getting started</a> ·
  <a href="#benchmarks">Benchmarks</a> ·
  <a href="#roadmap">Roadmap</a>
</p>

<p align="center">
  <img src="docs/screenshots/editor.png" alt="bucode editing its own source" width="900">
</p>

bucode follows the idea behind [rscode](https://github.com/rokartur/rscode):
rebuild the familiar VS Code workbench in Rust. Its UI runs on
[BUI](https://github.com/ppmpreetham/BUI), a native toolkit based on Blender's
UI engine. The result is a single native editor process, with a separate Bun
process only when VS Code-style extensions are used.

## Features

### Editor

- Rope-backed documents, TextMate syntax highlighting, minimap, breadcrumbs,
  word wrap, folding, multi-cursor, find/replace, bracket matching, undo/redo,
  auto-indent, and save/auto-save.
- LSP completion, hover, diagnostics, go-to-definition, document symbols, and
  formatting. Rust, C/C++, Go, and TypeScript/JavaScript servers are detected
  on `PATH`; configure others with `bucode.lspServers`.
- Split editor groups, per-workspace session restore, and configurable
  keybindings/settings.

### Workbench

- Explorer, workspace search, Git source control, Run and Debug, Extensions,
  graphical Settings, Problems, Output, Debug Console, and an integrated PTY
  terminal.
- DAP debugging with launch/attach configurations, breakpoints, stack,
  variables, watches, stepping, and Debug Console evaluation.
- Built-in dark/light/high-contrast and popular color themes; VS Code-format
  color and icon themes can be loaded from extensions.
- Open VSX search and local VSIX install/update/uninstall. Extension folders
  can contribute commands, themes, icons, tree views, and native-tab webviews.
- File watching, async workspace search, and a native client-side title bar.

## Installation

**Download bucode from [GitHub Releases](https://github.com/Fexaop/bucode/releases/latest).**

To build from source:

### Requirements

- Rust 1.88+ (edition 2024)
- CMake and a C compiler (BUI builds its C kit on first compile)
- Linux: X11 development headers (`libx11-dev` / `libX11-devel`)
- Optional: `git`, language servers, and `bun` for extensions

Build and open the current directory:

```sh
cargo run --release
```

Open a specific file or folder:

```sh
cargo run --release -- PATH
```

The first build compiles BUI's C engine; subsequent builds are incremental.

## Benchmarks

### Headline results

**bucode is ready in 0.26 s, uses 86 MiB peak RSS, and paints plain-text
typing in 2.46 ms median** in this matched Linux/X11 run.

### Benchmark graph

![Four-way startup, memory, idle, and quit benchmark graph](bench/results/2026-12-27-4way.svg)

The graph uses the benchmark report's Apple scale (log-ratio bars) so the large
memory range does not flatten the startup comparisons. The report also includes
a detailed resource graph, typing and scrolling results, large-file results,
and raw data.

| Metric | bucode 0.2.0 | rscode 1.151.0.5 | VS Code 1.150.0 | Zed 1.32.0 |
|---|---:|---:|---:|---:|
| Ready (s) | **0.26** | 1.14 | 4.59 | 1.96 |
| Peak RSS (MiB) | **86** | 294 | 1,790 | 356 |
| PSS at idle (MiB) | **68** | 249 | 710 (546 excluding agent host) | 320 |
| Plain-text typing, median (ms) | **2.46** | 34.26 | 8.81 | 49.55 |

Relative to the other editors, bucode was **4.4× faster to ready, 3.4× lower
peak RSS, and 13.9× faster at plain-text typing than rscode**; **17.8× faster
to ready, 20.8× lower peak RSS, and 3.6× faster typing than VS Code**; and
**7.6× faster to ready, 4.1× lower peak RSS, and 20.1× faster typing than
Zed**.

<details>
<summary>Full benchmark results</summary>

| Metric | bucode 0.2.0 | rscode 1.151.0.5 | VS Code 1.150.0 | Zed 1.32.0 |
|---|---:|---:|---:|---:|
| First window (s) | **0.03** | 0.61 | 0.49 | 0.29 |
| Ready (s) | **0.26** | 1.14 | 4.59 | 1.96 |
| Extension first answer (s) | **0.06** | 0.92 | 1.88 | n/a |
| CPU until ready (s) | **0.33** | 1.29 | 7.78 | 2.24 |
| Peak RSS (MiB) | **86** | 294 | 1,790 | 356 |
| PSS at idle (MiB) | **68** | 249 | 710 (546 excluding agent host) | 320 |
| Processes / threads / FDs | 2 / 20 / 24 | 2 / 63 / 133 | 12 / 239 / 461 | 1 / 81 / 110 |
| Idle CPU (% of a core) | **0.0** | 0.9 | 0.2 | 0.5 |
| Quit (s) | **0.07** | **0.07** | 1.14 | **0.07** |
| Typing plain, median / p95 (ms) | **2.46 / 3.00** | 34.26 / 37.10 | 8.81 / 11.14 | 49.55 / 52.11 |
| Typing 500-line Rust, median / p95 (ms) | **3.71 / 5.81** | 34.29 / 36.66 | 9.98 / 24.61 | 50.57 / 55.54 |
| Typing ~1 MiB Rust, median / p95 (ms) | **3.87 / 6.05** | 37.93 / 69.86 | 11.34 / 25.55 | 53.57 / 60.88 |
| Scroll 500-line Rust, median / p95 (ms) | **4.48 / 6.66** | 35.27 / 37.26 | 9.29 / 12.90 | 50.29 / 53.48 |
| Open 5 MiB Rust, ready (s) | **0.06** | 2.17 | 5.78 | 2.91 |
| Open 5 MiB Rust, peak RSS (MiB) | **134** | 447 | 1,904 | 729 |
| Install footprint | **15.3 MiB (1 file)** | 421.9 MiB | 950.7 MiB | 306.1 MiB |

</details>

### Method and caveats

All editors opened the same 2,783-file folder on a private Xvfb display, with
isolated profiles and matched settings. bucode, rscode, and VS Code ran the
same test extension; Zed has no VS Code extension API and ran without it. VS
Code's built-in agent host remained active and is included in its totals (163
MiB PSS at idle; 546 MiB PSS excluding that host). Results are specific to this
host and setup, not universal performance guarantees.

Full methodology, spreads, charts, caveats, and reproduction steps:
[`bench/RESULTS_4WAY.md`](bench/RESULTS_4WAY.md) ·
[`bench/README.md`](bench/README.md). Large-file details:
[`bench/RESULTS_LARGE_FILES.md`](bench/RESULTS_LARGE_FILES.md).

### CLI

```text
bucode [PATH]                         Open a file or folder
bucode --screenshot FILE [--state S]  Render a headless PNG
bucode --version                      Print version
bucode --help                         Show help
```

Screenshot states include `editor`, `palette`, `quickopen`, `find`, `search`,
`welcome`, `settings`, `extensions`, `scm`, `terminal`, `split`, and `debug`.

### Key shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+P` | Quick Open |
| `Ctrl+Shift+P` | Command Palette |
| `Ctrl+Shift+E` / `F` / `G` / `X` | Explorer / Search / Source Control / Extensions |
| `Ctrl+Shift+D` | Run and Debug |
| `Ctrl+J` | Toggle bottom panel |
| ``Ctrl+` `` | Toggle terminal |
| `Ctrl+,` / `Ctrl+Alt+,` | Settings JSON / Settings UI |
| `Ctrl+F` / `Ctrl+H` | Find / Replace |
| `Ctrl+G` | Go to line or column |
| `F12` / `Ctrl+Space` | Go to Definition / Trigger Suggest |
| `F5` / `Ctrl+F5` | Start Debugging / Run Without Debugging |
| `F9` | Toggle breakpoint |
| `Ctrl+S` / `Ctrl+Shift+S` | Save / Save As |
| `Ctrl+Z` / `Ctrl+Y` | Undo / Redo |
| `Ctrl+Alt+Up` / `Ctrl+Alt+Down` | Add cursor above / below |

More commands are available in the palette. User keybindings go in
`<config>/User/keybindings.json`.

### Settings

Settings use JSONC. User settings live at `<config>/User/settings.json`; the
workspace layers are `.vscode/settings.json` and `.bucode/settings.json` (the
latter takes precedence). `<config>` resolves from `$BUCODE_CONFIG_DIR`, then
`$XDG_CONFIG_HOME/bucode`, then `~/.config/bucode`.

Common settings include `workbench.colorTheme`, `workbench.iconTheme`,
`editor.wordWrap`, `editor.minimap.enabled`, `editor.lineNumbers`,
`files.autoSave`, `editor.formatOnSave`, `bucode.lspServers`, and
`bucode.debugAdapters`. Use the Settings UI or edit JSON directly.

### Debugging

Create `.vscode/launch.json` or `.bucode/launch.json`:

```jsonc
{
  "version": "0.2.0",
  "configurations": [
    {
      "name": "Debug Rust",
      "type": "lldb",
      "request": "launch",
      "program": "${workspaceFolder}/target/debug/app",
      "cwd": "${workspaceFolder}",
      "debugAdapterCommand": ["lldb-dap", "--stdio"]
    }
  ]
}
```

Adapters can also be configured by type with `bucode.debugAdapters`.

### Extensions

VS Code-compatible extension folders can be placed in
`<config>/extensions/`, `<workspace>/.bucode/extensions/`, or
`<workspace>/.vscode/extensions/`. The host requires `bun` on `PATH`; no npm
install is needed. Open VSX search is available in the Extensions view, and
local `.vsix` packages can be installed from its menu. Set
`BUCODE_OPENVSX_URL` to use another Open VSX registry.

Examples: [`hello-bucode`](examples/extensions/hello-bucode/) and
[`bucode-themes`](examples/extensions/bucode-themes/).

## Screenshots

| Editor | Command palette |
|---|---|
| ![Editor](docs/screenshots/editor.png) | ![Command palette](docs/screenshots/palette.png) |
| ![Search](docs/screenshots/search.png) | ![Run and Debug](docs/screenshots/debug.png) |
| ![Light theme](docs/screenshots/light.png) | ![Welcome](docs/screenshots/welcome.png) |

@@:after 
The first build compiles BUI's C engine; subsequent builds are incremental.

## Architecture

The codebase separates editor/workspace models from BUI workbench views and
background services:

```text
src/
  model/       Documents, rope, syntax, settings, themes, git, terminal, DAP
  services/    LSP, DAP, PTY, file watcher, persistence, extension host
  workbench/   Editor, sidebar, panels, overlays, settings, extensions
  app.rs       CLI, native window, fonts, screenshots
```

See [ARCHITECTURE.md](ARCHITECTURE.md) for invariants and trade-offs.

## Tests

```sh
cargo test
```

The suite covers model and service units, extension-host integration, and
headless workbench interactions including editing, LSP, terminal, Git,
settings, themes, debugging, extensions, and VSIX/marketplace flows.

## Roadmap

The implementation is intentionally a focused workbench, not a complete VS
Code clone. Current limitations include:

- The extension shim implements a subset of the VS Code API; webviews render a
  native HTML subset and do not execute extension JavaScript.
- Debugging supports one stdio session; breakpoint conditions/logpoints,
  variable editing/expansion, and several adapter features are not implemented.
- Editor groups are limited to two; no code actions, rename/references, or
  snippet engine. Folding and syntax resynchronization are heuristic in some
  cases.
- Git is CLI-based; workspace search has file/result limits; the terminal is a
  focused VT100 implementation.
- Linux/X11 is the primary tested platform. macOS is experimental, Windows is
  unverified, and remote/SSH development is not supported.

See the previous detailed feature notes in project history and open an issue
for gaps that matter to your workflow.

## License

bucode is licensed under **GPL-3.0-or-later**, as is BUI. See
[LICENSE](LICENSE). Third-party licenses are listed in
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
