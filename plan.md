# bucode core parity plan

## Goal

Make the **core editor and workbench** indistinguishable from VS Code for the same
inputs and workflows, while remaining a native Rust/BUI application that obeys
`AGENTS.md` performance, dependency, and architecture rules.

The extension-host/API/shim/marketplace workstream is owned separately and is
being implemented concurrently. This plan covers core bucode only and defines
the integration contracts the extension work needs.

## Definition of done

Core parity means:

1. Every VS Code built-in command used by the workbench has a compatible ID,
   dispatch path, argument handling, enablement state, and test.
2. Keybindings, context keys, menus, settings scopes, and configuration events
   behave like VS Code.
3. Editor editing semantics match: selections, multi-cursor, undo grouping,
   find/replace, folding, snippets, IME/Unicode, diff/merge.
4. Language features are complete for both LSP and built-in language services.
5. Workbench applications reach feature parity: search, Git/SCM, debug,
   terminal, tasks, testing, comments, notebooks, chat UI, remote surfaces where
   in scope.
6. Platform surfaces and CLI match VS Code sufficiently that existing workflows
   and scripts work unchanged.
7. Startup, binary footprint, memory/PSS, typing latency, scrolling, large-file
   open, syntax/find, and idle CPU do not regress.

## Scope and ownership

### In scope (core bucode)

- `src/model/**` (UI-free models)
- `src/workbench/mod.rs`, `editor.rs`, `sidebar.rs`, `panel.rs`, `overlay.rs`,
  `navigation.rs`, `multicursor.rs`, `cursor_undo.rs`, `lsp.rs`, `debug.rs`,
  `git.rs`, `problems.rs`, `settings.rs`, `statusbar.rs`, `titlebar.rs`, `themes.rs`,
  `theme.rs`, `chat.rs` (core UI only), and related workbench files
- `src/services/lsp.rs`, `src/services/dap.rs`, `src/services/pty.rs`,
  `src/services/watcher.rs`, `src/services/persist.rs`
- Core tests and benchmarks

### Owned by the extension workstream (avoid unless coordinated)

- `src/services/exthost.rs`
- `src/services/exthost/host.js`
- `src/services/exthost/vscode-shim.js`
- `src/workbench/extensions.rs`
- `src/services/marketplace.rs`
- `src/services/vsix.rs`
- Extension-specific tests (`tests/exthost.rs`, `tests/exthost_debug.rs`)

### Shared integration points needing coordination

- `src/workbench/webview.rs` when the webview engine/API changes
- `src/model/commands.rs` and `src/workbench/mod.rs` for command bridges
- `src/model/keymap.rs` for contributed keybindings/menus
- `src/model/settings.rs` for contributed configuration
- `src/model/document.rs` for extension document/provider hooks

## Current baseline

- Working tree has uncommitted command alias work in `src/model/commands.rs`
  (`canonical_command_id`), `src/workbench/mod.rs`, and `tests/workbench.rs`.
  Verify, commit, and push this before starting new core work.
- Known core gaps from `ARCHITECTURE.md`/`README.md`:
  - Multi-cursor is point-only; no per-cursor selections, paste, indent, word/line
    delete, or durable multi-cursor undo semantics.
  - Snippets have limited mirrored deletion/undo and transform grammar.
  - Editor find returns every match with visible-row-bounded rendering and
    query/replace history, but replace preview and search editor parity remain
    gaps.
  - Folding/wrap are heuristic; sticky scroll, bracket pair colorization/guides,
    and exact word-wrap behavior are incomplete.
  - No diff editor or 3-way merge editor.
  - LSP semantic token styling/modifiers and delta are partial; provider kinds
    such as selection ranges/call hierarchy/document links are incomplete.
  - Semantic token modifiers unstyled; signature help trigger metadata ignored;
    inlay hints ignore commands/edits and wrap width; code lenses do not refresh.
  - Editor groups lack tab drag/reorder/overflow scrolling and scrollbar thumb
    dragging.
  - Native close does not prompt for dirty buffers.
  - Task platform overrides and extension-provider dependency composition are
    missing; built-in problem matcher catalogs are not implemented.
  - Debugger has one primary session plus compounds; some reverse requests and
    adapter features remain unimplemented.
  - No remote/SSH; workspace search has file/result caps; Git is CLI-based;
    terminal is focused VT100; Linux/X11 primary, macOS experimental, Windows
    unverified.
- `pulldown-cmark 0.13.6` was added and downloaded; offline Cargo commands should
  work.

## Workstream 0 — Parity harness and guardrails

Purpose: make progress measurable and prevent regressions.

### 0.1 Compatibility matrix

Create a generated/checked source-of-truth matrix for core parity:

- Command IDs and aliases (from `model/commands.rs`) with implementation status,
  arguments/return values, enablement context, and test references.
- Settings keys/defaults/scopes/language overrides and change notification
  status.
- Keybinding defaults and `when` contexts; menu contribution points.
- Built-in language features and LSP capabilities.
- Workbench UI surfaces and platform features.
- Known intentional differences with explicit reason and test/issue reference.

Suggested location: a small `docs/parity.md` plus a generator/test in
`tests/` that checks command IDs and settings referenced by the matrix exist.

### 0.2 Test infrastructure

- Add headless workbench test helpers where missing for state setup, key input,
  command execution, and assertions.
- Extend `tests/support/mock_lsp.py` and `tests/support/mock_dap.py` cases for
  each new capability.
- Add visual/state fixtures for themes, layout, focus, tabs, overlays, and
  dirty close behavior (snapshot or structural assertions; avoid brittle pixels
  if not portable).
- Add CLI/integration tests for file open, encode/EOL, session restore, dirty
  close, and workspace operations.
- Keep extension tests owned by the extension workstream.

### 0.3 Performance guardrails

Before non-trivial work, record expected benchmark impact per `AGENTS.md`. Use:

- `src/bin/largefile-bench.rs`, `scroll-bench.rs`, `typing-probe.rs`
- `bench/footprint.py` and `bench/run.sh` where practical
- Release binary size checks for any new dependency

Add microbenchmarks for new hot paths (keybinding/when evaluation, selection
commands, find/replace streaming, fold/wrap, LSP token updates, terminal parse).

### 0.4 Integration contracts for extension work

Publish and test core-facing contracts so the extension team can build against
them without touching core internals:

- `execute_command` with VS Code IDs, arguments, return values, and error
  reporting.
- Context-key get/set and change notifications.
- Menu/keybinding contribution lookup.
- Settings schema/scopes and `onDidChangeConfiguration` events.
- Editor operation API for extension providers: apply edits/workspace edits,
  reveal range, selections, decorations, snippet insertion.
- Provider invocation boundaries for language features, tasks, debug adapters,
  SCM, tests, comments, terminal profiles.
- Document sync/versioning and URI/virtual-file routing hooks.

**Exit criteria:** matrix exists and is tested; headless helpers and mock
fixtures exist; benchmark baseline recorded; current uncommitted command-alias
change is committed and pushed.

---

## Workstream 1 — Commands, keybindings, context, and input foundation

This is the action layer for the entire workbench.

### 1.1 Command system (`src/model/commands.rs`, `src/workbench/mod.rs`)

- Complete VS Code built-in command ID catalog for core workbench actions.
- Normalize all known VS Code IDs via `canonical_command_id` before dispatch;
  preserve arguments and return values.
- Implement a command registry abstraction rather than a giant `match` where
  practical, while keeping hot-path dispatch cheap.
- Track command enablement from context keys for palette, menus, and keybindings.
- Add clear error/diagnostic behavior for missing commands; no silent swallowing.
- Cover commands used by keybindings, menus, editor actions, debug, tasks,
  terminal, search, SCM, settings, and quick input.

### 1.2 Context keys and `when` clauses (`src/model/keymap.rs`, `src/workbench/mod.rs`)

- Implement the full VS Code `when` grammar: `==`, `!=`, `=~`, `&&`, `||`, `!`,
  parentheses, quoted/unquoted values, `isMac`/`isLinux`/`isWindows`,
  `resourceScheme`, `editorLangId`, `inDebugMode`, etc.
- Evaluate efficiently with a parsed expression cache if profiling shows repeated
  string parsing on key/menu/focus paths.
- Maintain context keys for focus, editor state, selection, language, read-only,
  dirty, terminal, debug, SCM, chat, remote, and extension `setContext` values.
- Add tests for precedence, parentheses, escaped values, and unknown keys.

### 1.3 Keybinding and menu resolution (`src/model/keymap.rs`)

- Full precedence: user > workspace > extension contributed > default; platform
  overrides; `when` specificity.
- Chords, multi-key sequences, key repeat, key dispatch when an overlay/input is
  focused, and disabling commands with `when: false`.
- Keybinding editor UI with search, recording, conflict detection, reset, and
  JSON sync.
- Menu contribution points used by core UI: command palette, editor context,
  explorer, tabs, terminal, debug, SCM, status bar, title bar, activity bar.

### 1.4 Quick input, notifications, output, dialogs

- `QuickPick` UI: multi-select, separators, item buttons/descriptions/details,
  active/selected items, match highlighting, back/forward, accept/change/button
  events.
- `InputBox`: validation, prompt/placeholder, password mode, value selection,
  back navigation, cancellation.
- Notifications: severity, actions, sources, progress, dismiss/persist, do not
  show again.
- Output channels: separate channels, filtering, levels, timestamps, reveal,
  clear, max buffer bound.
- Modal confirmation dialogs and "Save/Don't Save/Cancel" flows.
- Progress notifications and status-bar progress.

**Exit criteria:** every core built-in command ID resolves; keybinding/when tests
cover precedence and chords; quick input/notification/output/dialog primitives
are reusable by debug/tasks/Git/extensions; headless tests pass.

---

## Workstream 2 — Workbench shell, settings, workspace, and explorer

### 2.1 Layout and focus (`src/workbench/mod.rs`, `sidebar.rs`, `panel.rs`, `statusbar.rs`, `titlebar.rs`)

- Activity bar, sidebar, secondary sidebar, panel, status bar, title bar parity.
- Panel maximize, zen mode, centered layout, fullscreen, layout customization,
  persisted sizes/visibility.
- Exact focus indicators, tab order, keyboard navigation, escape/focus commands.
- Tab management: drag/reorder, move between groups, overflow scrolling,
  preview/pinned/dirty states, reopen closed editor, close others/saved/all,
  tab context menus, group split/move commands.
- Native close prompt for dirty buffers; quit confirmation.
- Window title format settings and file/folder representations.

### 2.2 Settings and configuration (`src/model/settings.rs`, `src/workbench/settings.rs`)

- Settings schema metadata, categories, descriptions, enums, and defaults.
- Scopes: default/user/workspace/folder/language-specific/remote if applicable.
- JSONC editing with comments/trailing commas and schema-assisted validation.
- Settings UI: search, modified indicators, scope selector, language overrides,
  sync with JSON, reset, grouping.
- Setting aliases/migrations from VS Code names.
- Configuration change events consumed by core and exposed to extension track.
- Profiles/settings sync surfaces where core-owned.

### 2.3 Workspace and session (`src/model/workspace.rs`, `src/model/session.rs`, `src/services/persist.rs`)

- Multi-root `.code-workspace` support, folder add/remove/reorder, workspace trust.
- Recent files/workspaces, reopen with encoding/EOL, folders as workspaces.
- Backup/hot exit, untitled buffers, crash recovery, dirty restore prompts.
- Session restore of editors/groups/scroll/selection/folds/terminals/search state.
  - Implemented: editor find and workspace search histories, workspace query,
    replace/options/include/exclude toggles, and pending search re-run when the
    Search view renders. Group layout and terminal/search result restoration
    remain partial.
- Workspace-scoped UI state and extension storage integration points.

### 2.4 Explorer and file operations (`src/workbench/sidebar.rs`, `src/model/workspace.rs`)

- Typed file operations: create/rename/delete/duplicate/copy path/relative path,
  reveal in explorer/OS, open to side.
- Multi-select, copy/paste, drag/drop move copies, confirmation for destructive
  operations, undo where VS Code supports it.
- Tree sorting, compact folders, hidden/exclude filters, file decorations from
  SCM/diagnostics/extension points.
- Context menus derived from menu contributions.

### 2.5 Status bar and title bar parity

- Left/right item priority/alignment, click commands, tooltips, accessibility.
- Remote indicator, problems summary, encoding/EOL/language/indent/line-ending
  pickers, undo/redo availability, SCM branch/sync item, extension contributions.
- Title bar menus, custom title bar, window controls, command center.

**Exit criteria:** layout/session/settings/explorer tests pass; tab drag/reorder
and dirty close are covered; key settings behave with VS Code JSONC files;
multi-root workspace opens/restores correctly.

---

## Workstream 3 — Editor core parity

### 3.1 Text model and editing semantics (`src/model/document.rs`, `src/model/rope.rs`, `viewmap.rs`)

- Verify rope edit/undo/redo transaction boundaries match VS Code grouping.
- Untitled/read-only/large-file modes, encoding/EOL detection/conversion,
  external change conflict resolution, save participants integration point.
- Grapheme clusters, combining marks, tabs/indent handling, Unicode identifiers,
  IME composition, bidi handling where BUI permits.
- Correct line/column mapping across wrap, folds, and tabs; performance proof for
  view-map updates.

### 3.2 Selections and multi-cursor (`src/model/document.rs`, `src/workbench/multicursor.rs`, `cursor_undo.rs`)

- Replace point-only extra cursors with per-cursor selections and primary
  selection semantics.
- Multi-cursor commands: add cursor above/below/line ends, select all occurrences,
  add next occurrence, skip occurrence, undo cursor, box/column selection.
- Multi-cursor editing: insert, paste, cut/copy, indent/outdent, delete word/line,
  type-over, surround, snippet expansion, selection-per-cursor.
- Atomic edit application and undo groups per cursor transaction; preserve
  tracked ranges/stickiness across edits.
- Tests for overlapping edits, zero-length selections, reversed selections, and
  undo/redo restore of all cursors.

### 3.3 Selection and editing commands

Implement/complete the VS Code command set:

- Cursor/selection movement: char/word/line/document/page, smart select
  expand/shrink, select line/word/all, column/line selection, add cursors,
  cursor undo/redo.
- Line operations: indent/outdent, move lines, duplicate, delete, join,
  transpose, sort ascending/descending (selection or document), trim trailing
  whitespace, insert line before/after.
- Comments: toggle line, block comment, comment/uncomment selection, language
  config integration.
- Case transforms and clipboard operations with selection/multi-cursor support.
- Navigation: go to line/definition/declaration/type/implementation/references/
  symbol/file/symbol in workspace, bracket jumping, last edit location,
  navigation history, breadcrumbs/outline reveal, peek views.
- Refactors/actions: rename/prepare rename, quick fix/fix all, source actions,
  organize imports, format document/selection/on save/on type.
- Linked editing.
- Snippets: full tab-stop navigation, nested placeholders, choices, mirrors,
  deletion/undo mirror propagation, primary selection per stop, transforms grammar
  parity/limits documented.

### 3.4 Find/replace and search editing

- Document find: multiline, regex, preserve case, whole word, selection-only,
  replace one/all/selection, wrapping, match count/navigation, exact
  replace-all over any match count with bounded per-frame rendering, and
  session-persisted query/replace history navigation are in place. Replace
  preview and replace-in-selection remain gaps.
- Find widget parity: selection/case/word/regex/preserve-case toggles and
  replace expand/collapse exist; accessibility and full VS Code replace-button
  state remain gaps.
- Search editor and workspace replace core behavior (coordinate with
  Workstream 5 search UI where appropriate). Workspace search/replace supports
  filters, regex/whole-word/preserve-case and atomic writes with bounded file
  and result caps.

### 3.5 Folding, wrap, visual editor surface (`editor.rs`, `syntax.rs`, `textmate.rs`)

- Folding: syntax/provider/indent/region sources, fold all/unfold all, fold level,
  fold/unfold at cursor, fold persistence, gutter chevrons, hidden-line navigation.
- Sticky scroll with nested scopes and line/range labels.
- Word wrap exact behavior and performance; keep large-file safeguards but
  document limits; wrap-aware Home/End/Up/Down, visual line selection,
  breadcrumbs and horizontal scrolling parity.
- Indent guides, active indent guide, bracket guides, bracket pair colorization,
  rulers, whitespace rendering, scroll past end, centered cursor, smooth caret.
- Minimap: render, click/drag, viewport shading, decorations, size/hide settings.
- Breadcrumbs, outline integration, color decorators/picker, inlay hints
  commands/edits/wrap participation, code lenses refresh/commands.
- Diagnostics presentation: squiggles, hover details/actions, Problems integration,
  inline decorations and selection highlighting.
- Accessibility modes and high-contrast behavior.

### 3.6 Diff and merge editors

- Side-by-side/inline diff view with synchronized scrolling, navigation,
  accept/reject hunk/action, revert, compare with saved/selected/CLIPBOARD where
  applicable.
- 3-way merge editor: incoming/current/result panes, conflict navigation,
  accept combination actions, base comparison, completion.
- Reuse diff algorithms from a maintained crate after research/benchmarking;
  do not hand-write a diff engine if a suitable crate exists.

**Exit criteria:** multi-cursor selections/edits and undo tests pass; find
multiline/regex/replace-in-selection works; fold/wrap/diff/merge covered by tests;
visual surface items have headless state tests and benchmark evidence.

---

## Workstream 4 — Language platform and built-in language services

### 4.1 LSP client completeness (`src/services/lsp.rs`, `src/workbench/lsp.rs`)

- Full initialize/capability negotiation, dynamic registration/unregistration,
  server lifecycle/restart/crash handling, logs/tracing, trust gating.
- Document sync (open/change/incremental/close/save) with version correctness and
  workspace folder/config changes.
- Multi-server routing/aggregation per document/feature.
- Workspace edits and file operations; rename/prepare rename; resource operations.
- Completion resolve, snippets, item defaults, commit/trigger characters.
- Hover/signature help resolve/triggers, inlay hint resolve/edits/commands,
  code lens resolve/refresh, code action resolve.
- Pull/push diagnostics with related info/tags/version; Problems integration.
- Document/workspace symbols, call hierarchy, type hierarchy, document links,
  selection range, folding range, linked editing, document color/presentation.
- Semantic tokens: range/document, delta/resultId, modifiers, styling mapping.
- Inline values and debug integration points.

### 4.2 Built-in language services

Match VS Code's bundled language experience without requiring external setup:

- TypeScript/JavaScript language service behavior and settings (e.g. suggest,
  format, preferences).
- JSON/JSONC schemas and validation for VS Code config files and schemas.
- Markdown preview, links, outline, paste/blog behavior, edit behavior.
- CSS/SCSS/Less and HTML built-in language features/Emmet.
- Configuration file schemas for `settings.json`, `tasks.json`, `launch.json`,
  `keybindings.json`, `.code-workspace`.
- Default grammar/language configuration coverage and file associations.
- Language packs/localization hooks where core-owned.

**Exit criteria:** mock LSP integration covers all capabilities; provider
features above tests pass headlessly; built-in language features covered for
TS/JS/JSON/Markdown/CSS/HTML/config files; no synchronous blocking on UI thread.

---

## Workstream 5 — Workbench applications

### 5.1 Workspace search and replace (`src/model/workspace.rs`, `sidebar.rs` or dedicated search module)

- Async search engine with ripgrep-like behavior (or a maintained crate after
  research): multiline/regex/whole-word/preserve-case, include/exclude,
  .gitignore/ignore semantics, binary/large-file handling, symlink policy.
- Streaming results/results tree, expanded result previews, replace preview/all,
  per-file and global undo, search history, search editor.
- Limits become configurable/paged rather than silent caps; large-workspace
  performance benchmark and memory bound.
- Locale/encoding handling and search in open editors/files.

### 5.2 Source control / Git (`src/model/git.rs`, `workbench/git.rs`)

- Full working tree UI: staged/unstaged/untracked/conflicts, stage/unstage/
  discard, partial staging via diff, commit/amend, commit input history.
- Branches/remotes/tags/stash: create/switch/merge/rebase/fetch/pull/push/abort/
  continue, conflict actions.
- Diff/merge integration, quick diff/gutter changes, timeline/file history,
  blame/inline blame.
- Multi-repository/multi-root workspaces, repository picker, decorations/badges.
- SCM provider API boundary for extension providers (core UI only), commands and
  menus parity.

### 5.3 Debug (`src/model/debug.rs`, `workbench/debug.rs`, `services/dap.rs`)

- Multi-session/compound/attach lifecycle parity, one/many sessions UI, active
  session switching.
- Breakpoints UI: source/function/data/exception/inline, conditions, hit counts,
  logpoints, enable/disable, drag/filter, persisted per workspace.
- Variables/scopes/watch/evaluate/console history/completions/inline values,
  setVariable, paging, expand/collapse parity.
- Launch configuration editor/schema/snippets, `${input:...}` including
  built-in command inputs, pre/post tasks, variable substitution.
- Remaining reverse DAP requests and adapter capabilities: memory/instruction
  breakpoints, disassembly, drop-into-editor, stepping granularity, exception
  info, custom events, adapter trackers/descriptor factories integration.
- Debug console and debug toolbar parity.

### 5.4 Terminal and tasks (`src/model/terminal.rs`, `src/model/task.rs`, `services/pty.rs`)

- Terminal emulation parity: VT/ANSI/xterm sequences, colors, mouse reporting,
  hyperlinks, selection/copy/paste, search, reflow, scrollback bounds.
- Tabs/splits, profiles, default profile selection, environment/working dir,
  shell integration/command decorations/status/navigation, links.
- Terminal accessibility and performance under heavy output.
- Tasks: `tasks.json` schema/editor, platform overrides, definitions, inputs,
  `dependsOn` sequencing/parallelism, compound tasks, custom execution,
  background/terminal matchers, presentation options, built-in problem matcher
  catalogs, extension-provider dependency composition.

### 5.5 Testing, comments, notebooks, UI surfaces

- Testing explorer UI, run/debug test, gutter decorations, output/coverage, test
  profiles/continuous run; consume extension testing API from extension track.
- Comments UI: threads, replies, resolve, reactions, context menus; consume API.
- Notebooks UI/editor/kernels/output/renderers/serializers/debug/diff; depends on
  extension track webview/notebook API — coordinate interface first.
- Chat/secondary sidebar UI: participants, follow-ups, context, agents, tools,
  inline/terminal chat surfaces; depends on extension LM/chat track.
- Output/Problems/Outline/Timeline/Call Hierarchy/Type Hierarchy views.

### 5.6 Remote workflows

- Remote authority model, remote workspace/file system/extension host boundary.
- SSH, WSL, dev containers, tunnels, port forwarding, remote explorer UI.
- Remote-aware terminal/debug/tasks/settings/secrets/extension installation.
- This is a large architecture item; schedule design before hardening local-only
  assumptions in extension providers and workspace APIs.

**Exit criteria:** each application has integration tests (mock servers where
needed), headless state tests, and a benchmark/large-input check; workflows match
VS Code command behavior and restoration.

---

## Workstream 6 — Platform, CLI, accessibility, and distribution

### 6.1 Platform parity

- Linux/X11 and Wayland behavior, macOS native menus/accelerators, Windows native
  behavior.
- Native file dialogs, clipboard, drag/drop, IME, high-DPI scaling, multi-monitor,
  system font fallback and theme rendering.
- Window controls/titlebar behavior per platform and native fullscreen/zoom.
- Dirty close prompt, single-instance behavior, open-file events.

### 6.2 Accessibility and localization

- Screen reader/AT-SPI support, keyboard-only navigation, focus visibility,
  high-contrast themes, reduced motion.
- Chat/editor/quick-input/terminal accessibility labels.
- Localization infrastructure and language packs where core-owned.

### 6.3 CLI and OS integration

- `code`-compatible CLI: open file/folder, `--goto`, `--diff`, `--merge`,
  `--wait`, `--new-window`, `--reuse-window`.
- Extension CLI commands (`--install-extension`, `--list-extensions`, etc.)
  coordinate with extension track.
- `--user-data-dir`, `--extensions-dir`, `--disable-extensions`, `--profiles`,
  `--status`.
- `vscode://` URI/deep-link handling and command URIs.

### 6.4 Distribution and lifecycle

- Platform packaging, auto-update, crash recovery/logs, telemetry/privacy controls.
- Settings/keybindings/extension import from VS Code where feasible.
- Data directory layout compatibility for extension storage and profiles.

**Exit criteria:** CLI tests cover documented flags; platform smoke tests exist
for each supported OS; accessibility checks pass for core widgets; packaging
produces working artifacts.

---

## Cross-cutting requirements

- **Performance proof:** before non-trivial code, document hot/cold path, current
  complexity/allocations, proposed behavior, expected benchmark impact, and
  verification command (`AGENTS.md` §3). Measure after; revert/revise on regression.
- **Crate research:** compare 2–3 maintained crates for any new dependency,
  inspect licenses/features/transitive size/runtime cost; prefer existing crates
  (e.g. diff, search, parser, terminal crates) over hand-written implementations.
- **Architecture invariants:** `src/model/` has no UI imports; workbench owns UI
  state; commands are the action path; no blocking UI-thread work; explicit
  lifecycle/cleanup for threads, watchers, child processes, timers.
- **Robustness:** treat LSP/DAP/terminal/manifest/filesystem input as untrusted;
  bound sizes, recursion, paths, schemes, and output buffers.
- **Documentation:** update `ARCHITECTURE.md`, `README.md`, and `docs/USAGE.md`
  as behavior changes; remove a documented gap only when tests prove it closed.
- **Verification:** `cargo check --all-targets --offline`,
  `cargo test --offline --no-fail-fast`, targeted tests, `git diff --check`,
  JS syntax checks when touching JS (extension track).
- **Commits:** small verified Conventional Commits, explicit `git add <files>`,
  push regularly to `origin/master`; never commit scratch files or unrelated work.

## Sequencing

1. **M0:** parity harness/matrix, headless test helpers, benchmark baseline,
   finish/commit/push current command-alias changes, define extension contracts.
2. **M1:** commands/keybindings/when/context, quick input/notifications/output,
   layout/tabs/focus, settings/scopes, workspace/multi-root/session, explorer,
   dirty-close prompts.
3. **M2:** multi-cursor selections/editing/undo, full edit/navigation commands,
   find/replace, folding/wrap/sticky scroll/bracket guides, snippets completion,
   diff/merge editor.
4. **M3:** LSP completeness, built-in language services, semantic tokens,
   diagnostics/code actions/workspace edits/hierarchies.
5. **M4:** search/replace, Git/SCM, debug, terminal/tasks, testing/comments/
   notebooks/chat UI as extension contracts land; remote design if in scope.
6. **M5:** platform parity, accessibility/localization, CLI/URI, packaging/lifecycle.

## Immediate next actions

1. Verify `cargo test --offline --lib` targeted command tests and commit the
   uncommitted `canonical_command_id` change as `feat(commands): ...`, then push.
2. Add the core command/context/keybinding test foundation and parity matrix
   scaffold (Workstream 0).
3. Implement full `when`-clause evaluation and context-key registration
   (Workstream 1.2), since menus/keybindings and extension contributions depend on it.
4. Then proceed to quick input/notifications/output and tab/layout/focus parity.
