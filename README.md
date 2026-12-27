<h1 align="center">bucode</h1>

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

> **Status:** 0.2.0. A usable native workbench with editing, LSP, debugging,
> terminal, Git, search, themes, and a focused VS Code extension API subset.
> This is not a 1:1 VS Code port; known gaps are listed in [Roadmap](#roadmap).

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

## Getting started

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

## Benchmarks

In a matched Linux/X11 benchmark, bucode 0.2.0 reached its first window in
0.03 s and was ready in 0.26 s, with 86 MiB peak RSS. The same test measured
rscode 1.151.0.5 at 1.14 s ready / 294 MiB peak RSS, VS Code 1.150.0 at 4.59 s
/ 1,790 MiB, and Zed 1.32.0 at 1.96 s / 356 MiB.

These are project benchmark results, not universal performance guarantees.
The full tables, test setup, caveats, and reproduction instructions are in
[`bench/RESULTS_4WAY.md`](bench/RESULTS_4WAY.md) and
[`bench/README.md`](bench/README.md). Large-file results:
[`bench/RESULTS_LARGE_FILES.md`](bench/RESULTS_LARGE_FILES.md).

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
