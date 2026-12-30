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
| `src/model/session.rs` | Per-workspace session file (open files, active index, cursor, scroll, persisted debug breakpoints and exception-filter selections). |
| `src/model/git.rs` | `git status --porcelain` parsing, staged/unstaged groups. |
| `src/model/terminal.rs` | VT100 screen/cursor/colour model with scrollback. |
| `src/model/debug.rs` | Breakpoint store, watch entries, ANSI stripping, evaluate result parsing, and legacy debug model types/tests. |
| `src/model/launch.rs` | JSONC `launch.json` parsing (`.vscode` then `.bucode`), compounds, `${input:...}` definitions/substitution, launch variable substitution, launch/attach argument building, adapter inference. |
| `src/model/extension_state.rs` | Global and workspace extension enable/disable state. |
| `src/model/theme.rs` | Built-in color/icon themes, VS Code theme JSON and icon-theme JSON parsers. |
| `src/model/fuzzy.rs` | Subsequence fuzzy match, scoring, highlight runs, ranking. |
| `src/model/commands.rs` | `COMMANDS` table: id, title, group, keybinding. |
| `src/services/` | Background work and external integrations; talk to the UI through `UiSender`/`WeakEntity`. |
| `src/services/lsp.rs` | LSP transport and client: Content-Length framing, JSON-RPC ids, initialize, incremental sync, diagnostics/completion/hover/definition/documentSymbol/formatting/rangeFormatting, server shutdown. |
| `src/workbench/lsp.rs` | LSP server selection (`bucode.lspServers` or PATH auto-detect), lifecycle per language, request/response handling, diagnostics store, document/range formatting, completion/hover/signature-help/symbol flows, extension folding-range, semantic-token, inlay-hint and code-lens responses. |
| `src/services/dap.rs` | DAP transport and client: stdio adapter spawn or TCP `DebugAdapterServer` connection, Content-Length framing, typed request ids and responses, events, reverse-request forwarding and responses, shutdown. |
| `src/services/marketplace.rs` | Open VSX search and VSIX download helpers (`curl` transport). |
| `src/services/vsix.rs` | VSIX extraction, install, update and removal under `<config>/extensions`. |
| `src/services/pty.rs` | portable-pty sessions: spawn shell, reader thread, resize, write, close. |
| `src/services/watcher.rs` | Recursive `notify` watcher with debounce/generation guard, callback with changed paths. |
| `src/services/single_instance.rs` | Bounded Unix-socket single-instance CLI handoff (paths/URIs/diff/merge plus `--wait` completion), UI-thread dispatch, listener cleanup. |
| `src/services/persist.rs` | Debounced session writer. |
| `src/services/exthost.rs` | Bun extension host supervisor: extract embedded host/shim, spawn `bun`, newline-delimited JSON messages, lazy/implicit activation, edit acks, language/config/chat/task/terminal/webview/custom-editor/remote-FS event wiring, shutdown. |
| `src/services/exthost/host.js` | Embedded extension host: scans extension dirs, reads `package.json`, loads modules, manages activation and the RPC loop; provider registries for languages, tasks, terminals/profiles, webview views/panels, custom editors, FS/content providers, chat/LM, and language-configuration stacks. |
| `src/services/exthost/vscode-shim.js` | Embedded `vscode` module subset: value types, namespaces (`commands`, `window`, `workspace`, `languages`, `tasks`, `chat`, `lm`, `debug`, `extensions`, `env`), disposables/events, and bridge calls for UI, language, terminal, webview, editor, and workspace features. |
| `src/workbench/` | BUI views. Every file is an `impl Workbench` block plus small helpers. |
| `src/workbench/mod.rs` | `Workbench` state, `OpenDoc`, document/tab operations, `execute_command`, config reload, autosave, session, watcher/git/exthost lifecycle, geometry/scroll, root render. |
| `src/workbench/editor.rs` | Key dispatch, tabs, breadcrumbs, row-based viewport rendering, wrap/fold rendering, syntax/semantic-token spans, inline inlay hints, clickable code-lens overlays, multi-cursor editing, find/replace widget, pointer/wheel handlers. |
| `src/workbench/lsp.rs` | LSP server selection (`bucode.lspServers` or PATH auto-detect), lifecycle per language, request/response handling, diagnostics store, formatting, completion/hover/symbol flows. |
| `src/workbench/debug.rs` | Run and Debug view, launch-config selection, adapter resolution (`debugAdapterCommand`, `bucode.debugAdapters`, PATH), DAP session state machine, breakpoint/watch/frame UI, floating toolbar, Debug Console input, history and completion. |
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
| `src/app.rs` | CLI parsing (`code`-compatible flags, startup paths/goto, profile/extension-dir overrides), single-instance claim/handoff, fonts, native window, headless screenshot mode. |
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
  `context: "repl"` and appends the result to the Debug Console. Up/Down recall
  `console_history` while preserving an unsubmitted draft; Ctrl+Space or a
  capability-advertised trigger character requests DAP `completions`, and the
  suggestion popup handles Up/Down, Escape, Tab/Enter acceptance and local
  filtering.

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
  Extension `registerFoldingRangeProvider` ranges are requested per document
  version, cached on `OpenDoc.extension_folds` and used instead of the
  heuristic when available; responses are clipped/normalized and stale
  versions ignored. Folded starts live in `OpenDoc.folds`; `WrapLayout::build`
  omits lines inside folded ranges and marks head rows.
- `refresh_active_wrap` auto-unfolds any range hiding the cursor line, so
  Go to Line / find / navigation into a fold reveals it. Fold commands:
  `editor.toggle_fold` (cursor line), `editor.fold_all`, `editor.unfold_all`.

## Semantic tokens

- `vscode.languages.registerDocumentSemanticTokensProvider` and
  `registerDocumentRangeSemanticTokensProvider` register providers with their
  `SemanticTokensLegend`; `SemanticTokens`, `SemanticTokensBuilder` and
  `SemanticTokensLegend` are exposed by the shim. The host serializes normalized
  `{line, start, length, type}` tokens (UTF-16 columns) using the legacy
  `SemanticTokens`-style delta encoding decoded per provider legend.
- `refresh_active_wrap` requests semantic tokens once per active document
  version (up to `MAX_SYNTAX_LINES`); responses are cached on
  `OpenDoc.semantic_tokens` keyed by version, stale versions are dropped, and
  token types are mapped to editor `TokenKind`s. Edits trigger a fresh request.
- In the viewport, semantic spans override TextMate tokens for the affected
  byte ranges (`build_line_runs`) while unannotated text keeps syntax colors.
  The semantic path emits `sem-token-{row}-{index}` spans for tests/debugging;
  the no-semantic path preserves the original merged-token fast path.
- Limits: token modifiers are decoded but not rendered as separate styles,
  token `resultId` delta caching is not implemented, range semantic providers
  are queried over the whole document, and token lists are capped at 100,000
  entries.

## Signature help

- `vscode.languages.registerSignatureHelpProvider` supplies `SignatureHelp`,
  `SignatureInformation` and `ParameterInformation` (with string or
  `[start, end]` parameter labels and string/Markdown documentation).
  `editor.signature_help` (`Ctrl+Shift+Space`, "Trigger Parameter Hints") and
  automatic triggers on typing `(` or `,` request help through LSP
  `textDocument/signatureHelp` or extension providers.
- Automatic triggers are deferred until after document sync so providers see
  the inserted trigger character. `SignatureHelpState` stores the parsed
  signatures, active signature/parameter, cursor position and path; responses
  for inactive documents are ignored and states clear on close/shutdown.
- The editor renders `signature-popup` with up to four signature rows,
  highlighting the active parameter (`signature-active-param`, including
  UTF-16 `[start, end]` labels sliced against the signature label) plus
  signature/parameter documentation. `Escape`, clicking the editor,
  Backspace/Delete or typing `)` closes it; the provider's
  `triggerCharacters`/`retriggerCharacters` metadata is accepted but automatic
  triggering currently uses the fixed `(`/`,` set and always sends Invoke
  context.

## Inlay hints

- `vscode.languages.registerInlayHintsProvider` supplies `InlayHint`,
  `InlayHintKind` and `InlayHintLabelPart`. The host normalizes label parts
  (including Markdown/string tooltips) and returns UTF-16 positions over the
  full document range; the workbench converts them to `InlayHintSpan`s with
  character columns and caches them per document version
  (`OpenDoc.inlay_hints`).
- `refresh_active_wrap` requests hints once per active version (up to
  `MAX_SYNTAX_LINES`); edits trigger a fresh request and stale responses are
  ignored. `reset_extension_folds` also clears these caches with the other
  extension language-provider caches.
- The editor inlines hints into visible rows (`inlay-hint-{row}-{index}` spans
  with `inlay-type`/`inlay-parameter` and padding classes), splitting token
  runs at hint byte offsets and preserving tooltips. Cursor, selection, find,
  diagnostic squiggle, bracket-match and extra-cursor X positions add the
  approximate hint cell widths before their columns.
- Limits: `resolveInlayHint`, `textEdits`, hint commands and
  `onDidChangeInlayHints` are not supported; wrap layout still computes line
  breaks from source columns only, so long hinted lines can overflow wrap
  boundaries and pointer mapping on hinted lines is approximate.

## Code lenses

- `vscode.languages.registerCodeLensProvider` supplies `CodeLens(range,
  command)`. The shim normalizes ranges and `{title, command, arguments}`
  commands and eagerly invokes `resolveCodeLens` for unresolved lenses before
  returning them via `languageRequest` (`codeLens`).
- The workbench decodes UTF-16 ranges into `CodeLensSpan`s cached on
  `OpenDoc.code_lenses` by document version (5,000-entry cap), requests them
  from `refresh_active_wrap`, refreshes after edits, and clears caches on
  extension-host lifecycle changes.
- The editor renders clickable `code-lens-{line}-{index}` overlays at the start
  of each target line, shifts the code text and cursor/selection/find/
  diagnostic/bracket/extra-cursor X coordinates by the lens cell width, and on
  click runs built-in commands via `COMMANDS` or extension commands through the
  host with serialized arguments.
- Limits: lenses render inline at the start of their line rather than in
  separate rows above lines; `onDidChangeCodeLenses` is not subscribed, LSP
  `textDocument/codeLens` is not wired, and wrap layout still uses source
  columns only.

## Tasks and problem matchers

- The extension host discovers `contributes.problemPatterns` and
  `contributes.problemMatchers` from enabled extensions. `Task.problemMatchers`
  names (with optional leading `$`) are resolved by the host into normalized
  pattern matcher definitions, including referenced `pattern: "$name"`
  patterns, `fileLocation`, `severity` and `background`
  `beginsPattern`/`endsPattern`/`activeOnStart`, and sent with the task payload
  alongside `isBackground`.
- Shell and process tasks still run in the integrated PTY. `CustomExecution`
  callbacks run in the extension host, return a `Pseudoterminal`, and drive a
  sessionless `TerminalView`: `onDidWrite` becomes `taskOutput` events fed into
  `TerminalModel`, `onDidClose` becomes `taskClose` (which notifies the host
  with `taskEnded`), and terminal input is forwarded back through `taskInput`
  to `pty.handleInput`. `TaskExecution.terminate()` sends `taskTerminate`;
  custom tasks then finish and invoke `pty.close()` if still open, while shell
  tasks kill their PTY.
- `model::task::TaskProblemMatcherSet` line-buffers task output bytes, strips
  ANSI escapes, runs single or sequential multi-line patterns, extracts
  file/line/column/severity/message/code captures (including combined
  `line,column` / range `location` captures), resolves relative/absolute/
  auto-detected paths and `${workspaceFolder}`/`${cwd}` bases, and applies
  background matcher windows. Dual-line start and end background matching works
  even when a chunk contains the entire begins/problems/ends transcript.
- Task diagnostics are stored in `Workbench::task_diagnostics` (cleared on the
  next task run) and merged into `diagnostics_for`,
  `workspace_diagnostic_counts`, editor squiggles, the status bar and the
  Problems panel; clicking a task problem jumps to its location.
- `model::task::parse_tasks_json` / `load_task_definitions` parse named
  shell/process tasks from `.vscode/tasks.json` and `.bucode/tasks.json`
  (`.bucode` overrides by label) including command/args, `options.cwd`,
  `options.env`, shell override, `isBackground`, per-task platform overrides
  (`windows`/`osx`/`linux` replace command/type/args, merge options and select
  platform-specific `problemMatcher`), legacy top-level platform `tasks`
  blocks, `problemMatcher` as string/object/array (local `declares`, `base`
  inheritance, `pattern` `$name` refs, inline multi-line patterns,
  `background`/`watching`), built-in `$msCompile`, `$lessCompile`,
  `$gulp-tsc`, `$jshint`, `$jshint-stylish`, `$eslint-compact`,
  `$eslint-stylish` and `$go` matcher/pattern catalogs plus the top-level
  default matcher, `dependsOn` (string, array or `{ label }` entries),
  `dependsOrder`, and workspace/file/input variable substitution when
  launched. Tasks with `dependsOn` and no command are
  recognized as compound tasks. `resolve_task_plan_tree` builds a dependency
  tree preserving `dependsOrder` (`Sequence` barriers and `Parallel` fan-out,
  deduped dependencies, compound wrappers omitted, cycles/unknown deps
  rejected); `resolve_task_plan` flattens it for callers that need declaration
  order. `preLaunchTask` drives the tree through `TaskPlanState`: parallel
  ready tasks start simultaneously, sequence stages advance only after their
  current child completes, background tasks mark their plan node ready after
  start, and a failure terminates remaining parallel pre-launch tasks and
  aborts launch.
- Concurrent task execution uses the primary `terminal` plus additional
  `TaskTerminal` entries (each with its own PTY/custom pseudo-terminal,
  `TerminalView`, generation callback and optional problem matcher); terminal
  tabs (`task-terminal-tabs`, `task-terminal-tab-primary`,
  `task-terminal-tab-{i}`) switch the visible terminal by swapping state and
  callback routing resolves events by generation. The extension host also
  exposes `ExtHostMessage::ExecuteTaskByName` / `ExtHostEvent::TaskByNameResult`
  so workbench-initiated launch tasks can resolve tasks registered by extension
  task providers (`vscode.tasks.fetchTasks`/`executeTask`).
- Limits: task terminals are rendered as a tab strip but do not support split
  panes; extension-provider tasks have no `dependsOn`/compound composition;
  local matcher `applyTo` and search-file-location modes and `relatedInformation`
  captures are not implemented, and `onDidStartTaskProcess` is not emitted.
  Custom task definitions are passed to the callback without `${...}` variable
  substitution.

## Debugger

- **Run and Debug state**: `Workbench::debug` is a `workbench::debug::DebugState`
  (session status, launch configurations/compounds, input definitions,
  pending launch prompt, active resolved config, compound children, breakpoints,
  threads, frames, selected frame, scopes/variables, watch entries, Debug
  Console output/input, and the DAP client handle). Every callback carries a
  `debug.generation` fence so events from a closed session are dropped; pending
  requests are correlated by request sequence in `DebugState::pending`.
- **Configuration**: `refresh_launch_configs` / `reload_debug_configs` parse
  `<workspace>/.vscode/launch.json` and `<workspace>/.bucode/launch.json` as
  JSONC via `model::launch::load_launch_workspace` (`.bucode` entries win by
  configuration name/input id, compounds included). It runs on startup, folder
  change, `launch.json` saves and watcher events; adapter settings reload with
  workspace settings. `launch_arguments` resolves `${workspaceFolder}`,
  `${file}`, `${relativeFile}`, `${env:NAME}`, `${input:id}`, etc. at session
  start; adapter lookup is `debugAdapterCommand` → `bucode.debugAdapters[type]`
  → `infer_adapter_command` (`gdb -i=dap`, `debugpy.adapter`, `lldb-dap`,
  `dlv dap`).
- **Launch inputs and compounds**: `parse_launch_file` reads top-level
  `inputs` (`promptString` with description/default/password, `pickString`
  with string or label/value/description options, and `command` with command
  string/args), `configurations`, and `compounds` (stored as `LaunchConfig`
  entries with `request: "compound"`, member names, `stopAll`, and
  `preLaunchTask`). `config_input_refs` scans adapter command, program, args,
  cwd, env, compound members and raw JSON for `${input:id}` references in
  encounter order, deduplicated. Starting a target with missing input
  references prompts sequentially via `PendingLaunch`: `promptString` opens
  `InputPurpose::DebugLaunchInput` (default resolved with workspace/file
  variables, `password` masks rendering), `pickString` opens
  `PaletteMode::DebugInputPick` (`DebugInputOption` payload, default option
  preselected), and `command` resolves command/args via
  `resolve_launch_value` and invokes the extension host through
  `request_extension_command_value`. `ExtHostEvent::CommandResult` carries the
  host command's JSON `result`; `debug_command_input_result` correlates the
  request id with `pending_launch_command`, converts strings/numbers/bools to
  the input value, advances to the next prompt, and cancels the launch with a
  clear error when the command fails or the extension host is unavailable.
  Escape/overlay dismissal cancels the pending launch and its command request.
  `resolve_launch_config` substitutes workspace variables and collected inputs
  across every configuration field and `raw` before `launch_arguments` runs.
  Compound launch validates member names, shares prompted values across
  members, starts the first member through the primary session path
  (`active_config` keeps the resolved config for launch/initialized), then
  starts remaining members as `CompoundChild` sessions with high-bit generation
  ids. `preLaunchTask` (for single configurations and compounds) is substituted
  with workspace/file/input variables and stored in `PendingPreLaunch`; local
  `tasks.json` tasks are flattened with `resolve_task_plan` (nested
  `dependsOn`, compound grouping and dependency ordering) and each command is
  run in turn through the task terminal, while missing local tasks ask the
  extension host to execute a provider task by name. Non-background tasks gate
  launch on exit code 0 (completion is observed through terminal/task-close
  events between sequence steps), background tasks launch/advance after
  starting, and a failing dependency or missing task aborts with an error
  message before any debug adapter starts. Child callbacks handle initialize/launch/setBreakpoints/
  setExceptionBreakpoints/configurationDone, share breakpoints, prefix output
  with `[name]`, and track Starting/Running/Paused/Terminated status plus each
  child's own `DapThread`/stack/selected frame/scopes/variables/expanded vars
  and `variable_paging`. Child `stopped` events request
  `stackTrace`→`scopes`→`variables`; the sidebar's clickable
  `run-session-status` and `run-session-child-{i}` rows set
  `DebugState::selected_session` so Variables/Call Stack render the selected
  session, variable expansion/paging and `setVariable` target that session, and
  toolbar continue/step/pause, frame selection, evaluate/Debug Console and
  watch evaluation route through the selected child's DAP client. Child
  variable pages use the same DAP `filter`/`start`/`count` and
  named/indexed/mixed merge rules as the primary session, including
  `var-more-{path}` continuation rows. Primary selection is `None`. `debug_stop`
  stops the primary and all children; `stopAll` stops remaining sessions when a
  compound member terminates.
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
  `evaluate` with `context: "repl"` backs Debug Console input. The initialize
  response records `supportsCompletionsRequest` and
  `completionTriggerCharacters` (defaulting to `"."`) for the console.
- **Console history and completion**: `DebugState` keeps `console_history`
  (latest 200 unique consecutive submissions, preserved across sessions),
  `console_history_index` and `console_draft` for Up/Down recall, and
  `console_completions: Option<ConsoleCompletionState>`. Non-empty submissions
  append to history and reset the history cursor; editing resets the cursor.
  When the adapter advertises `supportsCompletionsRequest`, typing a trigger
  character or pressing Ctrl+Space sends DAP `completions` with the console
  text, 1-based cursor column and the selected paused frame id. Responses are
  fenced by `console_completion_token`, parsed into `ConsoleCompletionItem`
  (`label`, `text`, `type`, `detail`, `start`, `length`, `selectionStart`,
  `selectionLength`), and rendered as a `debug-console-completions` panel above
  the input with `debug-completion-row-{index}` rows. Typed characters filter
  suggestions locally, Up/Down/PageUp/PageDown change the selection,
  Tab/Enter accepts (replacing the advertised range or `length` characters
  before the cursor and honoring `text` over `label`), and Escape closes the
  popup without clearing the input.
- **Reverse DAP requests**: `DapClient` forwards adapter-initiated requests as
  `DapEvent::ReverseRequest(DapReverseRequest { seq, command, arguments })`
  and exposes `DapClient::respond(request_seq, command, success, body, message)`
  for the workbench to write the matching DAP response. Initialize advertises
  `supportsRunInTerminalRequest` and `supportsStartDebuggingRequest`.
  `runInTerminal` (`panel.rs::debug_run_in_terminal`) parses
  `cwd`/`env`/`args`/`argsCanBeInterpretedByShell` and `kind` (`integrated` or
  `external`; invalid kinds fail cleanly). `env` string entries set child
  variables and `null` entries remove inherited ones (`TerminalSpec::env_remove`
  feeds `CommandBuilder::env_remove` for PTYs and `Command::env_remove` for
  detached processes). `kind: integrated` spawns through the PTY, updates the
  Terminal panel/title, and returns `{processId, shellProcessId}`.
  `kind: external` bypasses the integrated terminal/UI, spawns the command as
  a detached process with null stdio and a reaping wait thread, and returns its
  pid. `startDebugging` (`debug.rs::debug_reverse_start_debugging`) accepts a
  configuration object or workspace configuration name and `launch`/`attach`/
  `compound` request kind. Inline compounds with a `configurations` array and
  named compounds from launch.json are resolved to their workspace member
  configurations; normal configurations inherit the source adapter type when
  `type` is absent. `${input:...}` references across the configuration (or all
  compound members) use workspace launch input definitions and the existing
  launch prompt flow (`promptString`, `pickString`, extension `command`
  inputs); the reverse response is deferred while a `PendingLaunch` prompt is
  active and sent after all inputs resolve, child sessions start (whose
  responses are acknowledged on success) or launch fails/input is cancelled.
  Missing inputs or config parse errors fail immediately. Unsupported reverse
  requests receive failure responses. Reverse requests are handled for both
  primary and compound child adapters.
- **Stop and cleanup**: `debug_stop` bumps the generation, sends `disconnect`
  when active and hands the adapter to an 80 ms reaper thread so the request is
  flushed before shutdown; `debug_restart` does the same and relaunches the
  configuration. `Drop for Workbench` shuts down any remaining adapter.
- **Breakpoints and editor**: F9 and gutter clicks toggle line breakpoints in
  the canonical-path `BreakpointStore`, while "Add Inline Breakpoint"
  (`debug.add_inline_breakpoint`, plus the sidebar action) toggles a
  column-specific breakpoint at the cursor. `Breakpoint` carries
  `column: Option<usize>` (zero-based; `None` for line breakpoints), the store
  sorts by `(line, column)` and keeps line/inline locations distinct; sidebar
  rows show `file:line[:column]` and can enable/disable or remove the exact
  position. While a configured session is active, each change sends a fresh
  `setBreakpoints` for that path with enabled line breakpoints and inline
  breakpoints (1-based DAP `line`/`column`), and response indices map back to
  verified flags/dap ids per position. `render_viewport` draws gutter markers
  (verified/unverified/disabled), inline `inline-breakpoint-{line}-{column}`
  markers at the character column, and, for the selected frame's path/line, a
  full-width debug line plus the gutter arrow. `PersistedSourceBreakpoint`
  stores `column` as an optional field for inline breakpoint restore.
- **Function, data and exception breakpoints**: `DebugState` stores
  `function_breakpoints: Vec<FunctionBreakpoint>`,
  `data_breakpoints: Vec<DataBreakpoint>`, and
  `exception_filters: Vec<ExceptionFilter>`, plus
  `supports_function_breakpoints`/`supports_data_breakpoints` parsed from the
  `initialize` response alongside `exceptionBreakpointFilters` (defaults
  preselect filters and selections persist across sessions by filter id).
  Sidebar Breakpoints controls expose `debug-add-function-breakpoint` and
  `debug-add-data-breakpoint`, rows
  `run-function-breakpoint-{i}`/`run-data-breakpoint-{i}` with enable
  checkboxes, condition editing (`bp-fn-cond-{i}`, `InputPurpose::
  DebugFunctionCondition`), and remove actions; variable rows expose
  `var-data-{path}` ("Break on Value Change") which sends `dataBreakpointInfo`
  with the variable's `variablesReference`/name. Sidebar Exception Breakpoints
  (`run-exception-filters`, `run-exception-filter-{i}`,
  `exception-toggle-{i}`) toggle adapter-provided filters live. Changes send
  DAP `setFunctionBreakpoints` (enabled name/condition/hitCondition),
  `setDataBreakpoints` (`dataId`, selected `accessType`), and
  `setExceptionBreakpoints` (`filters`) with responses updating
  verified/id/message metadata; `dataBreakpointInfo` responses add or reject
  data breakpoints with a clear status/output error. Initial requests are sent
  during configuration for primary and compound child sessions, and live
  updates propagate to active children. The extension bridge mirrors both
  source and function breakpoints in `ExtDebugBreakpoint` (`path`/`line` for
  sources including optional `column` for inline breakpoints, `functionName`
  for functions): `vscode.debug.addBreakpoints` / `removeBreakpoints` upsert or
  remove core function breakpoints by name
  (normalizing condition/hitCondition), send `setFunctionBreakpoints` when a
  session is active, persist via the session save path, and receive verified
  state back through `DebugState`/`ackDebug` snapshots. Core UI function
  breakpoint add/toggle/condition/remove actions likewise flow to the
  extension's `FunctionBreakpoint` objects and `onDidChangeBreakpoints`
  added/removed/changed events.
- **Extension debug API providers/trackers/console**: The shim implements
  `vscode.debug.registerDebugConfigurationProvider` (including
  `DebugConfigurationProviderTriggerKind`) with `resolveDebugConfiguration`
  and `resolveDebugConfigurationWithSubstitutedVariables`. Extension
  `vscode.debug.startDebugging` runs both hooks in the shim before calling the
  parent and skips duplicate provider passes in the workbench; workbench F5
  launches send raw configuration through
  `ExtHostMessage::DebugResolveConfiguration` before launch inputs, then
  resolve variables/inputs and send the substituted phase before spawning the
  adapter (workspace `${...}` variables are substituted between phases,
  returning `undefined` cancels the launch). `provideDebugConfigurations` runs
  when `debug.create_launch` generates a missing launch.json (dynamic-trigger
  providers are skipped for initial generation).
  `registerDebugAdapterTrackerFactory` creates trackers per debug session;
  `DapClient` emits raw `DapEvent::Protocol` messages on send/receive tracked
  via `ExtHostMessage::DebugTrackerMessage`, adapter exits via
  `DebugTrackerExit`, and session lifecycle drives
  `onWillStartSession`/`onWillStopSession`/`dispose` (pending raw messages are
  buffered until the shim creates the session tracker). Unknown DAP events are
  forwarded as `DebugCustomEvent` to
  `vscode.debug.onDidReceiveDebugSessionCustomEvent`, and
  `vscode.debug.activeDebugConsole.append`/`appendLine` append to the core
  Debug Console output via `DebugConsoleAppend`; active session changes fire
  `onDidChangeActiveDebugSession`.
  `registerDebugAdapterDescriptorFactory` exposes `DebugAdapterExecutable` and
  `DebugAdapterServer` classes; workbench launches (primary and compound
  children, resolved one-by-one through `PendingDescriptorLaunch`) send
  `ExtHostMessage::DebugAdapterDescriptor` with session metadata and the
  fallback executable, then start the returned executable descriptor
  (`command`/`args`/`cwd`/`env`, with null env values removing inherited
  variables via `DapSpec::env_remove`) or connect to a `DebugAdapterServer`
  descriptor's TCP `host`/`port` (`DapSpec::server`; host defaults to
  `127.0.0.1`, invalid ports fail clearly). `DapClient` uses `TcpStream`
  reader/writer clones for server sessions and shuts the socket down on stop;
  stdio adapters keep the child process path.
- **Breakpoint persistence**: `model/session.rs` adds
  `PersistedSourceBreakpoint` (including optional zero-based `column` for
  inline breakpoints), `PersistedFunctionBreakpoint`,
  `PersistedDataBreakpoint`, and `PersistedExceptionFilter` arrays to
  `SessionState` with serde defaults for backward compatibility.
  `Workbench::build_session_state` serializes source breakpoints (workspace-
  relative path where possible, line, enabled, condition/hit condition/log
  message), function breakpoints (name, condition, hit condition, enabled),
  data breakpoints (data id, description, access type, enabled), and exception
  filter definitions/selections. `restore_debug_breakpoints` /
  `reload_debug_breakpoints` clear and repopulate the core stores from
  `<config>/User/sessions/<workspace-hash>.json` on startup (including when an
  explicit file is opened), folder changes, and explicit reloads, while
  resetting session-specific verified flags, adapter ids, hit counts and
  messages. Every breakpoint/filter mutation and extension breakpoint update
  schedules a session save; `Drop for Workbench` flushes a dirty session
  synchronously, and restored breakpoints drive the adapter requests on the
  next debug launch.
- **Variables and watches**: `DapScope`/`DapVariable` retain
  `indexedVariables`/`namedVariables` metadata. Expanding a container sends
  DAP `variables` with `filter: "named"` and `filter: "indexed"`,
  `start`/`count` in `VARIABLE_PAGE_SIZE = 100` slices, stores progress in
  `DebugState::variable_paging` (`named_total/named_loaded` and
  `indexed_total/indexed_loaded`), and renders a clickable `var-more-{path}`
  "Show more" row. Mixed containers fetch named children followed
  automatically by the first indexed page, named-only containers page named
  children, and each subsequent `Show more` continues the next pending filter
  until both totals are loaded. `supportsVariablePaging` is advertised in
  `initialize`. Watch `evaluate` responses retain `variablesReference` and
  optional `indexedVariables`/`namedVariables`; `watch-expand-{i}` toggles the
  shared variable tree (`var-watch-*` rows) and supports nested child expansion
  and set-value editing. Watch rows also expose `watch-edit-{i}` which opens an
  `InputPurpose::DebugEditWatch` prompt; `update_watch` validates non-empty and
  unique expressions, clears the cached result/metadata and re-evaluates paused
  watches.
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
  framing, typed responses, events and reverse requests; the workbench
  callback posts `DapEvent`s through `UiSender` to
  `on_dap_event(generation, event)`, which updates pending requests, handles
  reverse `runInTerminal`/`startDebugging` requests and refreshes
  stacks/scopes/breakpoints. Each session uses its own stdio adapter; compound
  launches run one primary adapter plus child adapters.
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
  Extension terminals support multiple concurrent PTYs: the primary
  `terminal`/`ext_terminal_id` holds the visible one and additional
  `ExtTerminal` entries keep independent sessions, output buffers and
  generations; `show()` swaps the selected terminal into the primary slot
  (preserving the previous primary as an extra), `sendText`/`dispose` route by
  extension terminal id, and the terminal tab strip includes clickable
  `ext-terminal-tab-{id}` entries. Extension-created terminals can also use
  pseudoterminals: the shim sends `terminalCreate` with `pty: true`, the
  workbench tags the terminal with the extension pty id and forwards
  `terminalPtyOpen/Input/Resize/Close`; the shim routes
  `onDidWrite`/`onDidClose`/queued input. Terminal profile providers activate
  on `onTerminalProfile:<id>` and launch their resolved profile. Tasks use
  these terminals: task providers activate on `onTaskType:<type>`, and
  shell/process/custom execution tasks run in terminal tabs (custom execution
  hooks a `Pseudoterminal` and reports exit codes through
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
- **Search**: worker threads scan the cached workspace file index with
  settings/file-index excludes plus UI include/exclude glob filters, case and
  whole-word matching, and optional `fancy-regex` regular expressions
  (`SearchOptions` / `search_text_in_files_with_options`); invalid regexes
  surface `search_error` in the sidebar and status message, and results are
  generation-guarded. Search-field focus (`SearchField::{Query, Include,
  Exclude}`) routes typing/backspace to the active box and re-runs live
  search.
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

- Debugger limits: one primary launch/attach session plus compound child
  sessions; compound children start/stop concurrently with selectable
  call-stack/variables/stepping/console/watch UI and variable paging;
  `${input:...}` supports `promptString`, `pickString`, and extension-host
  `command` inputs (no built-in command input fallback); `preLaunchTask`
  executes named shell/process tasks from `tasks.json` (including
  `dependsOn`/compound task chains, including parallel `dependsOrder` with
  concurrent task terminals) or extension task providers;
  source/function/data/exception-filter breakpoints are supported through the
  core UI and DAP requests, and `vscode.debug` mirrors/synchronizes source and
  function breakpoints (including constructor fields, conditions, hit
  conditions, enabled/verified state, add/remove API calls and
  `onDidChangeBreakpoints` events), though function breakpoints do not carry
  logpoints
  (source breakpoint conditions, hit counts and `{expr}` logpoints are
  evaluated by bucode through DAP `evaluate` and also forwarded in
  `setBreakpoints`, and variables with a `variablesReference` expand lazily
  with editable values via DAP `setVariable` and named/indexed/mixed paging;
  watch expressions can be edited, re-evaluated and expanded into child
  variables; the Debug Console supports history recall and adapter
  `completions` requests), and several adapter capabilities; `runInTerminal`
  supports integrated PTYs, detached `external` execution and null env removal,
  `startDebugging` resolves launch inputs and inline/named compounds into child
  sessions, and other reverse DAP requests are declined cleanly. Tasks support
  `tasks.json` `dependsOn`/compound sequencing with parallel `dependsOrder`,
  concurrent task terminals, and per-task `windows`/`osx`/`linux` command
  overrides, though extension-provider task dependency composition remains
  unimplemented. `launch.json` variables resolve at session start; persisted
  breakpoints restore before the next session and resend to the adapter.
- Opening and saving files remain synchronous; opening a 25 MiB file takes
  ~100 ms. Search, git, LSP, PTY, watcher, extension host and autosave are
  asynchronous.
- Above `MAX_WRAP_LINES` (50,000) word wrap and folding are disabled to keep
  the O(lines) layout rebuild off the typing path. Line access mid-file in
  the rope has an O(chunk) newline scan (~11–42 µs in the large-file bench).
- Syntax highlighting is disabled above 150,000 lines / 8 MB; far jumps resync
  48 lines before the target, which can mis-colour multi-line constructs that
  started earlier.
- Fold detection falls back to heuristics (braces/indent) when no extension
  folding-range provider applies. String/comment skipping is approximate, not
  parsed.
- Multi-cursor supports point cursors (no per-cursor selections, no
  multi-cursor paste/indent/word-delete); undo of a multi-cursor edit relies
  on document coalescing.
- Snippets (`model/snippet.rs` + `TextDocument::insert_snippet`) support nested
  placeholders, choices, repeated tab-stop mirrors (edits propagate to all
  occurrences), common `TM_*` variables, and regex transforms
  (`${1/regex/format/options}`, `${TM_FILENAME/regex/format/options}`) with
  capture refs (`$1`, `${1}`), canonical case transforms (`/upcase`,
  `/downcase`, `/capitalize`, `/pascalcase`, `/camelcase`, `/snakecase`,
  `/kebabcase`) and `g`/`i`/`m`/`s` options. Stop navigation skips repeated
  indexes. Limits: mirrored deletions/undo do not propagate to mirror copies,
  transform formats do not support conditional grammar beyond capture/case
  transforms, and mirrored stops expose only the primary selection.
- Editor groups support nested horizontal/vertical grids with arbitrary group
  count (Split Editor Right/Down; each splitter adjusts its adjacent pair); no
  tab drag/reorder/overflow scrolling or horizontal scrollbar thumb dragging.
- Find is single-line, capped at 2,000 matches; workspace search skips files
  over 512 KiB / >20,000 files and returns limited hits per file.
- Extension shim is a focused subset: `vscode.debug` mirrors the active core
  session plus source and function breakpoints (with add/remove, conditions,
  hit conditions and verification events), exposes debug configuration
  providers, executable and TCP `DebugAdapterServer` descriptor factories,
  inline `SourceBreakpoint` columns, debug adapter trackers, custom session
  events, `activeDebugConsole` and `onDidChangeActiveDebugSession`; provider
  resolution runs for extension `vscode.debug.startDebugging`, workbench F5
  launches (raw and substituted phases around input prompts) and
  `provideDebugConfigurations` during launch.json creation. Language provider
  kinds are broad, including chat participants, language-model providers and
  inline completions; some workbench UI/features (for example full
  semantic-token styling, linked editing, color decorators, or every proposal
  API) remain partial or ignored.
  Tree views, sidebar webview views, native webview panels (HTML subset, no
  extension scripts executed in the webview), webview serializers, URI
  handlers, virtual documents/filesystems, file watchers, custom editors,
  pseudoterminal terminals/tasks, action notifications, `showQuickPick`
  (single-select UI, `canPickMany` resolves one item), `showInputBox`,
  `createTerminal`/`sendText`/`show`/`dispose` (multiple concurrent integrated
  extension terminals with independent PTYs, tab switching and disposal),
  language providers for completion, hover, definition, references, document
  symbols, document and range formatting, folding ranges, semantic tokens
  (document/range providers with legends and builders), signature help, inlay
  hints, and code lenses, and task providers/`fetchTasks`/`executeTask`
  (shell/process/custom executions, background flags, termination and
  contributed problem matchers) are implemented, along with Open VSX
  marketplace/VSIX installs with the limits described in README.md. Task
  executions run in concurrent terminals (with a tab strip for switching the
  visible terminal), background tasks are flagged, and built-in problem matcher
  catalogs are not implemented.
  Semantic token modifiers are not styled and result-id delta reuse is not
  implemented; signature help auto-triggers only on `(`/`,` and ignores
  provider trigger-character metadata; inlay hints do not execute text edits
  or commands and do not participate in wrap-width calculation; code lenses
  render inline at line start and do not subscribe to change events. Other
  provider kinds (selection ranges, call hierarchy, document links, etc.) are
  accepted as no-op disposables. It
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
