# bucode

**VS Code, rebuilt on [BUI](https://github.com/ppmpreetham/BUI)** — a native
code editor in Rust, drawn by the UI engine behind Blender instead of
Electron, Chromium and the DOM.

Inspired by [rscode](https://github.com/rokartur/rscode) (VS Code rebuilt in
Rust on GPUI), bucode takes the same idea to BUI's GPUI-compatible Rust API:
one native process, real widgets, no webview.

![bucode editing its own source](docs/screenshots/editor.png)

## Status

**bucode 0.2.0** is a heavy native workbench: rope-backed documents with
TextMate highlighting, an LSP client, a PTY terminal, git source control, a
file watcher, async workspace search, a bottom panel, and a Bun extension host
that runs folders of VS Code-style extensions.

It is still not a 1:1 VS Code port — there is no debugger/DAP, the extension
host implements a focused subset of the `vscode` API, and there is no
marketplace. See [Roadmap and gaps](#roadmap-and-gaps).

## What works

### Workbench

- **Native window** with a client-side title bar: app icon, working menus
  (File, Edit, Selection, View, Go, Help), command-centre title and window
  buttons (`WindowDecorations::Client`).
- **Activity bar / sidebar**: Explorer (lazy folder tree, conflicts-ignored
  names such as `.git`, `node_modules`, `target`, reveal-on-open), Search
  (async workspace search, grouped results, click-through), Source Control
  (branch, changed files, stage/unstage, commit message, discard with
  confirmation, refresh), and Extensions.
- **Themes**: Dark Modern, Light Modern and High Contrast via CSS variables
  (`workbench.colorTheme`), switchable from the palette (`Color Theme`,
  `Ctrl+K Ctrl+T`) or the CLI screenshot `--state light`.
- **Settings and keybindings**: JSONC user settings at
  `<config>/User/settings.json` (merged with `<workspace>/.vscode/settings.json`),
  user keybindings at `<config>/User/keybindings.json` (chords, `when`
  contexts); both reload when saved. `Ctrl+,` opens settings.
- **Session restore**: open tabs, active tab, cursor and scroll positions are
  saved per workspace root and restored on the next launch.
- **Bottom panel** (`Ctrl+J`): Problems (diagnostics from every open document),
  Output (LSP/extension log), and Terminal.
- **Command palette** (`Ctrl+Shift+P`), **Quick Open** (`Ctrl+P`), **Go to
  Line/Column** (`Ctrl+G`), **Go to Symbol in Editor** (`Ctrl+Shift+O`), input
  prompts and confirmation dialogs.
- **Status bar**: git branch, status messages, cursor line/column, indentation,
  encoding, EOL, language, and extension-contributed items.
- **Welcome page** when nothing is open.

### Editor

- **Rope-backed text storage** (`model/rope.rs`): chunked rope
  (8 KiB target / 16 KiB max chunks) with lazy char/newline tables. Opening a
  25 MiB file takes ~100 ms; mid-file edits are tens to hundreds of
  microseconds; saves run at ~1 GB/s ([large-file results](bench/RESULTS_LARGE_FILES.md)).
- **TextMate syntax highlighting** via syntect + two-face (`extra_newlines`),
  with per-line parse-state caching, a bounded token cache and resync on far
  jumps. Covers Rust, Python, JavaScript, TypeScript, JSON, TOML, YAML,
  Markdown, C, C++, Go, Java, HTML, CSS, Shell, Ruby, PHP, SQL, Lua, C#,
  Swift and XML. Syntax is disabled above 150,000 lines / 8 MB to keep huge
  files responsive.
- **Editing**: selection, typing, paste, auto-closing brackets/quotes and pair
  backspace, auto-indent (including Enter between `{}`), line comment toggle
  (`Ctrl+/`), Tab/Shift+Tab indentation, word/line/document motion, mouse
  drag selection, double-click word selection, undo/redo with typing
  coalescing, copy/cut/paste, save/save-as.
- **Word wrap** (`editor.wordWrap`): display-column wrapping with tab stops;
  clicks, selections, find highlights, diagnostics, brackets and the cursor
  map through wrapped rows; disabled above 50,000 lines.
- **Code folding**: brace-based folds for C-like languages, indentation for
  Python/YAML; gutter chevrons, `Toggle Fold` (`Ctrl+K Ctrl+L`), `Fold All`
  (`Ctrl+K Ctrl+0`), `Unfold All` (`Ctrl+K Ctrl+J`); navigating into a folded
  region unfolds it.
- **Multi-cursor**: Alt+Click, `Add Cursor Above` (`Ctrl+Alt+Up`), `Add Cursor
  Below` (`Ctrl+Alt+Down`); typing, Return, Backspace and Delete apply at
  every cursor; arrows/Home/End move all cursors; Escape collapses them.
- **Brackets**: matching bracket highlight boxes (string/comment aware enough
  for common code); bracket auto-closing and pair backspace.
- **Minimap** (`editor.minimap.enabled`): cached per document version and
  scroll, click to jump.
- **Find and replace** (`Ctrl+F`, `Ctrl+H`): incremental query, case toggle,
  match counter, next/previous, replace current and replace all.
- **Diagnostics**: LSP squiggles in the editor and entries in the Problems
  panel.
- **LSP integration**: completion popup (`Ctrl+Space`), hover popup (`Ctrl+K
  Ctrl+I`), Go to Definition (`F12`), document symbols (`Ctrl+Shift+O`),
  Format Document (`Shift+Alt+F`) and format-on-save.
- **Auto-save** (`files.autoSave`): `afterDelay` version-guarded background
  timers or `onFocusChange`; skipped for untitled buffers.
- Tabs with active indicator, dirty dot, close button and close confirmation
  (Save / Don't Save / Cancel), breadcrumbs, line numbers, current-line
  highlight, solid cursor, scrollbar and keyboard/wheel scrolling with
  cursor-into-view.

### Services

- **LSP client** (`services/lsp.rs`, `workbench/lsp.rs`): stdio JSON-RPC with
  Content-Length framing, initialize handshake, incremental document sync
  using UTF-16 offsets, diagnostics, completion, hover, definition, document
  symbols and formatting. Servers are auto-detected on `PATH` for Rust
  (`rust-analyzer`), C/C++ (`clangd`), Go (`gopls`) and TypeScript/JavaScript
  (`typescript-language-server --stdio`), or configured per language with
  `bucode.lspServers`. Servers are shut down when files/folders close.
- **Integrated terminal** (`services/pty.rs`, `model/terminal.rs`):
  portable-pty shell session, VT100 screen/cursor/colour model, keyboard
  input, resize handling, scrollback, bottom-panel Terminal tab (``Ctrl+` ``).
- **Git SCM** (`model/git.rs`, `workbench/git.rs`): branch and status from the
  `git` CLI, staged/unstaged groups, stage/unstage/commit/discard, refreshed
  on file-watcher events.
- **File watcher** (`services/watcher.rs`): recursive `notify` watcher on the
  workspace; refreshes the tree, reloads clean open buffers changed on disk,
  keeps dirty buffers with a status warning, and reloads workspace settings
  when `.vscode/settings.json` changes.
- **Async search**: workspace search runs on worker threads with exclude
  globs (`bucode.searchExclude` / `search.exclude`), generation counters drop
  stale results.
- **Bun extension host** (`services/exthost.rs`, `services/exthost/host.js`,
  `services/exthost/vscode-shim.js`): spawns `bun` running an embedded host
  and `vscode` shim, communicating over newline-delimited JSON. Extensions
  are folders with `package.json` (`name`, `version`, `main`,
  `activationEvents`, `contributes.commands`) and a JS entry that
  `require('vscode')`; they load from `<config>/extensions/` and
  `<workspace>/.bucode/extensions/`. Contributed commands run from the
  palette; `*` and `onStartupFinished` extensions activate lazily, others on
  command (`onCommand:<id>`). The shim exposes `commands`, `window`
  (active editor, edits, messages, status bar items), `workspace`
  (configuration, text documents), `languages`, `extensions`, `env`, and
  common value types (`Uri`, `Position`, `Range`, `Selection`, `TextEdit`,
  `WorkspaceEdit`, `EventEmitter`, `Disposable`, diagnostics types). Edits
  flow back to open buffers and are acknowledged.

## Install and run

Requirements:

- Rust 1.88+ (edition 2024)
- CMake and a C compiler (BUI builds its C kit on first compile)
- Linux: X11 headers (`libx11-dev` / `libX11-devel`); macOS: Xcode tools
- Optional: `git`, language servers on `PATH`, and `bun` for extensions

```sh
cargo run --release            # opens the current folder
cargo run --release -- .       # or a specific folder / file
```

The first build compiles BUI's C engine; later builds are incremental.

### CLI

```text
bucode [PATH]                 open a file or folder (default: current folder)
bucode --screenshot FILE [--state STATE] [PATH]
                              render headlessly to a PNG
                              states: editor, palette, quickopen, find, select,
                                      search, welcome, light
bucode --version
bucode --help
```

### Shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+P` | Go to File (Quick Open) |
| `Ctrl+Shift+P` | Show All Commands |
| `Ctrl+B` | Toggle Side Bar |
| `Ctrl+Shift+E` | Show Explorer |
| `Ctrl+Shift+F` | Show Search |
| `Ctrl+Shift+G` | Show Source Control |
| `Ctrl+J` | Toggle Panel |
| `Ctrl+Shift+M` | Problems |
| ``Ctrl+` `` | Toggle Terminal |
| `Ctrl+,` | Open Settings (JSON) |
| `Ctrl+K Ctrl+T` | Color Theme |
| `Ctrl+S` / `Ctrl+Shift+S` | Save / Save As |
| `Ctrl+N` | New Text File |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous editor tab (wraps) |
| `Ctrl+W` | Close Editor |
| `Ctrl+F` / `Ctrl+H` | Find / Replace (`Enter` next, `Shift+Enter` previous, `Esc` close) |
| `Ctrl+G` | Go to Line/Column (`line` or `line:column`) |
| `Ctrl+Shift+O` | Go to Symbol in Editor |
| `F12` | Go to Definition |
| `Ctrl+Space` | Trigger Suggest (completion) |
| `Ctrl+K Ctrl+I` | Show Hover |
| `Shift+Alt+F` | Format Document |
| `Ctrl+Z` / `Ctrl+Y` / `Ctrl+Shift+Z` | Undo / Redo |
| `Ctrl+A`, `Ctrl+C`, `Ctrl+X`, `Ctrl+V` | Select All, Copy, Cut, Paste |
| `Ctrl+/` | Toggle Line Comment |
| `Ctrl+←/→`, `Ctrl+Home/End` | Word / document motion |
| `Tab` / `Shift+Tab` | Indent / outdent lines |
| `Alt+Click` | Add cursor |
| `Ctrl+Alt+Up` / `Ctrl+Alt+Down` | Add cursor above / below |
| `Esc` | Collapse multi-cursor / close overlay or find |
| `Ctrl+K Ctrl+L` | Toggle Fold |
| `Ctrl+K Ctrl+0` / `Ctrl+K Ctrl+J` | Fold All / Unfold All |

User shortcuts go in `<config>/User/keybindings.json`:

```json
[
  { "key": "ctrl+alt+p", "command": "view.command_palette" },
  { "key": "ctrl+k ctrl+l", "command": "editor.toggle_fold", "when": "editorTextFocus" }
]
```

`key` accepts chords separated by spaces; `when` supports `editorTextFocus`
and `findInputFocus` (negate with `!`). Command ids are the ones in
`src/model/commands.rs` and the palette.

### Settings

`<config>/User/settings.json` is JSONC (comments allowed) and is merged over
`<workspace>/.vscode/settings.json`. `<config>` is `$BUCODE_CONFIG_DIR`, else
`$XDG_CONFIG_HOME/bucode`, else `~/.config/bucode`.

| Setting | Default | Notes |
|---|---|---|
| `workbench.colorTheme` | `"Dark Modern"` | `"Dark Modern"`, `"Light Modern"`, `"High Contrast"` (aliases: `light`, `hc`) |
| `editor.wordWrap` | `false` | `true`/`false` or `"on"`/`"off"`; off above 50,000 lines |
| `editor.minimap.enabled` | `true` | Minimap column |
| `editor.lineNumbers` | `true` | `true`/`false` (or `"on"`/`"off"`) |
| `breadcrumbs.enabled` | `true` | Breadcrumb row above the editor |
| `files.autoSave` | `"off"` | `"off"`, `"afterDelay"`, `"onFocusChange"` |
| `files.autoSaveDelay` | `1000` | Milliseconds before an `afterDelay` save |
| `editor.formatOnSave` | `false` | Format through LSP before writing when a server is ready |
| `bucode.filesExclude` / `files.exclude` | `[]` / `{}` | Extra names/dirs ignored by the tree and search |
| `bucode.searchExclude` / `search.exclude` | `[]` / `{}` | Extra names ignored by workspace search |
| `bucode.terminalShell` / `terminal.integrated.shell` | `$SHELL` | Shell for the integrated terminal |
| `bucode.lspServers` | `{}` | Map language id → argv array, e.g. `{"python": ["python3", "-m", "pyright"]}`; empty = auto-detect |

### Extensions

Place an extension folder under `<config>/extensions/<id>/` or
`<workspace>/.bucode/extensions/<id>/`:

```text
my-ext/
  package.json    { name, version, main, activationEvents: ["onCommand:my.hello"],
                    contributes: { commands: [{ command: "my.hello", title: "Hello" }] } }
  extension.js    const vscode = require('vscode');
                  exports.activate = (ctx) => {
                    ctx.subscriptions.push(vscode.commands.registerCommand('my.hello',
                      () => vscode.window.showInformationMessage('hello from bucode')));
                  };
```

Requires `bun` on `PATH`. The host is started lazily when an extensions
directory containing a subfolder exists, or when settings/workspace changes
require it; no npm install or network access is used. The Extensions sidebar
lists loaded extensions, and contributed commands appear in the palette.
A ready-to-copy example lives in
[`examples/extensions/hello-bucode/`](examples/extensions/hello-bucode/);
copy it into `<workspace>/.bucode/extensions/` and run
**Hello: Hello from bucode** or **Hello: Insert Timestamp** from the palette.

## Screenshots

<details>
<summary>Command palette, find, search, quick open, selection, light theme, welcome</summary>

| | |
|---|---|
| ![Command palette](docs/screenshots/palette.png) | ![Find widget](docs/screenshots/find.png) |
| ![Search panel](docs/screenshots/search.png) | ![Quick open](docs/screenshots/quickopen.png) |
| ![Select all](docs/screenshots/select.png) | ![Light theme](docs/screenshots/light.png) |
| ![Welcome](docs/screenshots/welcome.png) | |

</details>

## Benchmarks

Against the official **rscode 1.151.0.5** release and **VS Code 1.150.0** on
Linux in a matched configuration: all three open the same folder (the rscode
checkout, 2,787 files / 723 dirs), get fresh isolated profiles, load **no
bundled extensions** (VS Code's built-in extensions dir is empty; rscode keeps
only its two theme-only packages needed to open a window), and install and
activate the **same test extension** (`bench/fixtures/extensions/bench-first-call`),
so every editor starts an extension host during the measured launch. Runs use
a private Xvfb display (real X11 windows, software rendering; never headless,
never the live desktop), 6 startup rounds + 3 long 60–90 s idle rounds, and
3 typing rounds × 30 keys; load 1.6–3.1.

| Metric | bucode 0.2.0 | rscode 1.151.0.5 | VS Code 1.150.0 |
|---|---:|---:|---:|
| First window (s) | **0.03** | 0.63 | 0.39 |
| Ready (s) | **0.17** | 1.10 | 3.99 |
| Extension first answer (s) | **0.05** | 0.89 | 1.53 |
| CPU until ready (s) | **0.23** | 1.16 | 6.50 |
| Quit (s) | **0.06** | 0.12 | 1.01 |
| Idle CPU (% of a core) | **0.0** | 0.43 | 0.20 |
| Peak RSS (MiB) | **82** | 317 | 1,754 |
| PSS at idle (MiB) | **63** | 208 | 666 |
| PSS excluding VS Code agent host (MiB) | **63** | 208 | 519 |
| Extension host PSS (MiB) | **38** | 53 | 52 |
| Typing to first paint, median (ms) | **4.88** | 30.50 | 8.78 |
| Typing to first paint, p95 (ms) | **7.39** | 36.49 | 15.05 |
| Processes at idle | **2** | 2 | 12 |
| inotify watches at idle | **722** | 725 | 758 |

bucode 0.2 runs one native process plus the Bun extension host (2 processes,
host 38 MiB PSS): 0.17 s to ready, extension first answer in 0.05 s, 0.23
CPU-s, 82 MiB peak RSS, 63 MiB PSS at idle, 0.0% idle CPU, 0.06 s to quit and
4.88 ms median typing-to-paint. That is **23× faster to ready** and **21×
lower peak RSS** than VS Code (29× lower CPU to ready, 10.6× lower PSS, 8.2×
lower excluding VS Code's built-in AI agent host, 16× faster quit, 1.8× faster
typing), and **6.3× faster to ready**, **3.9× lower peak RSS**, **3.3× lower
PSS**, **2.0× faster quit**, **6.3× faster typing** than rscode. rscode stays
ahead of VS Code on ready (3.6×), CPU (5.6×), peak RSS (5.5×), PSS (3.2×;
2.5× excluding agent host), extension answer (1.7×) and quit (8.2×); VS Code
maps its first window sooner (0.39 vs 0.63 s), idles lower (0.20% vs 0.43%)
and paints typing faster (8.78 vs 30.50 ms median). Full tables, spreads,
package sizes, the earlier as-shipped run and caveats:
[bench/RESULTS.md](bench/RESULTS.md). Method, definitions and reproduction:
[bench/README.md](bench/README.md); large-file and scroll micro-benchmarks:
[bench/RESULTS_LARGE_FILES.md](bench/RESULTS_LARGE_FILES.md); flame graphs and
optimization results:
[bench/RESULTS_OPTIMIZATIONS.md](bench/RESULTS_OPTIMIZATIONS.md).

## Architecture

The repository follows rscode's split between **models** (plain data, no UI)
and the **workbench** (one view per window that owns everything and draws it),
with background **services** reached through BUI's `ui_sender` channel:

```text
src/
  main.rs                 binary entry
  lib.rs                  crate root
  app.rs                  CLI, fonts, native window, headless screenshots
  model/                  plain data, no bucode UI dependency
    rope.rs               chunked rope (8 KiB target, 16 KiB max chunks)
    document.rs           rope-backed text, cursor, selection, edits, undo, find
    syntax.rs             syntect/two-face TextMate highlighter + caches
    viewmap.rs            word-wrap/folding row layout + fold detection
    workspace.rs          folder tree, file index, git branch, search
    settings.rs           JSONC settings, themes, config dirs
    keymap.rs             chords, when contexts, user keybindings
    session.rs            per-workspace session save/restore
    git.rs                git status parsing
    terminal.rs           VT100 terminal model
    fuzzy.rs              fuzzy matching and ranking
    commands.rs           command registry
  services/               background workers and integrations
    lsp.rs                stdio JSON-RPC LSP client
    pty.rs                portable-pty terminal sessions
    watcher.rs            recursive notify file watcher
    persist.rs            debounced file writer
    exthost.rs            Bun extension host supervisor
    exthost/host.js       embedded extension host
    exthost/vscode-shim.js embedded `vscode` API subset
  workbench/              BUI views (impl Workbench blocks)
    mod.rs                state, commands, geometry, autosave, threads/glue
    titlebar.rs           title bar and dropdown menus
    sidebar.rs            activity bar, explorer, search, extensions
    git.rs                Source Control panel
    editor.rs             tabs, breadcrumbs, row-based viewport, keys/mouse
    lsp.rs                diagnostics, completion, hover, symbols, formatting
    panel.rs              Problems / Output / Terminal panel
    extensions.rs         extension host bridge
    overlay.rs            command palette, quick open, input, confirm
    statusbar.rs          status bar
    theme.css             Dark Modern / Light / High Contrast CSS variables
```

More detail, invariants and trade-offs: [ARCHITECTURE.md](ARCHITECTURE.md).

## Tests

```sh
cargo test
```

Covers 103 model/service unit tests, 7 extension-host integration tests
(`tests/exthost.rs`, real Bun host + shim) and 20 headless end-to-end tests
(`tests/workbench.rs`) that drive the real window, layout, keys and mouse
events: editing, undo/redo, save, tabs and confirmation, explorer, search,
palette, quick open, find/replace, go to line, diagnostics/completion/hover/
definition/format/go-to-symbol through the mock LSP server, terminal, git,
settings reload, session restore, word wrap, folding, multi-cursor, auto-save,
tab cycling, and extension host commands.

Visual checks can be regenerated with:

```sh
cargo run --release -- --screenshot docs/screenshots/editor.png src/model/document.rs
cargo run --release -- --screenshot docs/screenshots/palette.png --state palette src/model/document.rs
cargo run --release -- --screenshot docs/screenshots/light.png --state light src/model/document.rs
```

## Roadmap and gaps

Implemented since 0.1: rope storage, TextMate highlighting, settings/
keybindings/themes/session, LSP, PTY terminal, git SCM, file watcher, async
search, bottom panel, Bun extension host, replace, brackets, minimap,
auto-save, go-to-symbol, word wrap, folding, multi-cursor.

Still missing or approximate:

- **Debugger / DAP**: not implemented.
- **Extensions**: no marketplace/installer; the `vscode` shim covers a focused
  subset (no debug API, no full event set, no webviews, no language feature
  providers, no task/terminal API); extension activation latency is not tuned.
- **Editor**: no split editor groups, tab reordering or overflow scrolling, no
  code actions/rename/references, no snippet engine, no IME in custom prompt
  fields; find is single-line and capped at 2,000 matches; folds are heuristic
  (brace/indent) and wrap/fold are disabled above 50,000 lines; syntax
  resync across far jumps may mis-colour multi-line constructs.
- **Services**: git is CLI-based (stage/unstage/commit/discard only, no
  history/branch UI); workspace search caps results and skips files over
  512 KiB and >20,000 files; LSP auto-detect covers five servers; terminal is
  a focused VT100 subset; no remote/SSH development.
- **Platform**: developed and tested on Linux/X11 (and headless Xvfb); macOS
  is experimental, Windows unverified; packaging/installers not built.
- **Native close** closes the window without prompting for dirty buffers;
  only closing tabs prompts.

## License

bucode is licensed under **GPL-3.0-or-later**, because it links BUI, which is
GPL-3.0-or-later. See [LICENSE](LICENSE). Third-party components and their
licenses are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
