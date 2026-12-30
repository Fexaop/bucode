# Using bucode

## CLI

```text
bucode [PATH ...]                         Open files or a folder
bucode --goto FILE:LINE[:COLUMN]          Open a file at a line/column
bucode vscode://file/PATH[:LINE[:COL]]    Open a file through a deep link
bucode vscode://settings/QUERY            Open Settings with a search query
bucode command:COMMAND[?JSON_ARGS]        Run a command URI
bucode --diff FILE1 FILE2                 Compare two files
bucode --merge PATH1 PATH2 BASE RESULT    Three-way merge into RESULT
bucode -w, --wait                         Wait for opened files to close
bucode -n, --new-window                   Force a new window
bucode -r, --reuse-window                 Reuse an existing window
bucode --user-data-dir DIR                User config/state directory
bucode --extensions-dir DIR               Extension root directory
bucode --disable-extensions               Disable all installed extensions
bucode --disable-extension ID             Disable one extension for this session
bucode --profile NAME                     Named profile under the user data dir
bucode --status                           Print startup diagnostics
bucode --screenshot FILE [--state S]      Render a headless PNG
bucode --version                          Print version
bucode --help                             Show help
```

Multiple positional files open as tabs. `--user-data-dir` and `--profile`
select where settings, keybindings, and session state are read/written;
`--extensions-dir` overrides the extension root and `--disable-extensions` /
`--disable-extension` suppress activation for this session without changing
persisted extension state. `--diff`/`--merge` open the built-in diff and merge
editor tabs. `--wait`, `--new-window`, and `--reuse-window` are accepted for
`code` command-line compatibility; cross-process single-instance window handoff
remains a workbench item.

Positional `vscode://file/{path}[:line[:column]]` deep links open files (with an
optional cursor position), `vscode://settings/{query}` opens the Settings editor
with a query, and `command:{id}?{json-args}` or `vscode://command/{id}` runs a
command URI (JSON array arguments spread into positional command arguments).

Screenshot states include `editor`, `palette`, `quickopen`, `find`, `search`,
`welcome`, `settings`, `extensions`, `scm`, `terminal`, `split`, and `debug`.

## Key shortcuts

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

## Settings

Settings use JSONC. User settings live at `<config>/User/settings.json`; the
workspace layers are `.vscode/settings.json` and `.bucode/settings.json` (the
latter takes precedence). `<config>` resolves from `$BUCODE_CONFIG_DIR`, then
`$XDG_CONFIG_HOME/bucode`, then `~/.config/bucode`.

Common settings include `workbench.colorTheme`, `workbench.iconTheme`,
`editor.wordWrap`, `editor.minimap.enabled`, `editor.lineNumbers`,
`files.autoSave`, `editor.formatOnSave`, `bucode.lspServers`, and
`bucode.debugAdapters`. Use the Settings UI or edit JSON directly.

## Debugging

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

## Extensions

VS Code-compatible extension folders can be placed in
`<config>/extensions/`. Workspace-local folders
(`<workspace>/.bucode/extensions/` and `<workspace>/.vscode/extensions/`) are
only loaded when the user opts in from `<config>/User/settings.json` with
`"bucode.extensions.trustWorkspaceLocal": true`; workspace settings cannot
grant this trust. The host requires `bun` on `PATH`; no npm
install is needed. Open VSX search is available in the Extensions view, and
local `.vsix` packages can be installed from its menu. Set
`BUCODE_OPENVSX_URL` to use another Open VSX registry. Extensions can be
enabled/disabled globally or per workspace from the Extensions view, and
changed extension folders are picked up without an external installer.

Extensions run in the embedded Bun host with a built-in `vscode` API shim.
Supported areas include:

- Commands, menus, keybindings, when-clause contexts, configuration defaults,
  settings updates, secrets/global storage, status bar items, output channels,
  quick picks/input boxes/notifications, progress, clipboard, and terminal
  output.
- Language contributions (TextMate grammars and language configuration),
  runtime `languages.setLanguageConfiguration`, and language providers for
  completion, hover, definitions/declarations/type definitions/implementations,
  references, symbols, highlights, code actions, code lens, formatting,
  rename, signature help, folding ranges, links, inlay hints, semantic tokens,
  and colors. Inline completion providers drive editor ghost text.
- Document open/change/save/close sync and workspace edits, virtual document
  content providers and filesystem providers, file-system watchers,
  diagnostics collections, and document selectors/language filters.
- Tree views, sidebar webview views, native-tab webview panels with
  serializers and message passing, and URI handlers. Webview HTML uses the
  native HTML subset and does not run extension-provided webview scripts.
- Terminal creation, pseudoterminal terminals, terminal profile providers,
  tasks and task providers (shell, process, or custom execution through a
  pseudoterminal), custom editor providers, and chat participants with
  language-model providers and tools.
- Debug API coverage for the active stdio debug session: launch/attach,
  breakpoints, stack frames, scopes/variables, evaluate, watches, and
  `startDebugging`/configuration-provider flows that route to the core DAP
  session. Reverse DAP features and console/tracker APIs remain limited.

Language servers can be used alongside extension providers; configure them
through `bucode.lspServers` as described above. If an extension fails to
activate, check the Output panel and the host log messages.

Examples: [`hello-bucode`](../examples/extensions/hello-bucode/) and
[`bucode-themes`](../examples/extensions/bucode-themes/).

