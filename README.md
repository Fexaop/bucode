<h1 align="center">
  <img src="assets/icons/bucode-logo.svg" alt="bucode logo" width="76">
</h1>

<p align="center">
  <img src="docs/branding/bucode-banner.svg" alt="bucode — a native Rust code editor" width="900">
</p>

<p align="center"><strong>A VS Code-style editor that was ready in 0.26 s with 86 MiB peak memory in our Linux benchmark.</strong><br>
A native Rust code editor drawn by the engine behind Blender's interface — without Electron, Chromium, or a DOM.</p>

<p align="center">
  <a href="https://github.com/Fexaop/bucode/releases/latest"><img src="https://img.shields.io/github/v/release/Fexaop/bucode" alt="Release"></a>
  <a href="https://github.com/Fexaop/bucode/actions/workflows/ci.yml"><img src="https://github.com/Fexaop/bucode/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License"></a>
  <img src="https://img.shields.io/badge/platform-Linux%20(primary)-lightgrey" alt="Platform">
</p>

<p align="center">
  <a href="#features">Features</a> ·
  <a href="#installation">Installation</a> ·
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
  auto-indent, save/auto-save, and snippet expansion with nested
  placeholders, choices, mirroring across repeated stops, regex/canonical
  transforms, and tab-stop navigation.
- LSP and extension-provider completion, hover, diagnostics, go-to-definition,
  references, rename, code actions, formatting, document symbols, signature
  help, inlay hints, code lenses, and configurable
  indentation/comment/auto-closing/word rules from language configuration.
  Rust, C/C++, Go, and TypeScript/JavaScript servers are detected on `PATH`;
  configure others with `bucode.lspServers`.
- Inline completion providers render ghost text in the editor and accept or
  reject through VS Code-compatible commands and keybindings.
- Split editor groups, per-workspace session restore, and configurable
  keybindings/settings.

### Workbench

- Explorer, workspace search, Git source control, Run and Debug, Extensions,
  graphical Settings, Problems, Output, Debug Console, and an integrated PTY
  terminal.
- DAP debugging with launch/attach configurations, compound launch
  configurations with selectable child sessions (call stack, variables,
  stepping/continue/pause), `${input:...}` promptString/pickString/command
  prompts, source breakpoints with conditions, hit counts and logpoints,
  inline source breakpoints at character columns, function breakpoints with
  conditions, data breakpoints from variables,
  persisted source/function/data breakpoints and exception-filter selections
  per workspace, reverse `runInTerminal` (integrated or external kind, with
  null env removal) and `startDebugging` (launch inputs and compounds)
  requests, `preLaunchTask` gating from `tasks.json` (including
  `dependsOn`/compound task chains, including parallel `dependsOrder`) or
  extension task providers, stack,
  expandable variables with named/indexed paging (including compound child
  sessions) and set-value editing, editable and expandable watches, stepping,
  and Debug Console evaluation with input history and adapter-driven
  expression completion. The extension host's `vscode.debug` API mirrors the
  active session and source/function breakpoints, including `FunctionBreakpoint`
  construction, add/remove calls, conditions/hit conditions, inline
  `SourceBreakpoint` columns and verification events, synchronized with the
  core breakpoint store and DAP `setBreakpoints`/`setFunctionBreakpoints`. The shim also supports debug configuration
  providers (`resolveDebugConfiguration`,
  `resolveDebugConfigurationWithSubstitutedVariables`,
  `provideDebugConfigurations`, F5 launch resolution), debug adapter
  descriptor factories (`DebugAdapterExecutable` command/args/cwd/env and TCP
  `DebugAdapterServer` descriptors, including compound children), debug
  adapter trackers with raw
  DAP message hooks, custom session events, `activeDebugConsole`
  append/appendLine and active-session change events.
- Built-in dark/light/high-contrast and popular color themes; VS Code-format
  color and icon themes can be loaded from extensions.
- Open VSX search and local VSIX install/update/uninstall. Extension folders
  can contribute commands/menus/keybindings/configuration, themes and icons,
  language grammars and configurations, language/intellisense providers,
  diagnostics, tasks and terminal profiles, pseudoterminal-backed terminals
  and custom execution tasks, chat participants and language-model providers,
  tree views, sidebar webview views, webview panels with serializers, URI
  handlers, virtual documents/filesystems, file watchers, custom editors, and
  status bar items.
  The extension host also supports notifications with action buttons,
  `window.showQuickPick`, `window.showInputBox`, multiple concurrent extension
  terminals (`createTerminal`, `sendText`, `show`, `dispose`, per-terminal
  PTY/output and tab switching), snippet insertion (`TextEditor.insertSnippet`
  / `SnippetString`), language providers for completion, hover, definition,
  references, document symbols, document and range formatting, folding ranges,
  semantic tokens (document/range providers with `SemanticTokensLegend` and
  `SemanticTokensBuilder`), signature help (`SignatureHelp` /
  `SignatureInformation` / `ParameterInformation`, auto-triggered on `(`/`,`
  or via Trigger Parameter Hints), inline inlay hints (`InlayHint` /
  `InlayHintKind` / `InlayHintLabelPart`, type/parameter labels with padding
  and tooltips), clickable code lenses (`CodeLens`,
  `registerCodeLensProvider` with optional `resolveCodeLens`), task providers
  (`registerTaskProvider`, `fetchTasks`, `executeTask`) with shell/process/
  custom executions, background flags, `TaskExecution.terminate()` and
  contributed problem matchers feeding the Problems panel, and incremental
  document sync.
- File watching, async workspace search with case/whole-word/regex modes and
  include/exclude glob filters, and a native client-side title bar.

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

**Ready in 0.26 s with 86 MiB peak RSS**, against 4.59 s / 1,790 MiB for VS Code
and 1.96 s / 356 MiB for Zed, on one Linux/X11 machine.

These runs used software rendering (Xvfb, no GPU). That especially affects
typing and scrolling latency, so do not read those rows as real-display speed.

### Benchmark graph

![Startup, memory, typing, file open and install size benchmarks](bench/results/2026-12-27-4way-readme.svg)

The graph uses a log-ratio "Apple scale"; lower is better. The report also includes
a detailed resource graph, typing and scrolling results, large-file results,
and raw data.

| Metric | bucode 0.2.0 | rscode 1.151.0.5 | VS Code 1.150.0 | Zed 1.32.0 |
|---|---:|---:|---:|---:|
| Ready (s) | **0.26** | 1.14 | 4.59 | 1.96 |
| Peak RSS (MiB) | **86** | 294 | 1,790 | 356 |
| PSS at idle (MiB) | **68** | 249 | 710 (546 excluding agent host) | 320 |
| Plain-text typing, median (ms) | **2.46** | 34.26 | 8.81 | 49.55 |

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

## Usage

CLI, shortcuts, settings, debugging and extensions: [docs/USAGE.md](docs/USAGE.md).

## Screenshots

| Editor | Command palette |
|---|---|
| ![Editor](docs/screenshots/editor.png) | ![Command palette](docs/screenshots/palette.png) |
| ![Search](docs/screenshots/search.png) | ![Run and Debug](docs/screenshots/debug.png) |
| ![Light theme](docs/screenshots/light.png) | ![Welcome](docs/screenshots/welcome.png) |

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

- The extension shim implements a focused subset of the VS Code API.
  Webviews render a native HTML subset and do not execute extension
  JavaScript; extension providers cover common language features, with
  capability coverage still narrower than full VS Code. Chat participants,
  language-model providers, tree views, sidebar webview views, webview panel
  serializers, URI handlers, virtual documents/filesystems, file watchers,
  custom editors, pseudoterminal terminals/tasks, and Open VSX
  marketplace/VSIX installs are implemented with the limits described above.
  The debug shim mirrors the active core session, debug configuration
  providers, executable/TCP adapter descriptor factories, adapter trackers,
  custom session events and the Debug Console API, though several adapter
  features remain unimplemented.
- Debugging runs a primary stdio session plus compound child sessions;
  breakpoint conditions, hit conditions and logpoints are evaluated, expandable
  variables with named/mixed indexed paging and `setVariable` editing are
  supported, watch expressions can be edited and expanded into child variables,
  `launch.json` supports `promptString`/`pickString`/`command` inputs and
  compounds start member sessions concurrently with selectable per-child call
  stacks, variables, stepping, console evaluation and watches, and the Debug
  Console supports history recall and `completions` requests. Source, function,
  data and exception-filter breakpoints are handled through DAP requests and
  persisted in the workspace session file across restarts/reloads; adapter
  `runInTerminal` launches integrated terminals, runs `kind: external` commands
  detached outside the integrated terminal, and removes inherited env vars set
  to null; `startDebugging` resolves launch inputs and inline or named
  compounds into concurrent child sessions, while other reverse DAP requests
  are declined cleanly; compound child sessions page variables and
  `preLaunchTask` runs named shell/process tasks from `tasks.json` (including
  nested `dependsOn` and compound task chains, with `dependsOrder: "sequence"`
  barriers and `"parallel"` fan-out in concurrent task terminals, per-task
  `windows`/`osx`/`linux` command/args/options overrides, and local
  `problemMatcher` definitions/built-in `$msCompile`-style catalogs producing
  Problems diagnostics) or extension task providers before launch, though
  extension-provider `dependsOn` composition is not implemented; `command`
  inputs require an extension-host command.
- Editor groups support nested horizontal/vertical grids (Split Editor Right/
  Down). Language features depend on the configured LSP server or extension
  provider. Folding and syntax resynchronization are heuristic in some cases.
- Git is CLI-based; workspace search has file/result limits; the terminal is a
  focused VT100 implementation.
- Linux/X11 is the primary tested platform. macOS is experimental, Windows is
  unverified, and remote/SSH development is not supported.

Open an issue
for gaps that matter to your workflow.

## License

bucode is licensed under **GPL-3.0-or-later**, as is BUI. See
[LICENSE](LICENSE). Third-party licenses are listed in
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
