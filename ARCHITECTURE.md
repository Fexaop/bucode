# Architecture

The map of bucode: what is where, which rules hold everywhere, and what to know
before changing a part. It follows the layering rscode uses (models separate
from the UI, commands as the single path for actions), adapted to BUI, with
background services bridged through BUI's `ui_sender`.

## What the app is

bucode is a native code editor in Rust drawn with BUI (the Blender UI engine
decoupled from Blender). It is one native UI process: the BUI window owns the
layout, input and drawing; there is no Electron, webview, DOM or JavaScript UI
runtime. Heavy work runs on Rust worker threads, native CLIs (`git`,
language servers, portable-pty shells), and an optional Bun subprocess for
extensions.

Version 0.2 is a heavy workbench: rope documents, TextMate syntax, LSP and
extension language providers, inline-completion ghost text, a DAP debugger
(breakpoints, call stack, variables, watch, Debug Console), terminal and
pseudoterminal/custom-execution tasks, chat participants, git, watcher, async
search, bottom panel, Bun extension host, split editor groups, extension tree
views/webview views/panels, custom editors, Open VSX marketplace/VSIX
installs, wrap, folding and multi-cursor. It is not yet a 1:1 VS Code port
(focused `vscode` shim, approximate workbench affordances).

## Crate layout

One crate, three layers, plus process glue:

| Path | Owns |
|---|---|
| `src/model/` | Plain data and algorithms. No `blenderui` imports, no window state. |
| `src/model/rope.rs` | Chunked `Rope` (8 KiB target, 16 KiB max), char/newline prefix tables, lazy chunk splitting. |
| `src/model/document.rs` | Rope-backed `TextDocument`: cursor, selection, edits, coalescing undo/redo, find, incremental `DocumentChange` log (UTF-16 offsets), bracket matching, language-configured comments/auto-closing/indentation/on-enter/word rules, save/load. |
| `src/model/syntax.rs` | `Language`, `Token`, `SyntaxHighlighter`: syntect/two-face TextMate grammars, per-line `(ParseState, ScopeStack)` cache, bounded token cache, bounded resync on far jumps, manifest+runtime `LanguageConfiguration` compilation/merge. |
| `src/model/viewmap.rs` | `WrapLayout` mapping logical lines to display rows; display-column wrapping; fold range detection (braces with string/comment skipping; indentation for Python/YAML); fold-aware rows. |
| `src/model/workspace.rs` | Lazy folder tree, file index, excludes, git branch read, text search. |
| `src/model/settings.rs` | JSONC parser, settings struct and VS Code-compatible keys, theme names, config dirs. |
| `src/model/keymap.rs` | `Chord`, chord sequences, `when` contexts (`editorTextFocus`, `findInputFocus`), user keybindings, default bindings from `COMMANDS`. |
| `src/model/session.rs` | Per-workspace session file (open files, active index, cursor, scroll). |
| `src/model/git.rs` | `git status --porcelain` parsing, staged/unstaged groups. |
| `src/model/terminal.rs` | VT100 screen/cursor/colour model with scrollback. |
| `src/model/debug.rs` | Breakpoint store, watch entries, ANSI stripping, evaluate result parsing, and legacy debug model types/tests. |
| `src/model/launch.rs` | JSONC `launch.json` parsing (`.vscode` then `.bucode`), launch variable substitution, launch/attach argument building, adapter inference. |
| `src/model/extension_state.rs` | Global and workspace extension enable/disable state. |
| `src/model/theme.rs` | Built-in color/icon themes, VS Code theme JSON and icon-theme JSON parsers. |
| `src/model/fuzzy.rs` | Subsequence fuzzy match, scoring, highlight runs, ranking. |
| `src/model/commands.rs` | `COMMANDS` table: id, title, group, keybinding. |
| `src/services/` | Background work and external integrations; talk to the UI through `UiSender`/`WeakEntity`. |
| `src/services/lsp.rs` | LSP transport and client: Content-Length framing, JSON-RPC ids, initialize, incremental sync, diagnostics/completion/hover/definition/documentSymbol/formatting, server shutdown. |
| `src/services/dap.rs` | DAP transport and client: stdio adapter spawn, Content-Length framing, typed request ids and responses, events, reverse-request refusal, shutdown. |
| `src/services/marketplace.rs` | Open VSX search and VSIX download helpers (`curl` transport). |
| `src/services/vsix.rs` | VSIX extraction, install, update and removal under `<config>/extensions`. |
| `src/services/pty.rs` | portable-pty sessions: spawn shell, reader thread, resize, write, close. |
| `src/services/watcher.rs` | Recursive `notify` watcher with debounce/generation guard, callback with changed paths. |
| `src/services/persist.rs` | Debounced session writer. |
| `src/services/exthost.rs` | Bun extension host supervisor: extract embedded host/shim, spawn `bun`, newline-delimited JSON messages, lazy/implicit activation, edit acks, language/config/chat/task/terminal/webview/custom-editor/remote-FS event wiring, shutdown. |
| `src/services/exthost/host.js` | Embedded extension host: scans extension dirs, reads `package.json`, loads modules, manages activation and the RPC loop; provider registries for languages, tasks, terminals/profiles, webview views/panels, custom editors, FS/content providers, chat/LM, and language-configuration stacks. |
| `src/services/exthost/vscode-shim.js` | Embedded `vscode` module subset: value types, namespaces (`commands`, `window`, `workspace`, `languages`, `tasks`, `chat`, `lm`, `debug`, `extensions`, `env`), disposables/events, and bridge calls for UI, language, terminal, webview, editor, and workspace features. |
| `src/workbench/` | BUI views. Every file is an `impl Workbench` block plus small helpers. |
| `src/workbench/mod.rs` | `Workbench` state, `OpenDoc`, document/tab operations, `execute_command`, config reload, autosave, session, watcher/git/exthost lifecycle, geometry/scroll, root render. |
| `src/workbench/editor.rs` | Key dispatch, tabs, breadcrumbs, row-based viewport rendering, wrap/fold rendering, multi-cursor editing, find/replace widget, pointer/wheel handlers. |
| `src/workbench/lsp.rs` | LSP server selection (`bucode.lspServers` or PATH auto-detect), lifecycle per language, request/response handling, diagnostics store, formatting, completion/hover/symbol flows. |
| `src/workbench/debug.rs` | Run and Debug view, launch-config selection, adapter resolution (`debugAdapterCommand`, `bucode.debugAdapters`, PATH), DAP session state machine, breakpoint/watch/frame UI, floating toolbar, Debug Console input. |
| `src/workbench/panel.rs` | Bottom panel tabs: Problems, Output, Debug Console, Terminal rendering and input. |
| `src/workbench/settings.rs` | Graphical Settings editor (search, User/Workspace scopes, switches/selects). |
| `src/workbench/git.rs` | Source Control panel: changed files, stage/unstage, commit, discard confirm, refresh. |
| `src/workbench/extensions.rs` | Extension host bridge: document sync, command dispatch, language providers/diagnostics/inline completions, tree/webview views and serializers, URI handlers, custom editors, terminal profiles/pseudoterminals, tasks, watches, chat, marketplace/VSIX installs, settings and debug bridges. |
| `src/workbench/sidebar.rs` | Activity bar, Explorer, Search, Run and Debug, Extensions views. |
| `src/workbench/webview.rs` | Native webview panel HTML subset and message relay. |
| `src/workbench/overlay.rs` | Command palette, quick open, input prompts, confirmation dialog. |
| `src/workbench/titlebar.rs` | Client-side title bar, menus (title + dropdown layer), window controls. |
| `src/workbench/statusbar.rs` | Status bar (git branch, messages, cursor, language, extension items). |
| `src/workbench/theme.css` | Dark Modern / Light / High Contrast stylesheet via CSS variables. |
| `src/app.rs` | CLI parsing, fonts, native window, headless screenshot mode. |
| `src/bin/largefile-bench.rs` | Large-file rope/highlight/find/save micro-benchmark binary. |
| `src/bin/scroll-bench.rs` | Scroll-frame rendering micro-benchmark binary. |
| `tests/workbench.rs` | Headless end-to-end tests driving the real window and events. |
| `tests/exthost.rs` | Integration tests against the real Bun host and embedded shim. |
| `tests/support/mock_lsp.py` | Minimal stdio LSP server for the headless LSP tests. |
| `tests/support/mock_dap.py` | Deterministic stdio DAP adapter for debugger tests (`mock` and `bucode-mock` families, JSONL request log). |
| `tests/support/mock_openvsx.py` | Local Open VSX registry mock used by marketplace tests. |
| `tests/support/make_vsix.py` | Helper that builds test `.vsix` archives. |
| `bench/` | Whole-app benchmark vs rscode and VS Code (`bench.py`, `sampler.py`, `window.py`), large-file scripts, `RESULTS*.md` and raw `results/*.tsv`. |

## Invariants

1. **Models are UI-free.** `src/model/*` never imports `blenderui`; its tests
   need no window and run in milliseconds. Anything a model needs from the UI
   (clipboard text, viewport size) is passed in by `Workbench`.
2. **`Workbench` is the only owner of UI state.** Documents, workspace,
   focus, overlays, menu, find state, search results, diagnostics, LSP map,
   terminal model, git status, extension host handle and measured geometry
   live here. Views read it during render; closures reach it through
   `cx.listener` or `cx.ui_sender()` + `cx.weak_entity()`.
3. **Commands are the single action path where one exists.** Menus, the
   command palette, extension-contributed commands and shortcuts call
   `execute_command(id)`. Direct editor operations (typing, motions) are
   model operations and also have commands where the palette exposes them.
   Default shortcuts are generated from `COMMANDS` in `model/keymap.rs`.
4. **Text positions are character columns**, not bytes. Tabs have width 4 and
   are expanded only at display/hit-test time (`display_col`,
   `raw_col_for_display`, `expand_tabs`). Byte offsets exist in syntax tokens,
   rope internals and LSP conversions; LSP positions use UTF-16 columns
   converted at the boundary (`char_col_from_utf16`).
5. **Rope edits are chunked and bounded.** `Rope::split_chunks` is a single
   bounded pass; `line_start`/`line_end` scan one chunk via prefix tables.
   `TextDocument::line()` returns `Cow<str>` borrowed inside a chunk.
6. **Render does not block on external work.** Rendering reads models and
   builds elements. LSP, PTY, git, watcher, search, autosave timers and the
   extension host run off the UI thread or in subprocesses and post closures
   through `UiSender`; generation counters reject stale results. Known
   synchronous operations: opening a file, saving, and (fast) re-wrap/fold
   layout rebuilds under 50,000 lines.
7. **Input handlers use geometry measured during the last render.** Window
   rectangle, editor viewport origin/size, gutter width and monospace advance
   are stored in `Workbench` (`geom`, `gutter_w`, `char_w`) each frame.
   Handlers never query layout.
8. **Focus is logical, not BUI widget focus.** BUI routes keys to the focused
   element and bubbles to the root `body#app`, which has the single
   `on_key_down` listener. `Workbench::focus` (`FocusArea`) decides what a key
   means; render sets BUI focus to `"app"` when nothing is focused so key
   events always reach the root.

## Rendering and events

**Root render** (`Workbench::render`):

1. Reload config if posted, refresh LSP/watcher/git/extension host hooks and
   push document sync to the extension host.
2. Run `autosave_after_render` (schedules `afterDelay` timers or saves on
   `onFocusChange` when focus left the editor).
3. Compute `Geom` from `window.viewport_size()` and layout constants
   (`TITLE_H`, `TAB_H`, `BREADCRUMB_H`, `STATUS_H`, `ACTIVITY_W`, `SIDEBAR_W`,
   `PANEL_H`). The bottom panel reduces `vp_h`; breadcrumbs change `vp_y`.
4. Measure the monospace advance using `#charprobe`; request another frame if
   needed (bounded attempts). Set `gutter_w` (line numbers setting aware) and
   refresh the active document's wrap/fold layout.
5. Build title bar → main (activity bar, sidebar, editor column with optional
   bottom panel) → status bar → menu layer → overlay layer.

**Editor viewport** (`editor.rs::render_viewport`):

- `OpenDoc.wrap` is a cached `WrapLayout` keyed by `(doc.version, wrap_cols,
  folds hash)`. It is built when word wrap is on, any fold is active, or the
  document has foldable ranges (fold-only layout uses a fast one-row-per-line
  path). Above `MAX_WRAP_LINES = 50_000` wrapping/folding are disabled.
- The layout is temporarily moved out during the frame so the document can be
  borrowed mutably for `highlight_line` while row data is read.
- Visible rows are `first_row..=last_row`; for each row a `RowView` holds the
  logical line, segment `[start_col, end_col)`, `foldable`/`folded` flags and
  an `Rc<String>` of the line text (shared across wrapped rows). Rows are
  `div.code-line.code` with id `code-row-{row}`, positioned at
  `(gutter_w + TEXT_PAD - scroll_x, row * LINE_H - scroll_y)`.
- Syntax tokens (byte ranges in the full line) are clipped to the row segment
  and emitted as one `span` per run; tabs expand from the segment's start
  column. Folded head rows append a `.fold-ellipsis` span.
- Layers beneath the text: current-line highlight (all visible rows of the
  cursor line), paused debug line (`debug-line`), selection rectangles, find
  highlights, diagnostic squiggles, bracket match boxes. Above/beside: primary
  and extra cursors, gutter with breakpoint dots (`breakpoint-{line}`), paused
  arrow (`debug-paused-arrow`), line numbers and fold chevrons
  (`fold-toggle-{line}`), scrollbar, minimap, find widget, debug toolbar,
  popups.
- Cost per frame depends on the viewport, not the file length. Scroll-frame
  performance is benchmarked by `src/bin/scroll-bench.rs`; fixes that made
  large-file scrolling cheap: cached `max_line_cols`, per-version minimap
  bars, bounded token cache, precomputed visible strings, and O(1) clamp.

**Mouse**: window coordinates → `position_from_point`. When a wrap/fold
layout is active it maps the pixel row to a `WrapRow` and uses
`WrapLayout::position_at`; otherwise it maps directly to a logical line.
Press sets the cursor (Alt adds a cursor, Shift extends, double-click selects
a word), drag updates selection, wheel scrolls (Shift for horizontal),
gutter clicks toggle a fold (x < 16), toggle a breakpoint (16..34) or select
the line, scrollbar track jumps, minimap click maps the logical line to its
first row.

**Keys** (`handle_key`): overlays consume keys first (palette, input, confirm),
then menus/hover/completion popups, then the keymap (`try_keymap`: default +
user bindings, chords, `when`), then the focused area:

- `Editor`: plain arrows/Home/End move all cursors when extra cursors exist;
  motions with Shift extension; Return (auto-indent; between braces it
  indents and places the closing brace on its own line; multi-cursor inserts
  `\n` at each cursor), Backspace/Delete (single-char deletions coalesce in
  undo; Backspace in an empty pair deletes both; multi-cursor applies
  bottom-up with position shifting), Tab/Shift+Tab, printable text via
  `keystroke.key_char` (`TextDocument::type_char`: auto-closes brackets/quotes,
  overtypes a matching closer), Escape collapses extra cursors/selection.
- `Find`: query editing jumps to the first match; Enter/Shift+Enter step
  cyclically; replace current/all; Escape closes and returns focus to editor.
- `Search`, `Explorer`, `Terminal`, `DebugConsole`, `Panel`, `ScmInput`:
  area-specific key handling in their modules. `DebugConsole` edits
  `DebugState::console_input`; Enter sends DAP `evaluate` with
  `context: "repl"` and appends the result to the Debug Console.

## Multi-cursor

`OpenDoc.extra_cursors: Vec<Position>` holds secondary insertion points; the
document's own cursor/selection is the primary. Adding a cursor collapses the
primary selection. `editor.rs::multi_insert_text`, `multi_delete_backward`,
`multi_delete_forward` sort unique cursors descending, apply the document
operation at each, and shift already-recorded higher results by the edit's
insertion/deletion span (`shift_position_insert`/`shift_position_delete`)
before deduplicating and restoring the primary (`finish_multi_cursors`).
Single-cursor paths delegate directly to `TextDocument` so selection
replacement, auto-pairing and undo coalescing are unchanged. Extra cursors
render through the same row mapping as the primary.

## Word wrap and folding

- Wrap splits lines at display-column boundaries (`wrap_cols` computed from
  viewport width, gutter, minimap, padding and measured `char_w`); a tab that
  alone fills a row gets its own row; columns at a wrap boundary belong to the
  earlier row.
- `detect_folds` produces `(start, end)` ranges: brace matching with simple
  string/line/block-comment skipping for C-like languages, indentation for
  Python/YAML, none for plain text. Ranges are cached by document version.
  Folded starts live in `OpenDoc.folds`; `WrapLayout::build` omits lines
  inside folded ranges and marks head rows.
- `refresh_active_wrap` auto-unfolds any range hiding the cursor line, so
  Go to Line / find / navigation into a fold reveals it. Fold commands:
  `editor.toggle_fold` (cursor line), `editor.fold_all`, `editor.unfold_all`.

## Debugger

- **Run and Debug state**: `Workbench::debug` is a `workbench::debug::DebugState`
  (session status, launch configurations, breakpoints, threads, frames,
  selected frame, scopes/variables, watch entries, Debug Console output/input,
  and the DAP client handle). Every callback carries a `debug.generation` fence
  so events from a closed session are dropped; pending requests are correlated
  by request sequence in `DebugState::pending`.
- **Configuration**: `refresh_launch_configs` / `reload_debug_configs` parse
  `<workspace>/.vscode/launch.json` and `<workspace>/.bucode/launch.json` as
  JSONC via `model::launch::load_launch_configs` (`.bucode` entries win by
  name). It runs on startup, folder change, `launch.json` saves and watcher
  events; adapter settings reload with workspace settings. `launch_arguments`
  resolves `${workspaceFolder}`, `${file}`, `${relativeFile}`, `${env:NAME}`,
  etc. at session start; adapter lookup is `debugAdapterCommand` →
  `bucode.debugAdapters[type]` → `infer_adapter_command` (`gdb -i=dap`,
  `debugpy.adapter`, `lldb-dap`, `dlv dap`).
- **Session flow**: `start_debugging` refreshes configs and starts the selected
  configuration (continuing when paused); `Ctrl+F5` runs without debugging.
  `services::dap::DapClient` spawns the stdio adapter with Content-Length
  framed JSON and posts `DapEvent`s through `UiSender` to `on_dap_event`. The
  workbench sends `initialize`; on its response it sends `launch` (or `attach`
  for `"request": "attach"`); the adapter's `initialized` event triggers
  `setBreakpoints` for every path with breakpoints, `setExceptionBreakpoints`
  and `configurationDone` (when supported). `stopped` requests `stackTrace`,
  then scopes/variables and evaluates watches; continue/step requests switch
  to Running immediately and the next `stopped` refreshes the paused UI.
  `output` appends to the Debug Console (ANSI-stripped, capped at 2,000
  lines), `exited` records the exit code and `terminated`/EOF ends the session.
  `evaluate` with `context: "repl"` backs Debug Console input.
- **Stop and cleanup**: `debug_stop` bumps the generation, sends `disconnect`
  when active and hands the adapter to an 80 ms reaper thread so the request is
  flushed before shutdown; `debug_restart` does the same and relaunches the
  configuration. `Drop for Workbench` shuts down any remaining adapter.
- **Breakpoints and editor**: F9 and gutter clicks toggle breakpoints in the
  canonical-path `BreakpointStore`; sidebar rows can enable/disable or remove
  them. While a configured session is active, each change sends a fresh
  `setBreakpoints` for that path (enabled lines only, 1-based DAP lines);
  responses and `breakpoint` events update verified flags. `render_viewport`
  draws breakpoint markers (verified/unverified/disabled) and, for the selected
  frame's path/line, a full-width debug line plus the gutter arrow.
- **UI surfaces**: Run and Debug sidebar (`render_run_body` and section
  renderers with configurations, session card, scopes/variables, watch, call
  stack, breakpoints), floating `debug-toolbar` inside the editor column,
  Debug Console bottom-panel tab (`PanelTab::DebugConsole`, `Ctrl+Shift+Y`) and
  blue `statusbar.debugging` with `status-debug`. Clicking a stack frame calls
  `debug_select_frame`, reveals the source line, requests that frame's scopes
  and re-evaluates watches. Toolbar and sidebar actions call the same
  commands/methods as F5/F6/F9/F10/F11/Shift+F11/Shift+F5 and Ctrl+Shift+F5;
  `Ctrl+Shift+D` opens Run and Debug.

## Threads and services

- **Debugger / DAP**: `services/dap.rs` reader/writer/stderr threads handle
  framing, typed responses, events and reverse-request refusal; the workbench
  callback posts `DapEvent`s through `UiSender` to
  `on_dap_event(generation, event)`, which updates pending requests and
  refreshes stacks/scopes/breakpoints. One stdio adapter runs at a time.
- **LSP and extension language providers**: `workbench/lsp.rs` picks a server
  per language (explicit `bucode.lspServers` or PATH auto-detect), spawns it
  via `services/lsp.rs`, and a reader thread delivers responses/notifications
  through `UiSender`. Extension language providers are requested through the
  host (`request_language`) and normalized to the same LSP-shaped JSON, so
  completion, hover, definitions, symbols, diagnostics, formatting, rename,
  references, code actions, plus signature help/folding/links/inlay hints/
  semantic tokens where supported, share workbench paths. Inline completion
  providers return items that the editor renders as ghost text with accept/
  reject commands. Cleanup calls `lsp_shutdown_all` on folder close/reload.
  Format-on-save requests formatting and writes in the response handler when
  the save was deferred (`formatting_before_save`).
- **Terminal**: `services/pty.rs` reader thread feeds `model/terminal.rs`
  through `UiSender`; the model replies to terminal queries (DA1/DSR/window
  size/OSC color), which the panel writes back to the PTY. Key input writes
  to the PTY with VS Code-style clipboard chords and control-key pre-emption;
  mouse drag selection, copy/paste, and a right-click context menu are handled
  in `workbench/panel.rs`. The waiter thread lets the reader drain final PTY
  output before sending `Exited`; the Terminal tab auto-starts the shell, has
  VS Code-like toolbar actions, and resizing the panel resizes the PTY.
  Extension-created terminals include pseudoterminals: the shim sends
  `terminalCreate` with `pty: true`, the workbench tags the terminal with the
  extension pty id and forwards `terminalPtyOpen/Input/Resize/Close`; the shim
  routes `onDidWrite`/`onDidClose`/queued input. Terminal profile providers
  activate on `onTerminalProfile:<id>` and launch their resolved profile.
  Tasks use these terminals: task providers activate on `onTaskType:<type>`,
  and shell/process/custom execution tasks run in terminal tabs (custom
  execution hooks a `Pseudoterminal` and reports exit codes through
  `onDidEndTaskProcess`).
- **Settings**: `model/settings.rs` merges user `<config>/User/settings.json`,
  workspace `.vscode/settings.json`, and workspace `.bucode/settings.json`.
  `workbench/settings.rs` renders a VS Code-style editor page (search,
  User/Workspace scope tabs, switches/selects) opened by the bottom activity
  gear or `Ctrl+Alt+,`; writes go to the selected scope's JSON file.
- **Extensions state**: `model/extension_state.rs` stores global disabled ids
  (`<config>/extensions.json`) and workspace overrides
  (`<workspace>/.bucode/extensions.json`). The host receives the effective
  disabled list at init, lists disabled extensions without commands/themes or
  activation; the Extensions sidebar exposes Enable/Disable global/workspace
  via a VS Code-style per-row gear menu.
- **Git SCM**: `model/git.rs` runs status plus branch/fetch/pull/push/stash/
  amend/create-branch operations; `workbench/git.rs` renders a VS Code-style
  sidebar (branch row with refresh/overflow menu, commit box, section actions,
  hover file actions, status letters on the right, file icons).
- **Themes / icon themes**: `model/theme.rs` supplies built-ins and parses
  VS Code `contributes.themes` (color JSON including `include`/`tokenColors`)
  and `contributes.iconThemes` files. The workbench collects those
  contributions at extension discovery time (no activation needed) and
  resolves `workbench.colorTheme`/`workbench.iconTheme` into CSS variable
  overrides applied on the root and an `IconTheme` used by explorer/tabs/search.
- **Splitters**: `sidebar-resizer` and `panel-resizer` drag state updates
  `sidebar_w`/`panel_h`; geometry and terminal PTY dimensions follow, and
  double-click resets to defaults.
- **Git**: commands shell out to `git` on worker threads and post status
  back; generation guards prevent stale updates after folder changes.
- **Watcher**: `notify` recursive watcher posts changed paths; handler
  reloads the workspace tree, reloads clean open buffers, warns for dirty
  ones, and refreshes settings/extension state/launch configurations when
  `.vscode/settings.json`, `.bucode/settings.json`, `.bucode/extensions.json`
  or `.vscode/launch.json` / `.bucode/launch.json` changes. Changed paths are
  also forwarded as `ExtensionHost::file_system_event` to the host's glob
  matcher for `workspace.createFileSystemWatcher` emitters.
- **Search**: worker threads scan the workspace with excludes; results are
  generation-guarded.
- **Extension host**: `ExtensionHost::start` extracts embedded JS into a
  content-addressed cache dir, spawns `bun host.js`, and exchanges
  newline-delimited JSON (`ExtHostMessage` parent→host, `ExtHostEvent`
  host→parent). The host activates `*`/`onStartupFinished` extensions after
  `ready`, activates others lazily on contributed commands, menus,
  `onCommand:<id>`, `onLanguage:<id>`, `onDebug`, `onChatParticipant:<id>`,
  `onTaskType:<type>`, `onTerminalProfile:<id>`, `onView:<id>`,
  `onWebviewPanel:<viewType>`, `onCustomEditor:<viewType>`, URI handler
  invocations, and workspace-file activations as applicable. It returns
  `ApplyEdits` for `TextEditor.edit`, resolved after the parent acknowledges.
  Document open/change/save/close and active editor snapshots are synced on
  render/config changes; `didClose` fires `onDidCloseTextDocument`.
  Language providers and inline completions are normalized to LSP-shaped
  JSON; diagnostics collections push updates. Webview panels support
  serializer save/restore and message passing; sidebar webview views resolve
  lazily and message both ways; custom editors resolve text or custom
  documents with reference-counted document caching and cancellation on panel
  close. Runtime language configuration is stacked per language in the host
  and represented as `ExtHostEvent::LanguageConfiguration` to the model.
  Chat participants stream parts/followups/history with cancellation;
  `vscode.lm` providers and tools stay in the shim realm with a built-in local
  provider. Shutdown closes stdin and waits/kills the child.
- **Autosave**: `afterDelay` spawns a short-lived timer thread per dirty
  version; on wake it verifies settings and that the version is still the
  latest before saving. `onFocusChange` saves dirty path-backed buffers when
  focus leaves `FocusArea::Editor`.

## The BUI layer

- Rust crate `blenderui` 0.6 (`crates.io`). Elements are `Div`s built with
  builder methods; chrome is styled by CSS classes/variables in `theme.css`.
- Fonts: JetBrains Mono Regular/Bold are embedded and registered with
  `blenderui::add_font`; UI chrome uses the engine's Inter.
- Window decorations are client-side (`WindowDecorations::Client`); the title
  bar marks the drag area with `WindowControlArea::Drag` and buttons with
  `Min`/`Max`/`Close`.
- Text fields in palette/prompts/search/git message are custom `div` inputs
  driven by the root key handler so headless tests and the live app behave
  identically (no IME/selection inside those prompts yet).
- BUI runs one `Application` per process; headless tests hold the global lock
  and run sequentially. `Application::headless()` uses the same layout and
  rasterizer as a native window with a virtual clock.
- Rendering gotcha: after mutating state in a `h.update` callback, call
  `cx.notify()` or the next `cx.draw(w)` reuses a stale frame and
  `cx.element_bounds` for new ids returns `None`.

## State and layout details

- `OpenDoc` holds `TextDocument`, per-tab scroll, cached minimap bars, wrap/
  fold layout + key, fold ranges/folds, and extra cursors.
- Untitled buffers have `path: None`; `Ctrl+S` opens the save-as prompt.
- Dirty state: edits set `dirty = true`; saving clears it and calls
  `break_coalesce()` so undo returns to the save point.
- Closing a dirty tab opens `Overlay::Confirm { action: CloseTab(idx) }`;
  Save writes (or prompts), Don't Save discards, Cancel keeps the tab.
- Overlays replace each other (`Overlay::{None, Palette, Input, Confirm}`);
  the menu dropdown is an independent layer above a click-catching scrim.
- Theme variables live in `theme.css` (`.app`, `.app.theme-light`,
  `.app.theme-hc`); new UI rules should use existing variables.
- Geometry constants in `src/workbench/mod.rs` mirror CSS pixel sizes in
  `theme.css`; keep them in sync.

## Known trade-offs and gaps

- Debugger limits: one active stdio session with launch/attach; no launch
  compounds or `${input:...}` prompts, no inline conditional/logpoint/hit-count
  breakpoints (conditions, hit counts and log messages are preserved on
  `vscode.debug` objects but not evaluated), no function/data breakpoints or
  exception-filter UI (`FunctionBreakpoint` is a compatibility stub), no
  nested variable expansion/paging, set-variable, watch editing or Debug
  Console history/completion; reverse DAP requests (`runInTerminal`,
  `startDebugging`) are declined cleanly; breakpoints are not persisted across
  restarts. `launch.json` variables resolve at session start.
- Opening and saving files remain synchronous; opening a 25 MiB file takes
  ~100 ms. Search, git, LSP, PTY, watcher, extension host and autosave are
  asynchronous.
- Above `MAX_WRAP_LINES` (50,000) word wrap and folding are disabled to keep
  the O(lines) layout rebuild off the typing path. Line access mid-file in
  the rope has an O(chunk) newline scan (~11–42 µs in the large-file bench).
- Syntax highlighting is disabled above 150,000 lines / 8 MB; far jumps resync
  48 lines before the target, which can mis-colour multi-line constructs that
  started earlier.
- Fold detection is heuristic (braces/indent). Strings/comments are skipped
  approximately, not parsed.
- Multi-cursor supports point cursors (no per-cursor selections, no
  multi-cursor paste/indent/word-delete); undo of a multi-cursor edit relies
  on document coalescing.
- Up to two editor groups (no nested grids), no tab drag/reorder/overflow
  scrolling or horizontal scrollbar thumb dragging.
- Find is single-line, capped at 2,000 matches; workspace search skips files
  over 512 KiB / >20,000 files and returns limited hits per file.
- Extension shim is a focused subset: `vscode.debug` mirrors the active core
  session and source breakpoints but exposes no console/tracker APIs; language
  provider kinds are broad but some workbench UI/features (for example full
  semantic-token styling, linked editing, color decorators, or every proposal
  API) are partial or ignored. Tree views, sidebar webview views, native
  webview panels (HTML subset, no extension scripts executed in the webview),
  custom editors, pseudoterminal terminals/tasks, and Open VSX marketplace/
  VSIX installs are implemented with the limits described in README.md. It
  scans standard VS Code extension directories so installed
  theme/icon/extension folders load directly; custom `.woff` icon-font glyphs
  are not loaded (SVG/PNG icon paths and built-in glyph/badge themes are used
  instead). Requires `bun` for extensions.
- Native window close does not prompt for dirty buffers.
- Developed on Linux/X11 (and Xvfb); macOS experimental, Windows unverified.

## Adding things

- **Command**: add an entry to `model/commands.rs::COMMANDS`, handle its id
  in `Workbench::execute_command`; menus, palette and default keybindings
  (when `id.starts_with("editor.")` or listed in `default_bindings` `when`
  rules) pick it up automatically. Add special `when` rules in `keymap.rs`.
- **Setting**: add a field/default in `model/settings.rs`, parse compatible
  VS Code key aliases, apply it in `Workbench` (and `reload_config` if it
  changes rendered state), document in README.
- **Language**: add a `Language` variant in `model/syntax.rs` (`name`,
  `badge`, `from_path`, syntect extension mapping where applicable), a badge
  class in `sidebar.rs::lang_class` + `theme.css`; add LSP detection in
  `workbench/lsp.rs::default_server_for`.
- **Sidebar panel**: add a `SidebarView` variant, activity-bar item in
  `render_activity`, body renderer in `render_sidebar`.
- **Overlay**: add an `Overlay` variant, render it in `render_overlay`, route
  its keys in `handle_key`.
- **LSP capability**: extend `services/lsp.rs` request/capability plumbing and
  handle the response in `workbench/lsp.rs`; add a mock case in
  `tests/support/mock_lsp.py` + a headless test if end-to-end behaviour
  changes.
- **Extension API**: implement in `services/exthost/vscode-shim.js`, forward
  new parent/host messages in `services/exthost.rs` + `host.js` and handle
  them in `workbench/extensions.rs`; add integration coverage in
  `tests/exthost.rs`.
