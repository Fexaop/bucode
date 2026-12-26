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

Version 0.2 is a heavy workbench: rope documents, TextMate syntax, LSP,
DAP debugger, terminal, git, watcher, async search, bottom panel, extension
host, wrap, folding and multi-cursor. It is not yet a 1:1 VS Code port (focused
`vscode` shim and approximate debugger/editor surfaces).

## Crate layout

One crate, three layers, plus process glue:

| Path | Owns |
|---|---|
| `src/model/` | Plain data and algorithms. No `blenderui` imports, no window state. |
| `src/model/rope.rs` | Chunked `Rope` (8 KiB target, 16 KiB max), char/newline prefix tables, lazy chunk splitting. |
| `src/model/document.rs` | Rope-backed `TextDocument`: cursor, selection, edits, coalescing undo/redo, find, incremental `DocumentChange` log (UTF-16 offsets), bracket matching, save/load. |
| `src/model/syntax.rs` | `Language`, `Token`, `SyntaxHighlighter`: syntect/two-face TextMate grammars, per-line `(ParseState, ScopeStack)` cache, bounded token cache, bounded resync on far jumps. |
| `src/model/viewmap.rs` | `WrapLayout` mapping logical lines to display rows; display-column wrapping; fold range detection (braces with string/comment skipping; indentation for Python/YAML); fold-aware rows. |
| `src/model/workspace.rs` | Lazy folder tree, file index, excludes, git branch read, text search. |
| `src/model/settings.rs` | JSONC parser, settings struct and VS Code-compatible keys, theme names, config dirs. |
| `src/model/keymap.rs` | `Chord`, chord sequences, `when` contexts (`editorTextFocus`, `findInputFocus`), user keybindings, default bindings from `COMMANDS`. |
| `src/model/session.rs` | Per-workspace session file (open files, active index, cursor, scroll). |
| `src/model/git.rs` | `git status --porcelain` parsing, staged/unstaged groups. |
| `src/model/terminal.rs` | VT100 screen/cursor/colour model with scrollback. |
| `src/model/theme.rs` | Built-in color/icon themes, VS Code theme JSON and icon-theme JSON parsers. |
| `src/model/debug.rs` | `.vscode/launch.json` parsing and variable substitution, breakpoints, UI-facing debug session state (`DebugState`, frames, scopes, variables, console). |
| `src/model/fuzzy.rs` | Subsequence fuzzy match, scoring, highlight runs, ranking. |
| `src/model/commands.rs` | `COMMANDS` table: id, title, group, keybinding. |
| `src/services/` | Background work and external integrations; talk to the UI through `UiSender`/`WeakEntity`. |
| `src/services/lsp.rs` | LSP transport and client: Content-Length framing, JSON-RPC ids, initialize, incremental sync, diagnostics/completion/hover/definition/documentSymbol/workspaceSymbol/references/prepareRename/rename/codeAction/executeCommand/formatting, WorkspaceEdit parsing, server shutdown. |
| `src/services/dap.rs` | DAP transport and client: Content-Length framing, request tags, event dispatch, argument builders and payload parsers for capabilities/threads/stackTrace/scopes/variables/breakpoints/evaluate. |
| `src/services/pty.rs` | portable-pty sessions: spawn shell, reader thread, resize, write, close. |
| `src/services/watcher.rs` | Recursive `notify` watcher with debounce/generation guard, callback with changed paths. |
| `src/services/persist.rs` | Debounced session writer. |
| `src/services/exthost.rs` | Bun extension host supervisor: extract embedded host/shim, spawn `bun`, newline-delimited JSON messages, lazy activation, edit acks, shutdown. |
| `src/services/exthost/host.js` | Embedded extension host: scans extension dirs, reads `package.json`, loads modules, manages activation and the RPC loop. |
| `src/services/exthost/vscode-shim.js` | Embedded `vscode` module subset (`commands`, `window`, `workspace`, `languages`, `extensions`, `env`, value types). |
| `src/workbench/` | BUI views. Every file is an `impl Workbench` block plus small helpers. |
| `src/workbench/mod.rs` | `Workbench` state, `OpenDoc`, document/tab operations, `execute_command`, config reload, autosave, session, watcher/git/exthost lifecycle, geometry/scroll, root render. |
| `src/workbench/editor.rs` | Key dispatch, tabs, breadcrumbs, row-based viewport rendering, wrap/fold rendering, multi-cursor editing, find/replace widget, pointer/wheel handlers. |
| `src/workbench/lsp.rs` | LSP server selection (`bucode.lspServers` or PATH auto-detect), lifecycle per language, request/response handling, diagnostics store, formatting, completion/hover/symbol flows, inline rename widget, references/code-action/workspace-symbol palettes, WorkspaceEdit application. |
| `src/workbench/debug.rs` | Debugger workbench: launch config refresh, DAP event/response handling, breakpoint sync, stepping/evaluate, Run and Debug sidebar, debug toolbar, Debug Console, status text. |
| `src/workbench/panel.rs` | Bottom panel tabs: Problems, Output, Debug Console, Terminal rendering and input. |
| `src/workbench/git.rs` | Source Control panel: changed files, stage/unstage, commit, discard confirm, refresh. |
| `src/workbench/extensions.rs` | Extension host bridge: document sync, command dispatch, status bar items, settings updates. |
| `src/workbench/sidebar.rs` | Activity bar, Explorer, Search, Extensions views. |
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
| `tests/support/mock_dap.py` | Minimal stdio DAP debug adapter for service and headless debugger tests. |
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
  cursor line), selection rectangles, find highlights, diagnostic squiggles,
  bracket match boxes. Above/beside: primary and extra cursors, gutter with
  line numbers and fold chevrons (`fold-toggle-{line}`), scrollbar,
  minimap, find widget, popups.
- Cost per frame depends on the viewport, not the file length. Scroll-frame
  performance is benchmarked by `src/bin/scroll-bench.rs`; fixes that made
  large-file scrolling cheap: cached `max_line_cols`, per-version minimap
  bars, bounded token cache, precomputed visible strings, and O(1) clamp.

**Mouse**: window coordinates → `position_from_point`. When a wrap/fold
layout is active it maps the pixel row to a `WrapRow` and uses
`WrapLayout::position_at`; otherwise it maps directly to a logical line.
Press sets the cursor (Alt adds a cursor, Shift extends, double-click selects
a word), drag updates selection, wheel scrolls (Shift for horizontal),
gutter left-edge click toggles a fold or selects the line, scrollbar track
jumps, minimap click maps the logical line to its first row.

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
- `DebugConsole`: printable text edits the evaluate prompt, Backspace/word
  delete, Enter sends `evaluate`, Escape returns to the editor.
- `Search`, `Explorer`, `Terminal`, `Panel`, `ScmInput`: area-specific key
  handling in their modules.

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

## Threads and services

- **LSP**: `workbench/lsp.rs` picks a server per language (explicit
  `bucode.lspServers` or PATH auto-detect), spawns it via `services/lsp.rs`,
  and a reader thread delivers responses/notifications through `UiSender`.
  Cleanup calls `lsp_shutdown_all` on folder close/reload. Format-on-save
  requests formatting and writes in the response handler when the save was
  deferred (`formatting_before_save`). Rename (`F2`) sends `prepareRename`,
  opens an inline widget (`RenameState`, rendered as `#rename-box` in the
  viewport), and on Enter sends `rename`; the returned `WorkspaceEdit`
  (`changes` or `documentChanges`) is applied to open buffers via
  `TextDocument::apply_edit` and to closed files by read/edit/save.
  References (`Shift+F12`) and code actions (`Ctrl+.`) open palettes built
  from `references`/`code_actions`; accepting a code action applies its edit
  and/or sends `workspace/executeCommand`. Workspace symbols (`Ctrl+T`) open
  a palette and re-query `workspace/symbol` on every query change; stale
  responses are ignored by comparing the current palette query. All requests
  are tagged (`LspRequestTag`) and handled in `on_lsp_response` on the UI
  thread.
- **Debugger (DAP)**: `workbench/debug.rs` loads `.vscode/launch.json`
  (`model/debug.rs`), resolves variables, looks up the adapter command in
  `bucode.debugAdapters`, and starts `DapClient` on a background thread behind
  a generation counter. On `Started` the workbench sends `initialize`; on the
  `Initialize` response it sends `launch`/`attach`; on `Initialized` it
  batches `setBreakpoints` for every breakpoint file and sends
  `configurationDone`. `Stopped` clears prior stop state and runs the
  `threads → stackTrace → scopes → variables` chain; `Continued`/`Terminated`/
  `Exited` reset stop state or the whole session. `Output` lines append to
  `DebugState::console`, rendered by the Debug Console panel, and the prompt
  sends `evaluate`. Breakpoint toggles (gutter click, F9, sidebar remove) and
  condition/hit-count/log-message edits (right-click gutter dot or sidebar row
  → `#breakpoint-menu` → `Overlay::DebugInput`) re-send `setBreakpoints` for
  that file while a session is initialized; payloads include `condition`,
  `hitCondition` and `logMessage` only when the adapter advertised the matching
  capability. Watch expressions live in `DebugState::watches`; they evaluate
  through `evaluate` with context `watch` (`DapRequestTag::EvaluateWatch`) on
  stop, frame selection and add-while-stopped, clear results on resume/
  termination while keeping expressions, and render in the sidebar WATCH
  section with inline errors. `debug_client.shutdown()` runs on stop/restart/
  drop; the UI only receives callbacks through `UiSender`.
- **Terminal**: `services/pty.rs` reader thread feeds `model/terminal.rs`
  through `UiSender`; the model replies to terminal queries (DA1/DSR/window
  size/OSC color), which the panel writes back to the PTY. Key input writes
  to the PTY with VS Code-style clipboard chords and control-key pre-emption;
  mouse drag selection, copy/paste, and a right-click context menu are handled
  in `workbench/panel.rs`. The waiter thread lets the reader drain final PTY
  output before sending `Exited`; the Terminal tab auto-starts the shell, has
  VS Code-like toolbar actions, and resizing the panel resizes the PTY.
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
- **Debugger state**: `DebugState` is cloned/UI-facing data owned by
  `Workbench`; `variables_by_ref` maps each scope reference to its variables
  and `rebuild_variables` mirrors the first scope into `variables` for tests
  and status summaries. Breakpoints carry optional `condition`,
  `hit_condition` and `log_message`; `watches` stores expression/value/error
  rows. `current_line` and `breakpoints` drive editor decorations (paused-line
  highlight, execution glyph, gutter dots with conditional/logpoint classes);
  the decorator reads normalized paths per frame without touching DAP.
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
  ones, and reloads settings when `.vscode/settings.json` changes.
- **Search**: worker threads scan the workspace with excludes; results are
  generation-guarded.
- **Extension host**: `ExtensionHost::start` extracts embedded JS into a
  content-addressed cache dir, spawns `bun host.js`, and exchanges
  newline-delimited JSON (`ExtHostMessage` parent→host, `ExtHostEvent`
  host→parent). The host activates `*`/`onStartupFinished` extensions after
  `ready`, activates others on `onCommand:<id>` when a contributed command
  runs or on `onLanguage:<id>` when a matching document opens, and returns
  `ApplyEdits` for `TextEditor.edit`, resolved after the parent
  acknowledges. Document open/change/save/close and active editor snapshots
  are synced on render/config changes. Language feature providers registered
  through the shim are stored in the host; parent `Provide` requests carry
  the document snapshot plus feature parameters and receive `ProviderResult`
  with a `handled` flag and LSP-normalized JSON, which the workbench reuses
  with `services/lsp.rs` parsers. LSP clients stay primary; provider fallback
  runs when no LSP client exists for the language. Interactive prompts use
  host `showQuickPick`/`showInputBox` events and parent `promptResult`
  replies; the workbench renders them as overlays (queued behind any other
  overlay) and resolves the extension promise with an item index, index
  array or input string, or `null` on cancel. Shutdown closes stdin and
  waits/kills the child.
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
- No split editor groups, tab drag/reorder/overflow scroll, horizontal
  scrollbar thumb dragging.
- Find is single-line, capped at 2,000 matches; workspace search skips files
  over 512 KiB / >20,000 files and returns limited hits per file.
- LSP has no signature help, semantic tokens, inlay hints, call hierarchy,
  document highlights or lightbulb UI; code actions are invoked from the
  palette. Rename is single-cursor and applies whole-file edits without a
  preview step.
- Debugger UI covers breakpoints (with condition/hit-count/logpoint editing),
  watch expressions, stepping, call stack, scopes/variables, evaluate and
  launch/attach configs. No inline values, exception UI, data breakpoints or
  `vscode.debug` API; adapters must be configured in `bucode.debugAdapters`.
- Extension shim is a focused subset; no marketplace, debugger API, webviews,
  task/terminal API, open/save dialogs, message-item selection, or input
  validation callbacks; some provider registrations (semantic tokens, code
  lens, inlay hints, signature help, folding) are no-ops. It scans standard
  VS Code extension directories so
  installed theme/icon/extension folders load directly; custom `.woff`
  icon-font glyphs are not loaded (SVG/PNG icon paths and built-in
  glyph/badge themes are used instead). Requires `bun` for extensions.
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
