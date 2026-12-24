# Architecture

The map of bucode: what is where, which rules hold everywhere, and what to know
before changing a part. It follows the layering rscode uses (models separate
from the UI, commands as the single path for actions), adapted to BUI.

## What the app is

bucode is a native code editor in Rust drawn with BUI (the Blender UI engine
decoupled from Blender). It is one process: the BUI window owns the layout,
input and drawing; there is no Electron, webview, DOM or JavaScript runtime.

Today it is a workbench and editor core (explorer, search, tabs, text editing,
find, command palette, quick open, status bar). It is not yet a 1:1 VS Code
port: there is no extension host, terminal, debugger or language server. The
long-term aim is rscode's shape — native workbench + unmodified VS Code
extension host — on BUI's GPUI-compatible Rust API.

## Crate layout

One crate, two layers, plus process glue:

| Path | Owns |
|---|---|
| `src/model/` | Plain data and algorithms. No `blenderui` imports, no window state. |
| `src/model/document.rs` | `TextDocument`: lines, selection, cursor motions, edits, coalescing undo/redo, find, save. |
| `src/model/syntax.rs` | `Language`, `Token`, `SyntaxHighlighter` (stateful line lexer, lazy per-line state cache). |
| `src/model/workspace.rs` | `Workspace`: folder tree with lazy children, file index, git branch, text search. |
| `src/model/fuzzy.rs` | Subsequence fuzzy match with scoring + match positions, highlight runs, ranking. |
| `src/model/commands.rs` | `COMMANDS` table: id, title, group, keybinding. |
| `src/workbench/` | BUI views. Every file is an `impl Workbench` block plus small helpers. |
| `src/workbench/mod.rs` | `Workbench` state, document/tab operations, `execute_command`, input dispatch helpers, geometry/scroll, `Render` root. |
| `src/workbench/titlebar.rs` | Client-side title bar, menus (title + dropdown layer), window control areas. |
| `src/workbench/sidebar.rs` | Activity bar, Explorer tree, Search panel, placeholders. |
| `src/workbench/editor.rs` | Key dispatch (`handle_key`), tabs, breadcrumbs, viewport rendering, find widget, pointer/wheel handlers. |
| `src/workbench/overlay.rs` | Command palette, quick open, input prompts (open folder, save as, go to line), confirmation dialog. |
| `src/workbench/statusbar.rs` | Status bar. |
| `src/workbench/theme.css` | Dark Modern-inspired stylesheet (embedded with `include_str!`). |
| `src/app.rs` | CLI parsing, font loading, native window creation, headless screenshot mode. |
| `tests/workbench.rs` | Headless end-to-end tests driving the real window and events. |
| `bench/` | Whole-app benchmark vs rscode and VS Code: `bench.py` runner, `sampler.py` process-tree sampler, `window.py` X11 probe, `RESULTS.md` and raw `results/*.tsv`. Definitions follow rscode's `port/tools/perf/bench`. |

## Invariants

1. **Models are UI-free.** `src/model/*` never imports `blenderui`; its tests
   need no window and run in milliseconds. Anything a model needs from the UI
   (clipboard text, viewport size) is passed in by `Workbench`.
2. **`Workbench` is the only owner of window state.** Documents, workspace,
   focus, overlay, menu, find state, search results and measured geometry live
   here. Views read it during render; closures reach it through `cx.listener`.
3. **Commands are the single action path where one exists.** Menus, the
   command palette and global shortcuts call `execute_command(id)`. Direct
   editor operations (typing, motions) are model operations and also have
   commands where the palette exposes them.
4. **Text positions are character columns**, not bytes. Tabs have width 4 and
   are expanded only at display/hit-test time (`display_col`,
   `raw_col_for_display`, `expand_tabs`). Byte offsets exist in syntax tokens
   and lexing; both sides stay on the line being drawn.
5. **Render performs no I/O and never blocks.** Rendering reads models and
   builds elements. Model mutations happen in event handlers or commands.
   Current exception: opening a file, saving and workspace text search are
   synchronous; moving them to a worker via BUI's `ui_sender`/`App::send` is
   roadmap item 1.
6. **Input handlers use geometry measured during the last render.** The window
   rectangle, editor viewport origin/size, gutter width and monospace advance
   are stored in `Workbench` (`geom`, `gutter_w`, `char_w`) each frame.
   Handlers never query layout.
7. **Focus is logical, not BUI widget focus.** BUI routes keys to the focused
   element and bubbles to the root `body#app`, which has the single
   `on_key_down` listener. `Workbench::focus` (`FocusArea`) decides what a key
   means; the render sets BUI focus to `"app"` when nothing is focused so key
   events always reach the root.

## Rendering and events

**Root render** (`Workbench::render`):

1. Compute `Geom` from `window.viewport_size()` and the layout constants
   (`TITLE_H`, `TAB_H`, `BREADCRUMB_H`, `STATUS_H`, `ACTIVITY_W`, `SIDEBAR_W`).
2. Measure the monospace advance using `#charprobe` (ten `0`s, off-screen). If
   the measurement is not available yet or changed, request one more frame via
   `window.refresh()` (bounded attempts).
3. Set focus to `"app"` if none; set the native window title.
4. Build title bar → main (activity bar, sidebar, editor column) → status bar
   → menu layer → overlay layer.

**Editor viewport** (`editor.rs::render_viewport`):

- Visible rows = `floor(scroll_y / LINE_H)` through `visible_rows + 2`;
  each row is a `div.code-line` positioned absolutely at
  `(gutter_w + TEXT_PAD - scroll_x, line * LINE_H - scroll_y)`.
- For each visible line, `TextDocument::highlight_line(i)` returns tokens
  (byte ranges) and the renderer emits one `span` per token run, expanding
  tabs with the running display column. Gaps between tokens render in the
  default text colour.
- Layers beneath the text: current-line highlight, selection rectangles, find
  highlight rectangles. Above/beside: cursor, fixed gutter with line numbers,
  vertical scrollbar track/thumb, find widget, hidden probe.
- `Editor` layout is virtualized: cost per frame depends on the viewport, not
  the file length (token state for skipped lines is computed lazily and cached
  in `SyntaxHighlighter::states`).

**Mouse**: window coordinates → `position_from_point` (stored geometry,
`scroll_x/y`, tab-aware `raw_col_for_display`). Press sets cursor (Shift
extends, double-click selects a word), drag updates selection while the left
button is held, wheel scrolls (`scroll_y -= delta * 3 * LINE_H`; Shift for
horizontal), gutter press selects the line, scrollbar track press pages.

**Keys** (`handle_key`): overlays consume keys first (palette, input, confirm),
then menus (Escape), then Ctrl shortcuts (palette, quick open, save, save-as,
sidebar toggle, explorer/search panels, close, new, goto line, find), then the
focused area:

- `Editor`: motions with Shift extension, Return (auto-indent; between braces
  it indents and places the closing brace on its own line), Backspace/Delete
  (single-char deletions coalesce in undo; Backspace in an empty pair deletes
  both), Tab/Shift+Tab, Ctrl+Z/Y, Ctrl+A/C/X/V, Ctrl+←/→/Home/End, Ctrl+/
  (`toggle_line_comment`), printable text via `keystroke.key_char`
  (`TextDocument::type_char`: auto-closes brackets/quotes, overtypes a
  matching closer).
- `Find`: query editing jumps to the first match; Enter/Shift+Enter step
  cyclically; Escape closes and returns focus to the editor.
- `Search`: query editing, Enter runs `workspace::search_text`.
- `Explorer`: Up/Down move selection, Left/Right collapse/expand, Enter
  opens or toggles.

## The BUI layer

- The Rust crate is `blenderui` 0.6 (`crates.io`). Elements are `Div`s built
  with builder methods or `rsx!`; the app uses builders and a CSS stylesheet
  (`<style>` element + classes) rather than Tailwind utilities for the shell.
- Fonts: JetBrains Mono Regular/Bold are embedded and registered with
  `blenderui::add_font`; the UI font for chrome is the engine's Inter.
- Window decorations are client-side: `WindowOptions { window_decorations:
  WindowDecorations::Client, .. }`; the title bar marks the drag area with
  `WindowControlArea::Drag` and the min/max/close buttons with `Min`, `Max`,
  `Close`. Elements with click handlers inside the drag region automatically
  stay interactive (BUI's window-control hit testing).
- Text fields in the palette, prompt and search panel are custom `div` inputs
  driven by the root key handler rather than native form controls, so key
  handling is identical in headless tests and the live app. Trade-off: no IME
  or text-field selection inside those prompts yet.
- BUI runs one `Application` per process; headless tests hold the global lock
  and run sequentially. `Application::headless()` uses the same layout and
  rasterizer as a native window, with a virtual clock.

## State and layout details

- `OpenDoc` holds a `TextDocument` plus per-tab `scroll_x`/`scroll_y`.
- Untitled buffers have `path: None`; `Ctrl+S` opens the save-as prompt.
- Dirty state: `TextDocument::saved_hash` is compared on undo/redo; edits set
  `dirty = true`. Saving clears it.
- Closing a dirty tab opens `Overlay::Confirm { action: CloseTab(idx) }`;
  Save writes (or prompts for a path if untitled), Don't Save discards, Cancel
  keeps the tab.
- Overlays replace each other (`Overlay::{None, Palette, Input, Confirm}`);
  the menu dropdown is an independent layer rendered above a click-catching
  scrim.
- `Workspace::file_index` is built on folder open (ignored directories skipped,
  capped) and rebuilt after a new untitled file is saved. `reveal` expands the
  ancestor chain of an opened file in the tree.
- Geometry constants live in `src/workbench/mod.rs` and mirror the CSS pixel
  sizes in `theme.css`; keep them in sync when changing the shell.

## Known trade-offs and gaps

- Text storage is `Vec<String>` with line-based edits: O(lines) on newline
  insertion, fine for typical source files, not a rope for multi-megabyte
  files.
- Highlighting is a hand-written line lexer. It handles block comments, Python
  triple-quoted strings, JS template literals and Markdown fences across
  lines, plus single-line raw strings and most common constructs, but it is
  not a grammar (no TextMate/tree-sitter, no semantic tokens, approximate regex
  and nested-template handling).
- No horizontal scrollbar draggable thumb, no scrollbar-thumb dragging; tabs
  do not overflow-scroll or reorder; no split editor groups.
- Cursor is solid (no blink) to keep the window fully idle when nothing
  changes.
- Single-line find only (matches do not span lines), capped at 2 000 matches.
- Search returns at most one hit per line (first column), capped at 300
  results; files over 512 KB are skipped, binary files (NUL in the first
  1 KB) are skipped, and the file walk is capped at 20 000 files.
- I/O, tree loading and search are synchronous on the UI thread (see
  invariant 5).
- Native close button closes the window without a dirty-buffer prompt; only
  tab closing prompts.

## Adding things

- **Command**: add an entry to `model/commands.rs::COMMANDS`, handle its id in
  `Workbench::execute_command`, bind a shortcut in `editor.rs::handle_key` if
  needed. Menus and the palette pick it up from the table automatically.
- **Language**: add a `Language` variant (`name`, `badge`, `from_path`), a
  lexer (or a `LangSpec` for C-like languages), and a badge class in
  `sidebar.rs::lang_class` + `theme.css`.
- **Sidebar panel**: add a `SidebarView` variant, an activity-bar item in
  `render_activity`, and a body renderer in `render_sidebar`.
- **Overlay**: add an `Overlay` variant, render it in `render_overlay`, and
  route its keys before the area dispatch in `handle_key`.
