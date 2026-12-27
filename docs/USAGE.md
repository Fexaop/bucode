# Using bucode

## CLI

```text
bucode [PATH]                         Open a file or folder
bucode --screenshot FILE [--state S]  Render a headless PNG
bucode --version                      Print version
bucode --help                         Show help
```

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
`<config>/extensions/`, `<workspace>/.bucode/extensions/`, or
`<workspace>/.vscode/extensions/`. The host requires `bun` on `PATH`; no npm
install is needed. Open VSX search is available in the Extensions view, and
local `.vsix` packages can be installed from its menu. Set
`BUCODE_OPENVSX_URL` to use another Open VSX registry.

Examples: [`hello-bucode`](../examples/extensions/hello-bucode/) and
[`bucode-themes`](../examples/extensions/bucode-themes/).

