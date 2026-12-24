# bucode

**VS Code, rebuilt on [BUI](https://github.com/ppmpreetham/BUI)** — a native
code editor in Rust, drawn by the UI engine behind Blender instead of
Electron, Chromium and the DOM.

Inspired by [rscode](https://github.com/rokartur/rscode) (VS Code rebuilt in
Rust on GPUI), bucode takes the same idea to BUI's GPUI-compatible Rust API:
one native process, real widgets, no webview.

![bucode editing its own source](docs/screenshots/editor.png)

## Status

This is the first milestone: a working native workbench and code editor.
It is **not** yet a 1:1 VS Code port — there is no extension host, terminal,
debugger or language server yet. See [Roadmap](#roadmap-toward-rscode).

### What works

- **Native window** with a client-side title bar: app icon, working menus
  (File, Edit, Selection, View, Go, Help), command-centre title and
  minimize / maximize / close buttons (`WindowDecorations::Client`).
- **Explorer**: lazily loaded folder tree (directories first, ignored folders
  such as `.git`, `node_modules`, `target`), file-type badges, expand/collapse,
  click to open, reveal-on-open.
- **Search panel** (`Ctrl+Shift+F`): workspace text search with grouped results;
  click a hit to open the file at that line.
- **Editor area**
  - Tabs with active indicator, dirty dot, close button, close confirmation
    (Save / Don't Save / Cancel).
  - Breadcrumbs, line numbers, current-line highlight, solid cursor, selection
    highlight, find-match highlights.
  - **Syntax highlighting** for Rust, Python, JavaScript, TypeScript, JSON,
    TOML, YAML, Markdown, C, C++, Go, Java, HTML, CSS and Shell, with a
    stateful line lexer (block comments, Python triple strings, JS template
    literals and Markdown fences carry across lines).
  - **Editing**: typing and paste with newline normalisation, auto-closing
    brackets and quotes (with overtype and pair backspace), auto-indent
    (including "type Enter between `{}`"), line comment toggle (`Ctrl+/`),
    Tab / Shift+Tab line indentation, Backspace/Delete, word/line/file motion
    (`Ctrl+←/→`, `Home`/`End`, `Ctrl+Home`/`Ctrl+End`, `PageUp`/`PageDown`),
    mouse click, drag selection, double-click word selection, Shift-selection,
    select all.
  - **Undo/redo** with coalesced typing runs (`Ctrl+Z`, `Ctrl+Y`,
    `Ctrl+Shift+Z`), copy/cut/paste (`Ctrl+C/X/V`), save (`Ctrl+S`) and
    save-as (`Ctrl+Shift+S`, prompts for a path for untitled files).
  - **Find widget** (`Ctrl+F`): incremental query, case-sensitivity toggle
    (`Aa`), match counter, next/previous (`Enter` / `Shift+Enter`), Escape to
    return to the editor, prefill from a single-line selection.
  - **Go to Line/Column** (`Ctrl+G`).
  - Mouse wheel / Shift+wheel scrolling with clamping, scrollbar track paging,
    cursor kept in view.
- **Command palette** (`Ctrl+Shift+P`): fuzzy search over the command registry with
  keybinding hints.
- **Quick Open** (`Ctrl+P`): fuzzy search over the workspace file index.
- **Side bar** toggle (`Ctrl+B`), Explorer (`Ctrl+Shift+E`), Search
  (`Ctrl+Shift+F`); Source Control and Extensions show placeholders.
- **Status bar**: git branch (read from `.git/HEAD`), status messages, cursor
  position, indentation, encoding, EOL and language.
- **Welcome page** when nothing is open.
- **Headless screenshots** and **end-to-end tests** that drive the real window,
  layout, keys and mouse events.

## Install and run

Requirements:

- Rust 1.88+ (edition 2024)
- CMake and a C compiler (BUI builds its C kit on first compile)
- Linux: X11 headers (`libx11-dev` / `libX11-devel`); macOS: Xcode tools

```sh
cargo run --release            # opens the current folder
cargo run --release -- .       # or a specific folder / file
```

The first build compiles BUI's C engine; later builds are incremental.
A release binary is about 9 MB.

### CLI

```text
bucode [PATH]                 open a file or folder (default: current folder)
bucode --screenshot FILE [--state STATE] [PATH]
                              render headlessly to a PNG
                              states: editor, palette, quickopen, find, select,
                                      search, welcome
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
| `Ctrl+S` / `Ctrl+Shift+S` | Save / Save As |
| `Ctrl+N` | New Text File |
| `Ctrl+W` | Close Editor |
| `Ctrl+F` | Find (`Enter` next, `Shift+Enter` previous, `Esc` close) |
| `Ctrl+G` | Go to Line/Column (`line` or `line:column`) |
| `Ctrl+Z` / `Ctrl+Y` / `Ctrl+Shift+Z` | Undo / Redo |
| `Ctrl+A`, `Ctrl+C`, `Ctrl+X`, `Ctrl+V` | Select All, Copy, Cut, Paste |
| `Ctrl+/` | Toggle Line Comment |
| `Ctrl+←/→`, `Ctrl+Home/End` | Word / document motion |
| `Tab` / `Shift+Tab` | Indent / outdent lines |

## More screenshots

<details>
<summary>Command palette, find, search, selection, welcome</summary>

| | |
|---|---|
| ![Command palette](docs/screenshots/palette.png) | ![Find widget](docs/screenshots/find.png) |
| ![Search panel](docs/screenshots/search.png) | ![Select all](docs/screenshots/select.png) |
| ![Welcome](docs/screenshots/welcome.png) | |

</details>

## Benchmarks

Against the official **rscode 1.151.0.5** release and **VS Code 1.150.0** on
Linux (private Xvfb, warm cache, 6 startup rounds + 3 long 60–90 s idle
rounds). All three opened the same folder — rscode's repository checkout —
using rscode's own definitions for first window, ready, CPU, memory and quit:

| Metric | bucode 0.1.0 | rscode 1.151.0.5 | VS Code 1.150.0 |
|---|---:|---:|---:|
| First window (s) | 0.02 | 0.75 | 0.38 |
| Ready (s) | 0.05 | 2.08 | 4.40 |
| CPU until ready (s) | 0.03 | 2.46 | 10.45 |
| Quit (s) | 0.06 | 0.19 | 1.16 |
| Idle CPU (% of a core) | 0.0 | 0.47 | 0.17 |
| Peak RSS (MiB) | 27 | 381 | 1,975 |
| PSS at idle (MiB) | 23 | 315 | 722 |
| Processes at idle | 1 | 2 | 12 |
| Extension host PSS (MiB) | — | 89 | 81 |

bucode is one process with no extension host, file watcher or language
services yet: those numbers show the floor of the BUI stack, not parity at
equal work. rscode is ahead of VS Code here on ready time (2.1×), CPU to ready
(4.3×), peak RSS (5.2×) and quit (6.2×); VS Code maps its first window sooner
and idles slightly lower on this machine.

Full tables, spread across rounds, package sizes, a cross-check against
rscode's published macOS numbers and caveats: [bench/RESULTS.md](bench/RESULTS.md).
Method, definitions and reproduction: [bench/README.md](bench/README.md);
run it with `bench/run.sh`.

## Architecture

The repository follows rscode's split between **models** (plain data, no UI)
and the **workbench** (one view per window that owns everything and draws it):

```text
src/
  main.rs                 binary entry
  lib.rs                  crate root
  app.rs                  CLI, fonts, native window, headless screenshots
  model/                  plain data, no bucode UI dependency
    document.rs           text buffer, cursor, selection, edits, undo/redo, find
    syntax.rs             language detection and stateful line lexer
    workspace.rs          folder tree, file index, git branch, text search
    fuzzy.rs              fuzzy matching and ranking for palette / quick open
    commands.rs           command registry
  workbench/              BUI views (impl Workbench blocks)
    mod.rs                Workbench state, commands, geometry, root render
    titlebar.rs           title bar and dropdown menus
    sidebar.rs            activity bar, explorer, search panel, placeholders
    editor.rs             tabs, breadcrumbs, virtualized editor, find, keys/mouse
    overlay.rs            command palette, quick open, input prompts, confirm
    statusbar.rs          status bar
    theme.css             Dark Modern-inspired stylesheet
```

The benchmark harness lives in `bench/` and the headless tests in
`tests/workbench.rs`.

Key points:

- **Model/view boundary**: `model/*` never imports `blenderui` and has no
  window state; all model unit tests run in milliseconds.
- **Single owner**: `Workbench` owns the workspace, documents, focus, overlays
  and geometry. Views are `impl Workbench` blocks split one file per part.
- **Commands**: menus, the palette and keybindings all execute
  `Workbench::execute_command`.
- **Editor rendering**: only visible lines are built, as HTML elements styled
  by the bundled JetBrains Mono font and syntax token classes; cursor,
  selection, find highlights, gutter and scrollbar are absolutely positioned
  layers. The monospace advance is measured at startup with a hidden probe so
  click-to-cursor and highlight rectangles stay aligned with the text.
- **Text positions** are character columns (not bytes) with tabs expanded to
  4-column stops for display; byte offsets exist only inside the lexer and
  file I/O.
- **Events**: one root `on_key_down` dispatches by focus area (editor, find,
  search, explorer, palette, input, confirm); mouse handlers convert window
  coordinates through the geometry stored during the last render.
- **Headless tests**: `Application::headless()` opens the real window, runs the
  real layout and renderer, and lets tests send keys, clicks, drags and wheel
  events and assert on the model (`tests/workbench.rs`).

More detail, invariants and known trade-offs are in
[ARCHITECTURE.md](ARCHITECTURE.md).

## Tests

```sh
cargo test          # 34 model unit tests + 6 headless end-to-end tests
```

The headless tests cover: opening a file, click-to-cursor, typing, undo/redo
coalescing, auto-closing pairs and pair backspace, toggle line comment, saving,
explorer clicks, tabs, dirty-close confirmation (cancel and save), quick open,
command palette, sidebar toggle, find widget navigation, go to line, search
panel results and click-through, mouse drag selection, multi-line selection,
wheel scrolling, cursor-into-view after `Ctrl+End`, menus, new untitled file +
save-as.

Visual checks can be regenerated with:

```sh
cargo run -- --screenshot docs/screenshots/editor.png src/model/document.rs
cargo run -- --screenshot docs/screenshots/palette.png --state palette src/model/document.rs
```

## Roadmap toward rscode

rscode is a 1:1 port of VS Code 1.151 with VS Code's own extension host
running on Bun, a compatibility ledger, pixel checks and packages for three
platforms. bucode today is the editor core, not that port. Natural next steps,
roughly in dependency order:

1. **Async I/O and file watching**: read/save/search off the UI thread (BUI's
   `App::send` / `ui_sender` channel) and refresh the tree on external changes.
2. **Editor depth**: multi-cursor, code folding, word wrap, bracket matching,
   comment toggle, auto-closing pairs, replace-in-find, minimap, tab overflow,
   drag-and-drop tabs, split editor groups.
3. **Grammars**: TextMate grammars and tree-sitter for VS Code-grade
   highlighting (the current lexer is hand-written per language).
4. **Workbench services**: settings and keybinding JSON with layers, session
   restore, recent workspaces, theme selection, problems/output/terminal
   panels (pty), SCM integration, debugger, LSP client.
5. **Extensions**: a Bun/Node extension host speaking VS Code's RPC protocol,
   so unmodified VS Code extensions can run — the piece that makes rscode
   "VS Code" rather than a lookalike.
6. **Packaging**: installers and release archives for Linux, macOS and Windows.

## License

bucode is licensed under **GPL-3.0-or-later**, because it links BUI, which is
GPL-3.0-or-later. See [LICENSE](LICENSE). Third-party components and their
licenses are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
